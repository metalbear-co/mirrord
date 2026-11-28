//! The supervisor role: forks the program under the seccomp filter, handles its notifications, and
//! reports its state to the wrapper.
//!
//! The order of the startup matters:
//!
//! 1. The supervisor reads the mirrord configuration, see [`read_config`].
//! 2. The supervisor forks the program, while it still has a single thread. The forked child
//!    installs the filter and waits, see [`Launch::fork`].
//! 3. The supervisor reports the start to the wrapper, which forwards the signals that it received
//!    meanwhile, see [`crate::wrapper`].
//! 4. The supervisor starts its runtime, which serves the notifications, and the intproxy starts
//!    the program's session, see [`serve`]. The supervisor watches for the program's death
//!    meanwhile, because the program may die before it's executed, for example from a `^C`.
//! 5. Only then is the program executed.
//!
//! Each notification is [triaged](Call::triage) on the runtime's thread, and handled in a task of
//! its own when that takes asynchronous work. File syscalls hold the thread until they complete,
//! see [`Call::handle_file`]. Socket syscalls, which may wait for a long time, end with a restart
//! code as soon as something wants the thread's attention, so that the kernel handles the signal
//! or the stop, see [`Call::handle_socket`] and [`wait`]. The other syscalls continue in the
//! kernel.
//!
//! The supervisor is a child subreaper, so the program's orphaned descendants, like daemons, are
//! reparented to it. So it stays an ancestor of all the program's processes, which Yama requires
//! for handling their syscalls, and it runs until none of them is left.
//!
//! The program joins the wrapper's process group, the job. The supervisor runs in a session of its
//! own, so that the job's signals don't reach it, and the orphaned process group rule doesn't count
//! it as a member of the job, see [`jobs`]. Once the program is forked:
//!
//! - the supervisor reports its errors and warnings to the user through the wrapper, because its
//!   stdio is `/dev/null`, see [`SupervisorEnd::report_to_user`]. It detaches from its stdio so
//!   that, for example, `$(mirrord ...)` doesn't wait for the program's daemons. For the same
//!   reason, it closes the descriptors that it inherited only for the program;
//! - the supervisor reports the program's stops, continues and exit to the wrapper, see [`Reaper`];
//! - the supervisor kills the program when the wrapper dies before it, see
//!   [`jobs::kill_program_with_wrapper`];
//! - the supervisor terminates the program when it loses its connection to the intproxy, see
//!   [`State::terminate_on_proxy_loss`];
//! - the supervisor terminates the program when the supervisor itself fails, because without the
//!   supervisor every trapped syscall of the program would fail with `ENOSYS`, see [`serve`]. When
//!   the supervisor dies, the wrapper kills the program, see [`crate::wrapper`].
//!
//! The supervisor tells the kernel to execute the syscalls of the processes that the configuration
//! skips, like build tools, see [`skip`].
//!
//! The supervisor resolves the program's DNS queries with a DNS server of its own, which serves
//! the magic nameservers of the program's mocked `/etc/resolv.conf`, and which stands for
//! systemd-resolved too, see [`dns`].
//!
//! The program gets back the attributes that the supervisor changes for itself, see [`Restore`],
//! and the wrapper's `ITIMER_REAL`, see [`launch::RealTimer`].

use std::{
    cell::{OnceCell, RefCell},
    convert::Infallible,
    ffi::OsString,
    fs::File,
    io,
    mem::DropGuard,
    net::TcpStream,
    os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd},
    panic::AssertUnwindSafe,
    path::PathBuf,
    pin::pin,
    rc::Rc,
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use futures::FutureExt;
use itertools::Itertools;
use mirrord_intproxy_protocol::ProcessInfo;
use mirrord_layer_lib::{debugger_ports::DebuggerPorts, setup::LayerSetup};
use mirrord_protocol::ResponseError;
use nix::{
    errno::Errno,
    sys::{
        prctl,
        signal::{SigHandler, Signal as NixSignal},
        stat::{Mode, umask},
    },
};
use rustix::process::{
    PidfdFlags, PidfdGetfdFlags, WaitIdOptions, WaitOptions, pidfd_getfd, pidfd_open, waitpid,
};
use serde::{Deserialize, Serialize};
use tokio::{
    signal::unix::{Signal, SignalKind, signal},
    sync::oneshot,
    time::{Instant, MissedTickBehavior},
};

use self::{
    dns::{DnsServer, RealResolvConf},
    hostname::Hostname,
    launch::{Launch, Launched, RealTimer, Restore, Starter},
    memory::Memory,
    net::{Handled, Net},
    notify::{Listener, Notification, Response},
    proxy::ProxyClient,
    skip::Skipped,
    sockdiag::SockEvent,
};
use crate::{
    status::{Answer, Status, SupervisorEnd},
    sys,
};

mod convert;
mod dns;
mod files;
pub(crate) mod filter;
mod hostname;
pub(crate) mod jobs;
pub(crate) mod launch;
mod memory;
mod net;
mod notify;
mod proxy;
mod remote;
mod skip;
mod sockdiag;
mod wait;

#[cfg(test)]
mod tests;

/// The variable in which the wrapper hands the [`Handover`] over to the supervisor, as JSON.
pub(crate) const HANDOVER_ENV: &str = "MIRRORD_LAYER_LINUX_HANDOVER";

/// What the wrapper hands over to the supervisor, in [`HANDOVER_ENV`], see
/// [`crate::wrapper`]. The descriptors are inherited, and only the supervisor holds them.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Handover {
    /// The number of the descriptor of the status channel's supervisor end, see
    /// [`crate::status`].
    pub status: RawFd,

    /// The number of the descriptor of a pidfd of the wrapper, see [`jobs`].
    pub wrapper_pidfd: RawFd,

    /// The number of the descriptor of the wrapper's connection to the intproxy, see [`proxy`].
    pub intproxy: RawFd,

    /// The number of the descriptor of the pipe that tells `mirrord ci start` whether the program
    /// is executed, when the wrapper got one, see [`Launch::fork`].
    pub exec_errno: Option<RawFd>,

    /// The wrapper's process group, which the program joins.
    pub pgid: libc::pid_t,

    /// The path of the program's executable, when the wrapper got one. Without it, the supervisor
    /// looks the program's `argv[0]` up in `PATH`. An [`OsString`] rather than a [`PathBuf`],
    /// whose serialization fails when the path isn't UTF-8.
    pub executable: Option<OsString>,

    /// The wrapper's `ITIMER_REAL`, when it was armed, see [`launch::RealTimer`].
    pub real_timer: Option<RealTimer>,
}

/// The deadline, in milliseconds, of the intproxy requests that the supervisor makes for the
/// program, [`proxy::DEFAULT_REMOTE_TIMEOUT`] when it's unset. Tests and debugging set it, because
/// they need a short deadline.
pub(crate) const REMOTE_TIMEOUT_ENV: &str = "MIRRORD_LAYER_LINUX_REMOTE_TIMEOUT_MS";

/// The path of the real `resolv.conf`, [`dns::RESOLV_CONF`] when it's unset. Tests set it, because
/// they need nameservers of their own, see [`dns`]. The program still reads [`dns::RESOLV_CONF`]
/// when `feature.network.dns` is off.
pub(crate) const RESOLV_CONF_ENV: &str = "MIRRORD_LAYER_LINUX_RESOLV_CONF";

/// The port of the real nameservers, [`dns::NAMESERVER_PORT`] when it's unset. Tests set it,
/// because their nameservers can't bind port 53 without privileges.
pub(crate) const NAMESERVER_PORT_ENV: &str = "MIRRORD_LAYER_LINUX_NAMESERVER_PORT";

/// The path of systemd-resolved's varlink socket, where the DNS server forwards the program's
/// calls that it doesn't answer, [`dns::RESOLVED_SOCKET`] when it's unset. Tests set it, because
/// they need a systemd-resolved of their own, or none, see [`dns`]. The program's connections to
/// [`dns::RESOLVED_SOCKET`] still go to the DNS server.
pub(crate) const RESOLVED_SOCKET_ENV: &str = "MIRRORD_LAYER_LINUX_RESOLVED_SOCKET";

/// The prefix of the names under which the supervisor gets the program's variables that the
/// dynamic loader reads, see [`crate::wrapper::hidden_loader_variable`].
pub(crate) const HIDDEN_LOADER_VARIABLE_PREFIX: &str = "MIRRORD_LAYER_LINUX_HIDDEN_";

/// What the supervisor takes from the [`Handover`] and the environment, other than the status
/// channel, which outlives the rest, see [`Self::take`].
struct FromWrapper {
    /// The wrapper's process group, see [`Handover::pgid`].
    pgid: libc::pid_t,

    /// A pidfd of the wrapper, see [`Handover::wrapper_pidfd`].
    wrapper: OwnedFd,

    /// The wrapper's connection to the intproxy, see [`Handover::intproxy`].
    intproxy: OwnedFd,

    /// The path of the program's executable, see [`Handover::executable`].
    executable: Option<PathBuf>,

    /// The write end of `mirrord ci start`'s pipe that tells whether the program is executed, see
    /// [`Handover::exec_errno`].
    exec_errno: Option<OwnedFd>,

    /// The wrapper's `ITIMER_REAL`, see [`Handover::real_timer`].
    real_timer: Option<RealTimer>,

    overrides: TestOverrides,
}

/// The values that only tests and debugging set, in place of their defaults, from the
/// environment.
struct TestOverrides {
    /// The deadline of the intproxy requests, from [`REMOTE_TIMEOUT_ENV`].
    remote_timeout: Duration,

    /// The path of the real `resolv.conf`, from [`RESOLV_CONF_ENV`].
    resolv_conf: PathBuf,

    /// The port of the real nameservers, from [`NAMESERVER_PORT_ENV`].
    nameserver_port: u16,

    /// The path of systemd-resolved's varlink socket, from [`RESOLVED_SOCKET_ENV`].
    resolved_socket: PathBuf,
}

impl FromWrapper {
    /// Takes the [`Handover`] and the [`TestOverrides`] out of the environment, which the program
    /// inherits, and takes the descriptors that the handover names. Also returns the supervisor's
    /// end of the status channel.
    ///
    /// Restores the original names of the program's variables that the dynamic loader reads, see
    /// [`crate::wrapper::hidden_loader_variable`].
    ///
    /// # Safety
    ///
    /// The process must have a single thread, because this changes the environment.
    unsafe fn take() -> anyhow::Result<(SupervisorEnd, Self)> {
        let handover = std::env::var(HANDOVER_ENV).map_err(|_| {
            anyhow!("{HANDOVER_ENV} is missing, the supervisor must be started by the wrapper")
        })?;
        let handover: Handover =
            serde_json::from_str(&handover).with_context(|| format!("invalid {HANDOVER_ENV}"))?;
        let take = |fd, name| {
            // SAFETY: the wrapper passed the descriptors of the handover to the supervisor alone.
            unsafe { sys::take_inherited_fd(fd) }
                .with_context(|| format!("failed to take the descriptor of the {name}"))
        };
        let status = take(handover.status, "status channel")?;
        let wrapper = take(handover.wrapper_pidfd, "wrapper's pidfd")?;
        let intproxy = take(handover.intproxy, "intproxy connection")?;
        let exec_errno = handover
            .exec_errno
            .map(|fd| take(fd, "pipe of `ci start`"))
            .transpose()?;
        let overrides = TestOverrides::read()?;

        for name in [
            HANDOVER_ENV,
            REMOTE_TIMEOUT_ENV,
            RESOLV_CONF_ENV,
            NAMESERVER_PORT_ENV,
            RESOLVED_SOCKET_ENV,
        ] {
            // SAFETY: the caller guarantees that no other thread reads the environment.
            unsafe { std::env::remove_var(name) };
        }

        // Every hidden name is removed before any variable gets its name back, because a hidden
        // name can be the original name of another variable, see `hidden_loader_variable`.
        let revealed = std::env::vars_os()
            .filter_map(|(hidden_name, value)| {
                let name = crate::wrapper::revealed_loader_variable(&hidden_name)?.to_owned();
                Some((hidden_name, name, value))
            })
            .collect_vec();
        for (hidden_name, _, _) in &revealed {
            // SAFETY: as above.
            unsafe { std::env::remove_var(hidden_name) };
        }
        for (_, name, value) in revealed {
            // SAFETY: as above.
            unsafe { std::env::set_var(name, value) };
        }

        let from_wrapper = Self {
            pgid: handover.pgid,
            wrapper,
            intproxy,
            executable: handover.executable.map(PathBuf::from),
            exec_errno,
            real_timer: handover.real_timer,
            overrides,
        };

        Ok((status.into(), from_wrapper))
    }
}

impl TestOverrides {
    /// Reads the values from the environment, where [`FromWrapper::take`] removes them.
    fn read() -> anyhow::Result<Self> {
        let remote_timeout = match std::env::var_os(REMOTE_TIMEOUT_ENV) {
            None => proxy::DEFAULT_REMOTE_TIMEOUT,
            Some(value) => value
                .to_str()
                .and_then(|value| value.parse().ok())
                .map(Duration::from_millis)
                .ok_or_else(|| anyhow!("invalid {REMOTE_TIMEOUT_ENV}"))?,
        };

        let resolv_conf = std::env::var_os(RESOLV_CONF_ENV)
            .map_or_else(|| PathBuf::from(dns::RESOLV_CONF), PathBuf::from);

        let resolved_socket = std::env::var_os(RESOLVED_SOCKET_ENV)
            .map_or_else(|| PathBuf::from(dns::RESOLVED_SOCKET), PathBuf::from);

        let nameserver_port = match std::env::var_os(NAMESERVER_PORT_ENV) {
            None => dns::NAMESERVER_PORT,
            Some(value) => value
                .to_str()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| anyhow!("invalid {NAMESERVER_PORT_ENV}"))?,
        };

        Ok(Self {
            remote_timeout,
            resolv_conf,
            nameserver_port,
            resolved_socket,
        })
    }
}

/// Reads the mirrord configuration that the CLI resolved, and builds from it the setup that the
/// layers share. The setup gets the adjustments that the `LD_PRELOAD` layer makes too: in a
/// targetless run, for example, only the files that the configuration names go to the remote.
///
/// The ports of the debuggers come from the program's command line, `command`, and from the
/// environment, which the program inherits. The `LD_PRELOAD` layer detects them in the same way in
/// the program's first process.
///
/// # Safety
///
/// The process must have a single thread, because this reads and changes the environment.
unsafe fn read_config(command: &[OsString]) -> anyhow::Result<&'static LayerSetup> {
    let config =
        mirrord_config::util::read_resolved_config().context("invalid mirrord configuration")?;
    let debugger_ports = DebuggerPorts::from_env_and_command(command);
    mirrord_layer_lib::setup::try_init_layer_setup_with_debugger_ports(
        config,
        false,
        debugger_ports,
    )
    .context("invalid mirrord configuration")?;

    Ok(mirrord_layer_lib::setup::setup())
}

/// Runs the supervisor. Exits with 0 once none of the program's processes is left, because the
/// wrapper gets the program's exit status from the status channel.
///
/// `command` is the program and its arguments.
pub fn main(command: Vec<OsString>) -> ! {
    // This must come before the supervisor changes any attribute. It opens nothing, so it can come
    // before `prepare`, but its failure is reported through the status channel, which `prepare`
    // takes.
    // SAFETY: the CLI and `mirrord-layer-linux` run the roles before they start any thread.
    let restore = unsafe { Restore::record() };

    let code = match prepare() {
        Ok((status, from_wrapper)) => {
            // The console logger starts a thread, which can only start once `Launch::fork` has
            // forked the program, see `run`.
            mirrord_layer_lib::logging::init_tracing_sinks();
            let status = Rc::new(status);

            // SAFETY: as above, and the supervisor has started no thread since.
            match restore
                .and_then(|restore| unsafe { run(&command, from_wrapper, &status, &restore) })
            {
                Ok(()) => 0,
                Err(error) => {
                    tracing::error!(
                        error = error.as_ref() as &dyn std::error::Error,
                        "supervisor failed"
                    );
                    status.report_to_user(&format!(
                        "the seccomp layer's supervisor failed: {error:#}"
                    ));
                    1
                }
            }
        }
        // Without the status channel, the supervisor can only report to its stderr.
        Err(error) => {
            eprintln!("mirrord: the seccomp layer's supervisor failed: {error:#}");
            1
        }
    };

    std::process::exit(code)
}

/// Sets up the supervisor's process, and takes the status channel and the rest of what the wrapper
/// passed, see [`FromWrapper::take`].
fn prepare() -> anyhow::Result<(SupervisorEnd, FromWrapper)> {
    // This must come before the supervisor opens anything, because it replaces its stdio
    // descriptors later.
    sys::ensure_stdio_open().context("failed to open /dev/null in place of the closed stdio")?;

    // `SIGTTIN` and `SIGTTOU` would stop the supervisor when it writes to the terminal from the
    // background with `stty tostop`, as it does when it prints an error before it detaches from its
    // stdio. The stopped supervisor would then hold the program's trapped syscalls.
    for signal in [NixSignal::SIGTTIN, NixSignal::SIGTTOU] {
        // SAFETY: `SIG_IGN` runs no code in the supervisor.
        unsafe { nix::sys::signal::signal(signal, SigHandler::SigIgn) }
            .with_context(|| format!("failed to ignore {signal}"))?;
    }
    // The supervisor may inherit an ignored `SIGCHLD`. The kernel would then reap the
    // supervisor's children itself, and the supervisor would never learn the program's exit
    // status.
    // SAFETY: `SIG_DFL` runs no code in the supervisor.
    unsafe { nix::sys::signal::signal(NixSignal::SIGCHLD, SigHandler::SigDfl) }
        .context("failed to set SIGCHLD to its default action")?;

    // SAFETY: the CLI and `mirrord-layer-linux` run the roles before they start any thread.
    unsafe { FromWrapper::take() }
}

/// Forks the program, and serves it until none of its processes is left.
///
/// * `status` - the supervisor's end of the status channel.
///
/// # Safety
///
/// The process must have a single thread, see [`Launch::fork`]. The supervisor starts its threads
/// once the program is forked.
unsafe fn run(
    command: &[OsString],
    mut from_wrapper: FromWrapper,
    status: &Rc<SupervisorEnd>,
    restore: &Restore,
) -> anyhow::Result<()> {
    let pgid = from_wrapper.pgid;
    let inherited_fds = sys::inherited_fds().collect_vec();
    tracing::info!(?command, pgid, ?inherited_fds, "supervisor starting");

    // SAFETY: the caller guarantees it.
    let setup = unsafe { read_config(command) }?;

    prctl::set_child_subreaper(true).context("failed to become a child subreaper")?;
    restore.raise_nofile();
    // The supervisor creates files for the program with the program's umask, see `files`.
    umask(Mode::empty());

    let outgoing = setup.outgoing_config();
    let traps = filter::Traps {
        data: setup.fs_hooks_enabled(),
        // The traffic to the magic nameservers goes to the DNS server like the outgoing traffic,
        // and its replies need the magic nameserver as their source, which musl checks.
        outgoing: outgoing.tcp
            || outgoing.udp
            || setup.remote_dns_enabled()
            || !setup.remote_unix_streams().is_empty(),
        // The supervisor gives the replies to the datagrams that it sends through the remote their
        // remote source. It sends the datagrams to port 53 through the remote even with `udp` off
        // (see `net::selection`), so it executes the receives whenever the filter traps the
        // outgoing traffic, see `net`.
        receives: true,
        incoming: setup.handles_incoming(),
        ipv6: setup.layer_config().feature.network.ipv6,
        hostname: !setup.local_hostname(),
    };
    if !traps.incoming {
        tracing::info!(
            targetless = setup.targetless(),
            "the incoming traffic is off, the program's listeners stay local"
        );
    }

    // The DNS server starts before the fork, so that a failure ends the run before the program
    // starts, and the program's first query finds the server.
    let read_resolv_conf = |mocked| {
        let path = &from_wrapper.overrides.resolv_conf;
        RealResolvConf::read(path.clone(), from_wrapper.overrides.nameserver_port, mocked)
            .map(Rc::new)
            .with_context(|| format!("failed to read {}", path.display()))
    };
    let (dns, resolv_conf) = if setup.remote_dns_enabled() {
        let resolv_conf = read_resolv_conf(true)?;
        // The program inherits the supervisor's environment, so the DNS server reads the
        // program's `LOCALDOMAIN`, see `dns`.
        let local_domain = std::env::var("LOCALDOMAIN").ok();
        let dns = &setup.layer_config().feature.network.dns;
        let server = DnsServer::bind(
            resolv_conf.clone(),
            from_wrapper.overrides.resolved_socket.clone(),
            dns,
            local_domain.as_deref(),
        )
        .context("failed to start the DNS server")?;
        if let Some(warning) = server.port_filters_warning() {
            tracing::warn!("{warning}");
            status.report_to_user(&warning);
        }
        (Some(server), Some(resolv_conf))
    } else {
        tracing::info!("the remote DNS is off, the program reads the real resolv.conf");
        // The supervisor needs the real nameservers only to keep the program's own queries to them
        // local, see `net::selection`. That matters only while the filter traps the outgoing
        // traffic, which includes the datagrams to port 53 with only `unix_streams` on, so a
        // failure to read the file doesn't fail the run.
        let resolv_conf = traps
            .outgoing
            .then(|| read_resolv_conf(false))
            .transpose()
            .inspect_err(|error| {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "the queries to the real nameservers may go to the remote"
                )
            })
            .ok()
            .flatten();
        (None, resolv_conf)
    };

    let exec_errno = from_wrapper.exec_errno.take();
    let executable = from_wrapper.executable.as_deref();
    // SAFETY: the caller guarantees it.
    let (launched, starter, listener) = match unsafe {
        Launch::fork(
            command,
            executable,
            restore,
            from_wrapper.real_timer,
            traps,
            exec_errno,
        )
    }? {
        Launch::Ready {
            launched,
            starter,
            listener,
        } => (launched, starter, listener),
        Launch::Died { wstatus } if libc::WIFSIGNALED(wstatus) => {
            let exit = Status::Signaled {
                signal: libc::WTERMSIG(wstatus),
            };
            tracing::info!(?exit, "the program was killed before it was executed");
            return Ok(status.send(&exit, None)?);
        }
        Launch::Died { wstatus } => {
            bail!("the program failed to install the seccomp filter (wait status {wstatus:#x})");
        }
    };

    // The program joins the job before the wrapper learns that it started, because from then on
    // the wrapper leaves the terminal's signals to the program, which only gets them as a member
    // of the job.
    launched.join_job(pgid).context(
        "failed to move the program into the wrapper's process group, and the supervisor into a \
         session of its own",
    )?;
    mirrord_layer_lib::logging::init_console_logger();
    tracing::info!(
        pid = launched.pid,
        "the program is forked, and its filter is installed"
    );

    for fd in inherited_fds {
        let _ = nix::unistd::close(fd);
    }
    // Only the program needs the supervisor's stdio. The supervisor may outlive the wrapper, with
    // daemons, and must not keep, for example, the reading end of `$(mirrord ...)` waiting.
    sys::replace_with_null(&[libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO])
        .context("failed to detach from the stdio")?;

    status
        .send(
            &Status::Started { pid: launched.pid },
            Some(launched.pidfd.as_fd()),
        )
        .context("failed to report the program's start to the wrapper")?;
    // The signals that the wrapper forwards meanwhile must reach the program before it's executed,
    // see `crate::wrapper`.
    status
        .recv_answer(Answer::Forwarded)
        .context("failed to wait for the wrapper's answer")?;

    let process_info = ProcessInfo {
        pid: launched.pid,
        parent_pid: std::process::id() as libc::pid_t,
        name: command
            .first()
            .map(|program| program.to_string_lossy().into_owned())
            .unwrap_or_default(),
        cmdline: command
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        loaded: true,
    };

    serve(
        setup,
        process_info,
        launched,
        starter,
        listener,
        dns,
        resolv_conf,
        traps,
        from_wrapper,
        status,
    )
}

/// Starts the runtime, tells the forked program's child to start the program once the intproxy
/// has started the program's session, and serves the program until none of its processes is left.
///
/// When the supervisor fails after the program has started, it terminates the program's processes
/// before it returns the error, see [`jobs::terminate_before_exit`]. Without the supervisor, every
/// trapped syscall of the program would fail with `ENOSYS`.
///
/// * `setup` - the configuration, see [`read_config`].
/// * `process_info` - the program's process, which its session in the intproxy registers.
/// * `launched`, `starter` and `listener` - the forked program, see [`Launch::Ready`].
/// * `dns` - the DNS server, when `feature.network.dns` is on, see [`dns`].
/// * `resolv_conf` - the real `resolv.conf`, when `feature.network.dns` is on or the filter
///   traps the outgoing traffic, see [`dns`].
/// * `traps` - which syscalls the program's filter traps, see [`filter`].
/// * `status` - the supervisor's end of the status channel.
#[allow(clippy::too_many_arguments)]
fn serve(
    setup: &'static LayerSetup,
    process_info: ProcessInfo,
    launched: Launched,
    starter: Starter,
    listener: OwnedFd,
    dns: Option<DnsServer>,
    resolv_conf: Option<Rc<RealResolvConf>>,
    traps: filter::Traps,
    from_wrapper: FromWrapper,
    status: &Rc<SupervisorEnd>,
) -> anyhow::Result<()> {
    /// The maximum number of threads of the runtime's blocking pool, which runs the local file
    /// operations that the supervisor executes for the program (see [`files`] and
    /// [`remote`]), and which may block, see [`blocking`]. The opens of FIFOs, which wait for
    /// their peers, wait on threads of their own instead. A thread ends after 10 seconds
    /// without work.
    const MAX_BLOCKING_THREADS: usize = 64;

    /// How long the supervisor waits for the blocking operations when it exits.
    const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

    // The session registers the program's pid, which the intproxy kills with `SIGKILL` when it
    // loses the agent, as it kills the processes of the `LD_PRELOAD` layer. The program's
    // other processes, like daemons, aren't registered, and the supervisor terminates them
    // when a request fails with the intproxy's `ProxyFailed`, or when the connection closes,
    // which the receiver learns, see `State::terminate_on_proxy_loss`. The session outlives
    // the program while such processes live, so the supervisor keeps the program a zombie,
    // whose pid no other process can get, see `Reaper`.
    //
    // The connection, and with it the program's session, lasts until the last `ProxyClient`
    // is dropped.
    let (proxy, connection) = ProxyClient::new(
        TcpStream::from(from_wrapper.intproxy),
        from_wrapper.overrides.remote_timeout,
    );
    let (proxy_lost_tx, proxy_lost_rx) = oneshot::channel();
    let session_start = connection
        .spawn(process_info, move |result| {
            if let Err(error) = result {
                let _ = proxy_lost_tx.send(error);
            }
        })
        .context("failed to start the intproxy connection")?;

    // Dropping a runtime waits for its blocking pool without a limit, and a local file
    // operation that the supervisor executes for the program, like the open of a FIFO, may
    // never return, so the runtime shuts down with a timeout.
    let runtime = DropGuard::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(MAX_BLOCKING_THREADS)
            .build()
            .context("failed to start the runtime")?,
        |runtime| runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT),
    );

    let dns_redirection = dns
        .as_ref()
        .map(DnsServer::redirection)
        .transpose()
        .context("failed to redirect the program's DNS traffic")?;
    // The program reads the mock of the real `resolv.conf` only when the DNS server runs.
    let mocked_resolv_conf = resolv_conf.clone().filter(|_| dns.is_some());

    runtime.block_on(async {
        let listener =
            Listener::new(listener).context("failed to register the filter's listener")?;
        let remote = Rc::new(remote::Remote::new(proxy.clone()));
        let net = Net::new(
            setup,
            proxy.clone(),
            status.clone(),
            dns_redirection,
            resolv_conf.clone(),
        );
        let state = Rc::new(State {
            proxy,
            setup,
            remote: remote.clone(),
            skipped: Skipped::new(setup.layer_config())
                .context("failed to watch the exits of the program's threads")?,
            net: Rc::new(net),
            resolv_conf: mocked_resolv_conf,
            hostname: Hostname::default(),
            status: status.clone(),
        });
        // The watches of `SIGCHLD` and of the sockets start before the program runs, so that the
        // supervisor misses no `SIGCHLD`, and sees every socket of the program that is destroyed.
        let mut sigchld = signal(SignalKind::child()).context("failed to watch SIGCHLD")?;
        // Only the syscalls that the filter traps for the outgoing and the incoming traffic
        // create states of sockets, so the supervisor watches the sockets only when the filter
        // traps them. Otherwise it would wake for every socket that is destroyed in the network
        // namespace, and none of them would have a state.
        let sock_events = (traps.outgoing || traps.incoming).then(sockdiag::open);

        let wrapper = from_wrapper.wrapper.as_fd();
        let reaper = Reaper {
            program: &launched,
            status,
            wrapper,
            skipped: &state.skipped,
        };
        // The supervisor polls this only once the program has started, because the program
        // makes no trapped syscall before.
        let serving = async {
            let serve_dns = async {
                match dns {
                    Some(server) => server.run(state.proxy.clone(), setup).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                never = state.clone().serve_notifications(listener) => never,
                never = remote.watch_releases() => never,
                never = serve_dns => never,
                never = state.watch_sockets(sock_events) => never,
                never = state.terminate_on_proxy_loss(proxy_lost_rx) => never,
            }
        };

        // The handlers hold raw pointers of libc structs across awaits, so they aren't `Send`,
        // and run on the runtime's single thread anyway.
        let handlers = tokio::task::LocalSet::new();
        handlers
            .run_until(async {
                let mut reaped = pin!(reaper.run(&mut sigchld));
                let mut wrapper_watch = pin!(jobs::kill_program_with_wrapper(
                    wrapper,
                    launched.pidfd.as_fd()
                ));

                // While the intproxy starts the session, the program may die, for example from
                // a `^C`, or the wrapper may be killed, which kills the program too. Both end
                // the run.
                tokio::select! {
                    result = &mut reaped => return result,
                    _ = &mut wrapper_watch => unreachable!("watching the wrapper never ends"),
                    started = session_start.wait() => started?,
                }
                status
                    .send(&Status::SessionStarted, None)
                    .context("failed to report the session's start to the wrapper")?;
                // The program may have been stopped meanwhile, and the wrapper with it. The
                // wrapper then answers only once the reaper has reported that the program
                // continued.
                tokio::select! {
                    result = &mut reaped => return result,
                    _ = &mut wrapper_watch => unreachable!("watching the wrapper never ends"),
                    answered = status.wait_answer(Answer::SessionReported) => {
                        answered.context("failed to wait for the wrapper's answer")?
                    }
                }
                starter.start().context("failed to start the program")?;

                let mut serving = pin!(serving);
                let result = tokio::select! {
                    result = reaped => result,
                    _ = wrapper_watch => unreachable!("watching the wrapper never ends"),
                    _ = &mut serving => unreachable!("serving never ends"),
                };
                if let Err(error) = &result {
                    tracing::error!(
                        error = error.as_ref() as &dyn std::error::Error,
                        "the supervisor failed, terminating the program"
                    );
                    tokio::select! {
                        () = jobs::terminate_before_exit() => {}
                        _ = serving => unreachable!("serving never ends"),
                    }
                }
                result
            })
            .await
    })
}

/// What the handlers of the notifications share.
pub struct State {
    proxy: ProxyClient,

    /// The configuration, see [`read_config`].
    setup: &'static LayerSetup,

    remote: Rc<remote::Remote>,

    skipped: Skipped,

    net: Rc<Net>,

    /// The real `resolv.conf`, whose mock the program reads, when `feature.network.dns` is on, see
    /// [`files`] and [`dns`].
    resolv_conf: Option<Rc<RealResolvConf>>,

    /// The remote hostname, when `feature.hostname` is on, see [`hostname`].
    hostname: Hostname,

    /// The supervisor's end of the status channel, for the warnings of the handlers.
    status: Rc<SupervisorEnd>,
}

impl State {
    /// Receives the notifications, and [triages](Call::triage) each one right away. Never
    /// returns.
    ///
    /// When the listener fails, the program's processes would wait forever in their trapped
    /// syscalls, so the supervisor tells the user why, and terminates them.
    async fn serve_notifications(self: Rc<Self>, listener: Listener) -> Infallible {
        loop {
            match listener.recv().await {
                Ok(Some(notif)) => {
                    let call = Call::new(self.clone(), listener.clone(), notif);
                    match call.triage() {
                        Some(Handling::File { dummy }) => {
                            tokio::task::spawn_local(call.handle_file(dummy));
                        }
                        Some(Handling::Uname) => {
                            tokio::task::spawn_local(call.handle_uname());
                        }
                        Some(Handling::Socket) => {
                            tokio::task::spawn_local(call.handle_socket());
                        }
                        None => {}
                    }
                }
                Ok(None) => {
                    tracing::info!("no task uses the filter anymore");
                    std::future::pending::<()>().await
                }
                Err(error) => {
                    tracing::error!(%error, "failed to receive a seccomp notification");
                    self.status.report_to_user(&format!(
                        "the seccomp layer failed to receive the program's syscalls ({error}), \
                         terminating the program"
                    ));
                    jobs::terminate().await;
                }
            }
        }
    }

    /// Terminates the program when the intproxy connection is lost, as the `LD_PRELOAD` layer
    /// does, because the program can't work correctly without the remote anymore, and tells the
    /// user why. Never returns.
    async fn terminate_on_proxy_loss(
        &self,
        lost_rx: oneshot::Receiver<anyhow::Error>,
    ) -> Infallible {
        // The connection drops the sender without an error when it ends normally.
        let Ok(error) = lost_rx.await else {
            std::future::pending().await
        };

        tracing::error!(
            error = error.as_ref() as &dyn std::error::Error,
            "lost the intproxy connection, terminating the program"
        );
        self.status.report_to_user(&format!(
            "lost the connection to the intproxy ({error:#}), terminating the program"
        ));

        jobs::terminate().await
    }

    /// Tears down the state of the program's sockets that [`sockdiag`] reports destroyed, on the
    /// events socket from [`sockdiag::open`], when the supervisor handles the program's traffic.
    /// Never returns.
    ///
    /// When the watch fails, for example in an environment that restricts netlink, the supervisor
    /// reads the live sockets from `/proc/net` every [`sockdiag::PROC_NET_INTERVAL`] instead, see
    /// [`sockdiag::live_inodes`]. When that fails too, the supervisor continues rather than failing
    /// the run, because the program can work without it. But the intproxy's outgoing connections
    /// then stay open, and the ports of the closed listeners stay subscribed, until the program's
    /// session ends. A port that stays subscribed in the steal mode keeps taking the target's
    /// traffic, so the supervisor tells the user.
    async fn watch_sockets(&self, socket: Option<io::Result<netlink_sys::Socket>>) -> Infallible {
        let Some(socket) = socket else {
            std::future::pending().await
        };
        let on_event = |event| self.net.on_sock_event(event);
        let result = match socket {
            Ok(socket) => sockdiag::watch(socket, on_event).await,
            Err(error) => Err(error),
        };
        let Err(error) = result;
        tracing::warn!(
            %error,
            "the watch of the destroyed sockets failed, reading the live ones from /proc/net instead"
        );

        let mut ticks = tokio::time::interval(sockdiag::PROC_NET_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if !self.net.tracking() {
                continue;
            }
            on_event(SockEvent::DumpStarted);
            // `blocking` fails only with an `io::Error`, so the read's own error comes back as its
            // value.
            let live = blocking(|| Ok(sockdiag::live_inodes()))
                .await
                .map_err(procfs::ProcError::from)
                .flatten();
            match live {
                Ok(live) => on_event(SockEvent::ResyncInodes(live)),
                Err(error) => {
                    tracing::error!(%error, "failed to read the live sockets");
                    self.status.report_to_user(&format!(
                        "can't learn which sockets the program closes ({error}), so the ports of \
                         its closed listeners stay subscribed, and its closed connections stay \
                         open in the target, until it exits"
                    ));
                    std::future::pending::<()>().await
                }
            }
        }
    }
}

/// A trapped syscall that the supervisor handles.
pub struct Call {
    state: Rc<State>,

    /// The listener that the notification came from.
    listener: Listener,

    notif: Notification,

    mem: Memory,

    /// The time at which the supervisor received the notification, see [`wait`].
    trapped_at: Instant,

    /// The thread's `/proc/<tid>/task/<tid>/stat`, which the watch of a socket syscall opens, see
    /// [`wait`].
    thread_stat: RefCell<Option<File>>,

    /// The image of the thread, which [`Skipped`] looks up once for the syscall, see [`skip`].
    image: OnceCell<Rc<skip::Image>>,
}

impl Call {
    fn new(state: Rc<State>, listener: Listener, notif: Notification) -> Self {
        Self {
            state,
            listener,
            mem: Memory::new(notif.tid),
            notif,
            trapped_at: Instant::now(),
            thread_stat: RefCell::new(None),
            image: OnceCell::new(),
        }
    }

    /// The syscall's argument `index`, which is below 6.
    fn arg(&self, index: usize) -> u64 {
        self.notif.args.get(index).copied().unwrap_or_default()
    }

    /// Fails when the thread no longer waits for the syscall, because it was killed or it exited,
    /// see [`Listener::is_valid`].
    ///
    /// A handler must call this after every read of the thread's memory or descriptors, and right
    /// before every write into its memory, with no await in between, because the tid could have
    /// been reused, see [`memory`].
    fn ensure_valid(&self) -> CallResult<()> {
        if self.listener.is_valid(self.notif.id) {
            Ok(())
        } else {
            Err(CallError::Gone)
        }
    }

    /// Takes a copy of the thread's descriptor `fd`, with `pidfd_getfd`, see
    /// [`Self::ensure_valid`].
    fn take_fd(&self, fd: RawFd) -> CallResult<OwnedFd> {
        // The pidfd that the image's lookup keeps, if any, see `Skipped::thread_pidfd`.
        let pidfd = match self.state.skipped.thread_pidfd(self) {
            Some(pidfd) => pidfd,
            None => {
                let tid = rustix::process::Pid::from_raw(self.notif.tid).ok_or(Errno::ESRCH)?;
                let flags = PidfdFlags::from_bits_retain(libc::PIDFD_THREAD);
                Rc::new(pidfd_open(tid, flags)?)
            }
        };
        let fd = pidfd_getfd(pidfd.as_fd(), fd, PidfdGetfdFlags::empty())?;
        // The tid could have been reused before the supervisor took the descriptor.
        self.ensure_valid()?;

        Ok(fd)
    }

    /// Decides how to handle the trapped syscall, right after the supervisor has received it, on
    /// the runtime's thread. Returns how the syscall is handled, or [`None`] when it continues in
    /// the kernel right away.
    ///
    /// A data syscall, which is trapped on every descriptor, continues right away unless the
    /// descriptor is the dummy of a remote file, and so does a socket syscall that has nothing to
    /// fake.
    fn triage(&self) -> Option<Handling> {
        let notif = self.notif;
        tracing::trace!(tid = notif.tid, nr = notif.nr, args = ?notif.args, "trapped syscall");

        match self.state.remote.classify(self) {
            remote::Classified::Dummy(op) => return Some(Handling::File { dummy: Some(op) }),
            remote::Classified::Continue => {
                self.respond(Response::Continue);
                return None;
            }
            remote::Classified::Other => {}
        }

        if filter::NOTIFY_EXEC.contains(&notif.nr) {
            self.state.skipped.on_exec(notif.tid);
            self.respond(Response::Continue);
            return None;
        }

        // The filter traps `socket` only for the IPv6 sockets that `feature.network.ipv6` turns
        // off. Their creation fails as in the `LD_PRELOAD` layer, except in a skipped process, into
        // which the `LD_PRELOAD` layer doesn't load.
        if notif.nr == libc::SYS_socket {
            let response = if self.state.skipped.is_skipped(self) {
                Response::Continue
            } else {
                Response::error(Errno::EAFNOSUPPORT)
            };
            self.respond(response);
            return None;
        }

        // Only `feature.hostname` traps `uname`, see `hostname`.
        if notif.nr == libc::SYS_uname {
            if self.state.skipped.is_skipped(self) {
                self.respond(Response::Continue);
                return None;
            }
            return Some(Handling::Uname);
        }

        if filter::is_socket_syscall(notif.nr) && !self.state.net.continues_immediately(notif.nr) {
            return Some(Handling::Socket);
        }

        // When the fs configuration keeps every file local, the path syscalls continue too, unless
        // the program may read the mocked `resolv.conf`, see `files`. The path syscalls of a
        // skipped process continue as well. The dummies that the process inherited, which hold its
        // remote files, still work: the supervisor handles their data syscalls (see
        // `remote::Remote::classify`), and the path syscalls with an empty path on them, which
        // `files` applies to the dummy.
        if filter::is_path_syscall(notif.nr)
            && (self.state.setup.fs_hooks_enabled() || self.state.resolv_conf.is_some())
            && (!self.state.skipped.is_skipped(self)
                || self.state.remote.is_empty_path_on_dummy(self))
        {
            Some(Handling::File { dummy: None })
        } else {
            self.respond(Response::Continue);
            None
        }
    }

    /// Executes a socket syscall, and delivers its result. See [`net`] for how it waits.
    async fn handle_socket(self) {
        match self.catching(self.state.net.handle(&self)).await {
            Handled::Respond(response) => self.respond(response),
            Handled::Delivered => {}
        }
    }

    /// Executes a `uname` with the remote hostname, and delivers its result. Like a file syscall,
    /// it holds the thread until it completes, see [`Self::handle_file`].
    async fn handle_uname(self) {
        let reply = tokio::select! {
            biased;
            reply = self.catching(self.state.hostname.uname(&self)) => reply,
            () = self.gone() => return,
        };
        self.deliver(reply);
    }

    /// Executes a file syscall, and delivers its result.
    ///
    /// The supervisor can't undo the file syscalls that it executes: the path syscalls, and the
    /// data syscalls on dummies. It executes them through the intproxy, on the blocking pool, or
    /// with `SECCOMP_IOCTL_NOTIF_ADDFD`, and a signal doesn't interrupt a local syscall on a
    /// regular file either. So they behave as on a hard NFS mount (`TASK_KILLABLE`): the thread
    /// is held until the operation completes, or until an intproxy request misses its deadline and
    /// the syscall fails with `EIO`, see [`ProxyClient::request_in_time`]. Signals, stops and
    /// debuggers wait meanwhile, and reach the thread right after the reply, see [`wait`]. So the
    /// program never sees `EINTR`, even without `SA_RESTART`, and every operation is executed
    /// once: a signal never makes an `open(O_EXCL)` fail with `EEXIST`, for example.
    ///
    /// Only a fatal signal ends the hold early, and the operation is then dropped, as the kernel
    /// drops the result of a killed syscall, see [`Self::gone`]. The supervisor doesn't finish the
    /// operation instead, because the operation may wait for a local descriptor without a deadline
    /// (see [`remote`]), and the supervisor's copy of the descriptor would keep it open meanwhile.
    /// Only the creation of a remote file finishes, so that the file gets its mode, see [`files`].
    ///
    /// * `dummy` - the operation of a data syscall on a dummy, or [`None`] for a path syscall.
    async fn handle_file(self, dummy: Option<remote::DummyOp>) {
        let operation = async {
            match dummy {
                Some(op) => self.state.remote.emulate(&self, op).await,
                None => self.handle_path().await.into(),
            }
        };
        let reply = tokio::select! {
            biased;
            reply = self.catching(operation) => reply,
            () = self.gone() => {
                tracing::debug!(
                    tid = self.notif.tid,
                    nr = self.notif.nr,
                    "the thread is gone, the operation is dropped"
                );
                return;
            }
        };
        self.deliver(reply);
    }

    /// Runs a handler, and fails the syscall with `EIO` when the handler panics, because a panic
    /// must not leave the program's thread waiting forever.
    ///
    /// Not an `async fn`, which would store the handler's future twice.
    fn catching<T: From<Response>>(
        &self,
        handler: impl Future<Output = T>,
    ) -> impl Future<Output = T> {
        let Notification { tid, nr, .. } = self.notif;
        AssertUnwindSafe(handler).catch_unwind().map(move |result| {
            result.unwrap_or_else(|_| {
                tracing::error!(tid, nr, "syscall handler panicked");
                Response::error(Errno::EIO).into()
            })
        })
    }

    fn respond(&self, response: Response) {
        self.deliver(response.into());
    }

    /// Delivers the reply with [`Self::try_deliver`], and [releases](Reply::release) it when the
    /// thread is gone.
    ///
    /// The kernel installs an injected descriptor in the thread's descriptor table, which can fail
    /// while the thread still waits, for example with `EMFILE` at the program's `RLIMIT_NOFILE`.
    /// The syscall then fails with that error, as an `open` in the kernel would.
    fn deliver(&self, reply: Reply) {
        if let Err((error, reply)) = self.try_deliver(reply) {
            if matches!(reply.response, Response::InjectFd { .. })
                && self.listener.is_valid(self.notif.id)
            {
                tracing::debug!(
                    tid = self.notif.tid,
                    nr = self.notif.nr,
                    %error,
                    "failed to inject a descriptor"
                );
                reply.release();
                self.deliver(Response::error(error).into());
                return;
            }
            tracing::debug!(
                tid = self.notif.tid,
                nr = self.notif.nr,
                %error,
                "the thread is gone, the result is dropped"
            );
            reply.release();
        }
    }

    /// Writes the results of the reply into the program's memory, and completes the syscall.
    /// Gives the reply back when the thread no longer waits for the syscall.
    ///
    /// The validity check comes right before the writes, with no await in between. A failed write
    /// fails the syscall with `EFAULT`, like the kernel's `copy_to_user`.
    fn try_deliver(&self, reply: Reply) -> Result<(), (CallError, Reply)> {
        let Reply {
            mut response,
            mut writes,
        } = reply;
        let id = self.notif.id;
        if !writes.is_empty() {
            if !self.listener.is_valid(id) {
                return Err((CallError::Gone, Reply { response, writes }));
            }
            let parts = writes.iter().map(|(addr, data)| (*addr, data.as_slice()));
            let total: usize = writes.iter().map(|(_, data)| data.len()).sum();
            if self.mem.write_parts(parts) < total {
                tracing::debug!(
                    tid = self.notif.tid,
                    nr = self.notif.nr,
                    "failed to write a result"
                );
                response = Response::error(Errno::EFAULT);
                writes = Vec::new();
            }
        }

        if !matches!(response, Response::Continue) {
            tracing::trace!(
                tid = self.notif.tid,
                nr = self.notif.nr,
                ?response,
                "emulated syscall"
            );
        }

        self.listener
            .respond(id, response)
            .map_err(|(error, response)| (error.into(), Reply { response, writes }))
    }
}

/// Why a handler of a trapped syscall stops before it has the syscall's result.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// The thread no longer waits for the syscall, because it was killed or it exited, see
    /// [`Call::ensure_valid`]. Nothing can reply to it anymore.
    #[error("the thread no longer waits for the syscall")]
    Gone,

    /// The remote leaves a path request to the local filesystem: the operator's policy made the
    /// path local (`ResponseError::OpenLocal`), or the remote doesn't support the request
    /// (`ResponseError::NotImplemented`). The `LD_PRELOAD` layer then executes the operation
    /// locally, and so does the supervisor, see [`proxy::ProxyClient::file_request`].
    #[error("the remote left the operation to the local filesystem: {0}")]
    LeftLocal(Box<ResponseError>),

    /// The syscall fails, with the error's errno, or with `EIO` when it has none.
    #[error(transparent)]
    Io(#[from] io::Error),

    /// The supervisor can't read the umask of the trapped thread, which it needs to create a
    /// file, see `Call::thread_umask`. The source is [`None`] when `/proc/<tid>/status` has no
    /// umask, as before Linux 4.7.
    #[error("failed to read the umask of the trapped thread")]
    Umask(#[source] Option<procfs::ProcError>),
}

/// The result of a handler of a trapped syscall, see [`CallError`].
pub type CallResult<T> = Result<T, CallError>;

impl CallError {
    /// The errno of a [`CallError::Io`].
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io(error) => error.raw_os_error(),
            Self::Gone | Self::LeftLocal(..) | Self::Umask(..) => None,
        }
    }
}

impl From<Errno> for CallError {
    fn from(errno: Errno) -> Self {
        Self::Io(errno.into())
    }
}

impl From<rustix::io::Errno> for CallError {
    fn from(errno: rustix::io::Errno) -> Self {
        Self::Io(errno.into())
    }
}

/// How a trapped syscall that doesn't continue right away is handled, see [`Call::triage`].
enum Handling {
    /// A file syscall, see [`Call::handle_file`].
    File {
        /// The operation of a data syscall on a dummy, or [`None`] for a path syscall.
        dummy: Option<remote::DummyOp>,
    },

    /// A `uname`, see [`Call::handle_uname`].
    Uname,

    /// A socket syscall, see [`Call::handle_socket`].
    Socket,
}

/// Runs an operation that may block on the blocking pool, because the runtime's thread must keep
/// answering the program's other syscalls meanwhile. A local file operation, for example, blocks
/// for as long as its filesystem takes, and a FUSE filesystem that the program serves itself
/// answers only once the supervisor has answered the trapped syscalls of the program's server.
///
/// Fails with `EIO` when the operation doesn't finish, because it panicked, or because the runtime
/// is shutting down.
async fn blocking<T, F>(operation: F) -> io::Result<T>
where
    F: FnOnce() -> io::Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .unwrap_or_else(|_| Err(Errno::EIO.into()))
}

/// How a syscall completes: the response, and the results to write into the program's memory
/// right before it.
///
/// The data syscalls on remote files defer their writes, like the buffer of a `stat`, to the
/// delivery, which does the validity check, the writes and the response in one step. So no
/// handler has to place the check right before its writes itself, and the results of a thread
/// that is gone are never written. Only the reads write their data themselves, because the count
/// that they return depends on how much of it the program's memory takes, see [`remote`].
#[derive(Debug)]
pub struct Reply {
    pub response: Response,

    /// The results to write into the program's memory, as `(address, bytes)`, in the order of the
    /// writes, which come after a validity check, see [`Call::try_deliver`].
    pub writes: Vec<(u64, Vec<u8>)>,
}

impl From<Response> for Reply {
    fn from(response: Response) -> Self {
        Self {
            response,
            writes: Vec::new(),
        }
    }
}

impl Reply {
    /// Drops a result that nobody gets. A descriptor, for example of a local path that the
    /// supervisor opened, may be on a slow filesystem where closing flushes, so it's closed on the
    /// blocking pool. The dummy of a remote file is then released, see [`remote`].
    fn release(self) {
        if let Response::InjectFd { fd, .. } = self.response {
            // The task owns the descriptor, which it drops on its thread.
            tokio::task::spawn_blocking(move || drop(fd));
        }
    }
}

/// Reaps the supervisor's children until only the program is left, as a zombie, and reports the
/// program's state to the wrapper.
///
/// The wrapper mirrors the program's stops and continues, see [`crate::wrapper`]. It stops itself,
/// except with `SIGSTOP`, which it can't block, so the supervisor stops it. After it reports
/// [`Status::Continued`], the supervisor also sends the wrapper `SIGCONT`, because the wrapper may
/// have stopped itself while the status was on its way.
///
/// The supervisor never reaps the program, because the program's session in the intproxy, which
/// registers the program's pid (see [`serve`]), lasts as long as any of the
/// program's processes, like its daemons. A zombie keeps its pid. If another process got the pid,
/// the intproxy would kill that process with `SIGKILL` when it loses the agent. When the supervisor
/// exits, the zombie is reparented to `init`, or to the supervisor's own subreaper. So the
/// supervisor learns the program's exit with `WNOWAIT`, and reaps each of its other children by its
/// pid, because `waitpid(-1)` would reap the program too.
struct Reaper<'a> {
    program: &'a Launched,

    /// The supervisor's end of the status channel.
    status: &'a SupervisorEnd,

    /// A pidfd of the wrapper.
    wrapper: BorrowedFd<'a>,

    /// The skipped processes, which the reaper removes the reaped ones from, see [`skip`].
    skipped: &'a Skipped,
}

impl Reaper<'_> {
    /// Reaps the children whenever `sigchld` reports that their state changed. Returns once none
    /// of the program's processes is left.
    ///
    /// When it fails to list the children temporarily, for example with `EMFILE`, it lists them
    /// again at the next `SIGCHLD`, or 100 ms later, rather than ending the run, which would
    /// terminate the program.
    async fn run(&self, sigchld: &mut Signal) -> anyhow::Result<()> {
        /// How often the reaper tries again to list the children after it has failed.
        const LIST_RETRY_INTERVAL: Duration = Duration::from_millis(100);

        /// What the reaper last reported to the wrapper of the program's state.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Reported {
            /// The program runs.
            Running,

            /// The program stopped, and the wrapper mirrors the stop.
            Stopped,

            /// The program exited.
            Exited,
        }

        let program = self.program.pid;
        let mut reported = Reported::Running;
        loop {
            if reported != Reported::Exited {
                // The wait leaves out `WEXITED`, which would reap the program.
                while let Some(state) = self
                    .program
                    .next_state_change(WaitIdOptions::STOPPED | WaitIdOptions::CONTINUED)?
                {
                    if state.continued() {
                        tracing::info!(pid = program, "the program continued");
                        reported = Reported::Running;
                        self.report(&Status::Continued);
                        self.signal_wrapper(libc::SIGCONT);
                    } else {
                        let signal = state.stopping_signal().unwrap_or_default();
                        tracing::info!(pid = program, signal, "the program stopped");
                        reported = Reported::Stopped;
                        self.report(&Status::Stopped { signal });
                        if signal == libc::SIGSTOP {
                            self.signal_wrapper(libc::SIGSTOP);
                        }
                    }
                }
                if let Some(state) = self
                    .program
                    .next_state_change(WaitIdOptions::EXITED | WaitIdOptions::NOWAIT)?
                {
                    let exit = match state.exit_status() {
                        Some(code) => Status::Exited { code },
                        None => Status::Signaled {
                            signal: state.terminating_signal().unwrap_or_default(),
                        },
                    };
                    tracing::info!(pid = program, ?exit, "the program exited");
                    self.skipped.on_exit(program);
                    self.report(&exit);
                    // A program that dies while it's stopped, for example from `SIGKILL`, never
                    // continues, so the stopped wrapper would never read its exit status.
                    if reported == Reported::Stopped {
                        self.signal_wrapper(libc::SIGCONT);
                    }
                    reported = Reported::Exited;
                }
            }

            // Read again after each reap, because the reaped child's own children have been
            // adopted by then.
            let mut listed = true;
            loop {
                let children = match jobs::children() {
                    Ok(children) => children,
                    // The kernel lacks the lists, see `jobs::children`.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Err(error).context("failed to list the program's processes");
                    }
                    // Other errors are temporary, like `EMFILE` when the supervisor is out of
                    // descriptors for a moment.
                    Err(error) => {
                        tracing::warn!(%error, "failed to list the program's processes, retrying");
                        listed = false;
                        break;
                    }
                };
                let mut others = children
                    .into_iter()
                    .filter(|&pid| pid != program)
                    .peekable();
                if others.peek().is_none() && reported == Reported::Exited {
                    tracing::info!("none of the program's processes is left");
                    return Ok(());
                }
                let mut reaped = false;
                for pid in others {
                    let Some(child) = rustix::process::Pid::from_raw(pid) else {
                        continue;
                    };
                    if let Ok(Some((_, status))) = waitpid(Some(child), WaitOptions::NOHANG) {
                        tracing::info!(pid, wstatus = status.as_raw(), "reaped");
                        self.skipped.on_exit(pid);
                        reaped = true;
                    }
                }
                if !reaped {
                    break;
                }
            }

            if listed {
                sigchld.recv().await;
            } else {
                tokio::select! {
                    _ = sigchld.recv() => {}
                    () = tokio::time::sleep(LIST_RETRY_INTERVAL) => {}
                }
            }
        }
    }

    /// Sends the status to the wrapper. When the wrapper is gone, the reaper continues without it.
    fn report(&self, status: &Status) {
        if let Err(error) = self.status.send(status, None) {
            tracing::debug!(%error, ?status, "failed to report to the wrapper");
        }
    }

    fn signal_wrapper(&self, signal: libc::c_int) {
        if let Err(error) = sys::pidfd_send_signal(self.wrapper, signal) {
            tracing::debug!(signal, %error, "failed to signal the wrapper");
        }
    }
}
