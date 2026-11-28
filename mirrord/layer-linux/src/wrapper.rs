//! The wrapper role: what the user runs in place of the program.
//!
//! The wrapper:
//!
//! - connects to the intproxy at `MIRRORD_LAYER_INTPROXY_ADDR`, the variable that the CLI sets for
//!   the `LD_PRELOAD` layer too, so that the user sees right away when the intproxy can't be
//!   reached;
//! - runs the supervisor as its child, with the same executable, in a process group of its own,
//!   see [`Supervisor::spawn`]. The supervisor later leaves the group for a session of its own,
//!   see `supervisor::jobs`;
//! - hands its `ITIMER_REAL` over to the program, see [`RealTimer`];
//! - forwards the signals of [`forwarded_signals`] to the program, through the pidfd from
//!   [`Status::Started`]. It doesn't forward three kinds of signals: the signals that the terminal
//!   generated, because the program receives those directly as a member of the same process
//!   group; the signals that the supervisor sent; and the signals that the kernel sent for the
//!   wrapper's own syscalls, see [`Forwarder::handle`];
//! - mirrors the program's stops ([`Status::Stopped`]) for the shell's job control, see below;
//! - prints the errors and warnings that the supervisor reports ([`Status::Message`]);
//! - prints `Ready!` once the program's session has started ([`Status::SessionStarted`]), when
//!   `mirrord exec` asks for it with `MIRRORD_LAYER_READY`, as the `LD_PRELOAD` layer does, and
//!   then replaces its stdin and stdout with `/dev/null`. The supervisor starts the program only
//!   once the wrapper has answered, so that `Ready!` comes before the program's output;
//! - exits as soon as the supervisor reports the program's exit, with the program's exit code. When
//!   a signal killed the program, the wrapper kills itself with the same signal, without dumping
//!   core, so that the shell reports the same death. When the signal doesn't kill the wrapper, it
//!   exits with `128 + signal`, like the init process of a container does;
//! - kills the program when the supervisor dies before it, because the program's trapped syscalls
//!   would then fail with `ENOSYS`. The program's other processes, like daemons, keep running,
//!   because only the supervisor knows them.
//!
//! The wrapper doesn't wait for the supervisor, which runs as long as any of the program's
//! processes lives, daemons included.
//!
//! # Signals
//!
//! The wrapper has a single thread and doesn't use Tokio. It blocks the forwarded signals before it
//! does anything else, so that none is lost, and reads them from a `signalfd`, which it polls
//! together with the status channel. Threads inherit the signal mask, so a thread that the logger
//! starts can't receive the signals either. The supervisor gets the signal mask that the wrapper
//! was executed with, rather than the wrapper's, and passes it on to the program.
//!
//! The supervisor also inherits the dispositions that the wrapper was executed with, see
//! [`Supervisor::spawn`]. So the wrapper restores the original dispositions of `SIGPIPE` (see
//! [`sys::original_sigpipe`]), and of `SIGCHLD`, which the wrapper sets to its default action.
//!
//! A signal that a process queued with `sigqueue(3)` reaches the program with its value and its
//! sender, as if the sender had queued it to the program itself. Every other signal that the
//! wrapper forwards reaches the program with `SI_USER` as its code, and the wrapper as its sender.
//!
//! The wrapper queues the signals that it receives before [`Status::Started`], including the ones
//! that the terminal generated: the program may not have existed, or joined the process group,
//! when the terminal sent them. When [`Status::Started`] comes, the wrapper forwards the queued
//! signals and the pending ones, and only then answers the supervisor with [`Answer::Forwarded`].
//! The supervisor starts the program only once it has the answer. Among the pending signals may
//! be one that the terminal sent after the program joined the process group, which the program
//! then received directly too: the wrapper can't tell when the terminal sent it.
//! The program can't tell that it got the signal twice either: both copies come before the
//! supervisor's child executes the program, while the child's dispositions can only be the default
//! actions and `SIG_IGN`, for which a signal that comes twice acts like one that comes once.
//!
//! A signal that a process other than the terminal sends to the whole job, like `kill %1` from a
//! shell, `timeout(1)`, or `kill(0, ...)` from a process of the job, reaches the program twice:
//! directly, as a member of the job, and from the wrapper, which forwards its own copy. A program
//! that handles the signal sees both, unless the second one comes while the first is still
//! pending. The wrapper can't tell such a signal from one sent to the wrapper alone, whose
//! `siginfo_t` is the same, and it must forward the latter, because an IDE or a container runtime
//! sends its stop signal to the wrapper alone. The program can't leave the job to get one copy
//! either. In a process group of its own, the program's parent, the supervisor, would be in
//! another session, so the kernel would consider the group orphaned and discard the terminal's
//! stop signals, see `supervisor::jobs`. And the wrapper would then have to forward a signal
//! either to the program alone or to the program's whole process group. Without the seccomp
//! layer, `kill %1` reaches the program's children in the job too, and `docker stop` reaches the
//! program alone, so either choice would get one of them wrong.
//!
//! # Stops
//!
//! The wrapper never stops on the stop signals that it receives, which it blocks, because the
//! program may ignore them. Instead, when the supervisor reports that the program stopped, the
//! wrapper stops itself with the same signal, so that the shell sees the job stopped (see
//! [`EventLoop::stop_self`]). On `^Z`, the terminal sends `SIGTSTP` to both the wrapper and the
//! program, but only the program acts on it. The shell continues the job with `SIGCONT` sent to
//! the whole process group, which resumes both the wrapper and the program. When the program is
//! continued in another way, the supervisor sends the wrapper `SIGCONT`. `SIGSTOP` can't be
//! blocked, so the supervisor stops the wrapper with it directly.
//!
//! Two sequences aren't mirrored:
//!
//! - When the stopped program alone gets `SIGCONT`, and exits right away, `waitpid` reports only
//!   the exit. The wrapper then stays stopped, with the exit status on the status channel, until
//!   the shell continues it, for example with `fg`.
//! - When a process sends `SIGSTOP` to the wrapper alone, as an IDE may do to pause the process
//!   that it started, only the wrapper stops, and the program keeps running. The stopped wrapper
//!   forwards no signal, so a `SIGTERM` that follows reaches the program only after a `SIGCONT`.
//!   Without the seccomp layer, the `SIGSTOP` would stop the program. The other stop signals,
//!   which the wrapper blocks, reach the program, see [`Forwarder`].

use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    mem,
    net::{SocketAddr, TcpStream},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, ExitStatus},
    time::Duration,
};

use anyhow::{Context, anyhow};
use mirrord_command::resolve_command;
use mirrord_config::{MIRRORD_LAYER_INTPROXY_ADDR, MIRRORD_LAYER_READY};
use mirrord_layer_lib::ready::ReadyRequest;
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        prctl,
        resource::{Resource, setrlimit},
        signal::{
            SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, sigaction, sigprocmask,
        },
        signalfd::{self, SfdFlags},
    },
    unistd::getpgrp,
};
use rustix::process::{PidfdFlags, pidfd_open};

use crate::{
    status::{self, Answer, ChannelError, Status, SupervisorEnd, WrapperEnd},
    supervisor::{HANDOVER_ENV, HIDDEN_LOADER_VARIABLE_PREFIX, Handover, launch::RealTimer},
    sys,
};

#[cfg(test)]
mod tests;

/// The signals that the wrapper forwards to the program: every signal that a process can catch,
/// because a program can handle any of them in its own way, for example as the `STOPSIGNAL` of its
/// container image, except:
///
/// - `SIGKILL` and `SIGSTOP`, which no process can block or catch. They act on the wrapper, see
///   the module docs for `SIGSTOP`;
/// - `SIGCHLD`, which the kernel sends the wrapper when its own child, the supervisor, exits;
/// - 32 and 33, which glibc and musl keep for their threads, and which glibc doesn't let a
///   process block.
///
/// The real-time signals start at 34 with every libc. musl's `SIGRTMIN` is 35, because musl keeps
/// 34 for its threads too, but a program built with glibc or Go handles 34 like any other
/// real-time signal. Blocking it doesn't hurt the wrapper built with musl, which never makes the
/// calls that send 34 to every thread of the process, like `setuid`.
fn forwarded_signals() -> impl Iterator<Item = libc::c_int> {
    /// The first real-time signal that the libcs leave to the programs.
    const FIRST_FORWARDED_REAL_TIME: libc::c_int = 34;

    let standard =
        (1..32).filter(|&signal| ![libc::SIGKILL, libc::SIGSTOP, libc::SIGCHLD].contains(&signal));
    standard.chain(FIRST_FORWARDED_REAL_TIME..=libc::SIGRTMAX())
}

/// Runs the wrapper, and exits with the program's exit status.
///
/// The variables of the environment that the dynamic loader reads must be hidden, see
/// [`hidden_loader_variable`].
///
/// * `prefix` - the arguments before the role's name with which this executable runs a role, see
///   [`crate::Role::run`].
/// * `executable` - the path of the program's executable, or [`None`] to look `command[0]` up in
///   `PATH`, like a shell does.
/// * `exec_errno_fd` - the number of the inherited descriptor of `mirrord ci start`'s pipe, see
///   the wrapper's `--exec-errno-fd` in [`crate::Role`].
/// * `command` - the program's arguments, starting with the program's `argv[0]`.
pub fn main(
    prefix: &[&str],
    executable: Option<PathBuf>,
    exec_errno_fd: Option<RawFd>,
    command: Vec<OsString>,
) -> ! {
    // This must run before the wrapper opens anything, see `ensure_stdio_open`. The signals are
    // blocked before the logger can start a thread, see the module docs.
    let started = sys::ensure_stdio_open().and_then(|()| {
        let signals = SignalFd::new(forwarded_signals())?;
        Ok((signals, RealTimer::take()?))
    });

    mirrord_layer_lib::logging::init_tracing();

    let result = match started {
        Ok((signals, real_timer)) => run(
            prefix,
            executable.as_deref(),
            exec_errno_fd,
            command,
            &signals,
            real_timer,
        ),
        Err(error) => Err(error.into()),
    };
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            tracing::error!(
                error = error.as_ref() as &dyn std::error::Error,
                "wrapper failed"
            );
            eprintln!("mirrord: the seccomp layer's wrapper failed: {error:#}");
            1
        }
    };

    std::process::exit(code)
}

/// Runs the supervisor, and then forwards signals until the program exits. Returns the wrapper's
/// exit code.
///
/// * `real_timer` - the wrapper's `ITIMER_REAL`, which the program gets, if it was armed.
fn run(
    prefix: &[&str],
    executable: Option<&Path>,
    exec_errno_fd: Option<RawFd>,
    command: Vec<OsString>,
    signals: &SignalFd,
    real_timer: Option<RealTimer>,
) -> anyhow::Result<i32> {
    tracing::info!(?executable, exec_errno_fd, ?command, "wrapper starting");

    let exec_errno = exec_errno_fd
        // SAFETY: `mirrord ci start` passes the descriptor to the wrapper alone.
        .map(|fd| unsafe { sys::take_inherited_fd(fd) })
        .transpose()
        .context("failed to take the descriptor of `--exec-errno-fd`")?;
    let intproxy = connect_intproxy().context("failed to connect to the intproxy")?;
    let (status, supervisor_status) =
        status::pair().context("failed to create the status channel")?;
    let own_pidfd = pidfd_open(rustix::process::getpid(), PidfdFlags::empty())
        .context("failed to open a pidfd of the wrapper")?;

    let mut supervisor = Supervisor::spawn(
        prefix,
        executable,
        command,
        sys::original_sigmask(),
        Inherited {
            status: supervisor_status,
            intproxy: intproxy.into(),
            wrapper_pidfd: own_pidfd,
            exec_errno,
            real_timer,
        },
    )
    .context("failed to run the supervisor")?;

    // Only the program needs these, and the wrapper lives as long as the program. A peer of the
    // program waits for EOF until every copy of a pipe's end is closed, so it would wait for the
    // wrapper too, for example after a program closes its stdout to end its output. The wrapper
    // replaces its stdin and stdout with `/dev/null` once the program's session has started, see
    // `EventLoop::on_status`, and keeps its stderr, for the errors that it prints.
    for fd in sys::inherited_fds() {
        let _ = nix::unistd::close(fd);
    }

    let mut event_loop = EventLoop {
        signals,
        status: &status,
        forwarder: Forwarder::new(supervisor.pid()),
        stop: None,
        message_reported: false,
        ready: std::env::var_os(MIRRORD_LAYER_READY)
            .and_then(|request| ReadyRequest::for_this_process(&request)),
    };
    match event_loop.run()? {
        Outcome::Exited { code } => {
            tracing::info!(code, "the program exited");
            Ok(code)
        }
        Outcome::Signaled { signal } => {
            tracing::info!(signal, "the program was killed by a signal");
            Ok(die_by_signal(signal))
        }
        Outcome::SupervisorLost => {
            event_loop.forwarder.kill_program();
            let supervisor_status = supervisor.reap();
            tracing::error!(
                ?supervisor_status,
                "the status channel closed without the program's exit status"
            );
            // The supervisor's own report says more than this.
            if !event_loop.message_reported {
                match supervisor_status {
                    Some(status) => {
                        eprintln!(
                            "mirrord: the seccomp layer's supervisor died unexpectedly ({status})"
                        )
                    }
                    None => eprintln!(
                        "mirrord: the seccomp layer's supervisor closed the status channel \
                         unexpectedly"
                    ),
                }
            }
            Ok(1)
        }
    }
}

/// Connects to the intproxy at the address in `MIRRORD_LAYER_INTPROXY_ADDR`.
fn connect_intproxy() -> anyhow::Result<TcpStream> {
    /// How long the wrapper waits for the intproxy to accept its connection.
    const INTPROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

    let address = std::env::var(MIRRORD_LAYER_INTPROXY_ADDR).map_err(|_| {
        anyhow!("{MIRRORD_LAYER_INTPROXY_ADDR} isn't set, run the program with mirrord")
    })?;
    let address: SocketAddr = address
        .parse()
        .with_context(|| format!("invalid {MIRRORD_LAYER_INTPROXY_ADDR} {address:?}"))?;

    let stream = TcpStream::connect_timeout(&address, INTPROXY_CONNECT_TIMEOUT)?;
    // The supervisor's requests are small and wait for their responses, as the `LD_PRELOAD`
    // layer's do.
    stream.set_nodelay(true)?;

    Ok(stream)
}

/// What the wrapper passes to the supervisor alone, see [`Supervisor::spawn`].
struct Inherited {
    /// The supervisor's end of the status channel.
    status: SupervisorEnd,

    /// The connection to the intproxy.
    intproxy: OwnedFd,

    /// A pidfd of the wrapper, which the supervisor watches, so that it kills the program when the
    /// wrapper dies first, see `supervisor::jobs`.
    wrapper_pidfd: OwnedFd,

    /// The write end of `mirrord ci start`'s pipe that tells whether the program is executed, if
    /// the wrapper got one, see [`Handover::exec_errno`].
    exec_errno: Option<OwnedFd>,

    /// The wrapper's `ITIMER_REAL`, if it was armed.
    real_timer: Option<RealTimer>,
}

/// The supervisor, the wrapper's child.
struct Supervisor {
    child: Child,
}

impl Supervisor {
    /// Runs the supervisor as the wrapper's child, in a new process group.
    ///
    /// The supervisor inherits the `inherited` descriptors, whose numbers it finds in the
    /// [`Handover`], and every descriptor without `FD_CLOEXEC`, for the program. The wrapper's
    /// copies of `inherited` close when this returns, so that only the supervisor holds them, and
    /// the wrapper sees the end of the status channel when the supervisor dies. The handover also
    /// holds the wrapper's process group, which the program joins, the path of the program's
    /// executable, and the wrapper's `ITIMER_REAL` (see [`RealTimer`]). It replaces an inherited
    /// handover, for example one from a container image.
    ///
    /// The supervisor gets the wrapper's environment, whose variables that the dynamic loader reads
    /// are hidden already, see [`hidden_loader_variable`].
    ///
    /// The supervisor gets `mask`, the signal mask that the wrapper was executed with (see
    /// [`sys::original_sigmask`]), rather than the wrapper's, which blocks the forwarded signals.
    /// It also gets the original dispositions of `SIGPIPE` (see [`sys::original_sigpipe`]) and of
    /// `SIGCHLD`, which the wrapper sets to `SIG_DFL` for itself. With `SIGCHLD` ignored, the
    /// kernel would reap the supervisor itself, and the wrapper couldn't tell how the supervisor
    /// died, see [`Self::reap`].
    ///
    /// * `prefix` - the arguments before the role's name with which this executable runs a role,
    ///   see [`crate::Role::run`].
    fn spawn(
        prefix: &[&str],
        executable: Option<&Path>,
        command: Vec<OsString>,
        mask: SigSet,
        inherited: Inherited,
    ) -> anyhow::Result<Self> {
        let pgid = getpgrp();

        let sigpipe = sys::original_sigpipe();
        let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        // SAFETY: `SIG_DFL` runs no code in the wrapper.
        let sigchld = unsafe { sigaction(Signal::SIGCHLD, &default) }?;
        let forwarded = sigset_of(forwarded_signals());

        let status = inherited.status.as_fd().as_raw_fd();
        let intproxy = inherited.intproxy.as_raw_fd();
        let wrapper_pidfd = inherited.wrapper_pidfd.as_raw_fd();
        let exec_errno = inherited.exec_errno.as_ref().map(AsRawFd::as_raw_fd);
        let handover = Handover {
            status,
            wrapper_pidfd,
            intproxy,
            exec_errno,
            pgid: pgid.as_raw(),
            executable: executable.map(|executable| executable.as_os_str().to_owned()),
            real_timer: inherited.real_timer,
        };

        // The supervisor is the same executable as the wrapper.
        let mut supervisor = resolve_command(std::env::current_exe()?);
        supervisor
            .args(prefix)
            .args(["supervisor", "--"])
            .args(command)
            .env(
                HANDOVER_ENV,
                serde_json::to_string(&handover).context("failed to encode the handover")?,
            )
            // Only the wrapper prints `Ready!`, so the program must not get the request.
            .env_remove(MIRRORD_LAYER_READY)
            .process_group(0);

        // SAFETY: each call in the hook is async-signal-safe, because it makes only its syscall.
        unsafe {
            supervisor.pre_exec(move || {
                // The child is in the job until `process_group` moves it out, so it may get the
                // terminal's signals, like a `^C`. They stay pending, because the child inherits
                // the wrapper's signal mask, and would kill the supervisor once it unblocks them.
                // The wrapper gets them too.
                discard_pending(&forwarded);
                sigprocmask(SigmaskHow::SIG_SETMASK, Some(&mask), None)?;

                sigaction(Signal::SIGCHLD, &sigchld)?;
                if libc::signal(libc::SIGPIPE, sigpipe) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }

                for fd in [status, intproxy, wrapper_pidfd]
                    .into_iter()
                    .chain(exec_errno)
                {
                    Errno::result(libc::fcntl(fd, libc::F_SETFD, 0))?;
                }
                Ok(())
            });
        }

        let child = supervisor.spawn()?;
        tracing::info!(pid = child.id(), %pgid, "supervisor spawned");

        Ok(Self { child })
    }

    fn pid(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    /// Returns the supervisor's exit status, if it exits within a short time.
    ///
    /// The supervisor closes the status channel slightly before it can be reaped.
    fn reap(&mut self) -> Option<ExitStatus> {
        for _ in 0..10 {
            if let Some(status) = self.child.try_wait().ok().flatten() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        None
    }
}

/// The name under which the wrapper and the supervisor get the program's variable `name`, or
/// [`None`] when the variable keeps its name.
///
/// The hidden variables are the ones that the dynamic loader or the libc reads as an executable
/// starts, like `LD_PRELOAD`, `LD_LIBRARY_PATH` and `GLIBC_TUNABLES`. The wrapper and the
/// supervisor run with the program's environment, which the program inherits from them, but they
/// can be a dynamically linked executable, like the CLI, whose own loading these variables would
/// change. With `LD_TRACE_LOADED_OBJECTS`, for example, the loader would list the executable's
/// libraries and exit before the program ran. So the process that executes the wrapper with the
/// program's environment passes these variables under the names that this returns, and the
/// supervisor gives them back their own names before it executes the program, see
/// [`revealed_loader_variable`].
///
/// A hidden name is the variable's name after a prefix. A variable whose name starts with the
/// prefix already gets the prefix once more, so that the supervisor gives it back its own name too,
/// rather than taking it for a hidden variable of the loader.
pub fn hidden_loader_variable(name: &OsStr) -> Option<OsString> {
    let bytes = name.as_bytes();
    let hidden = bytes.starts_with(b"LD_")
        || bytes.starts_with(b"MALLOC_")
        || bytes == b"GLIBC_TUNABLES"
        || bytes.starts_with(HIDDEN_LOADER_VARIABLE_PREFIX.as_bytes());
    hidden.then(|| {
        let mut hidden_name = OsString::from(HIDDEN_LOADER_VARIABLE_PREFIX);
        hidden_name.push(name);

        hidden_name
    })
}

/// The name of the program's variable that [`hidden_loader_variable`] hides under `hidden_name`,
/// or [`None`] when `hidden_name` isn't a name that it returns.
pub(crate) fn revealed_loader_variable(hidden_name: &OsStr) -> Option<&OsStr> {
    let name = hidden_name
        .as_bytes()
        .strip_prefix(HIDDEN_LOADER_VARIABLE_PREFIX.as_bytes())
        .map(OsStr::from_bytes)?;

    (hidden_loader_variable(name).as_deref() == Some(hidden_name)).then_some(name)
}

/// The set of the given signals. Async-signal-safe.
///
/// Built by hand, because nix's `SigSet` can't hold the real-time signals, and musl's `sigaddset`
/// refuses 34, which the wrapper forwards, see [`forwarded_signals`].
fn sigset_of(signals: impl IntoIterator<Item = libc::c_int>) -> SigSet {
    // The kernel's signal set holds the bit `signal - 1` for each signal, in `unsigned long`s.
    // Both supported architectures are little-endian, so the bit is in the byte `(signal - 1) / 8`.
    let mut bytes = [0u8; mem::size_of::<libc::sigset_t>()];
    for signal in signals {
        let bit = (signal - 1) as usize;
        if let Some(byte) = bytes.get_mut(bit / 8) {
            *byte |= 1 << (bit % 8);
        }
    }

    // SAFETY: every value of the bytes is a valid `sigset_t`, of the same size.
    let set =
        unsafe { mem::transmute::<[u8; mem::size_of::<libc::sigset_t>()], libc::sigset_t>(bytes) };
    // SAFETY: the set is initialized.
    unsafe { SigSet::from_sigset_t_unchecked(set) }
}

/// A non-blocking `signalfd` for signals that this process blocks.
struct SignalFd {
    fd: signalfd::SignalFd,
}

impl SignalFd {
    /// Blocks the given signals, and creates a `signalfd` for them.
    fn new(signals: impl IntoIterator<Item = libc::c_int>) -> io::Result<Self> {
        let set = sigset_of(signals);
        sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None)?;
        let fd =
            signalfd::SignalFd::with_flags(&set, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;

        Ok(Self { fd })
    }
}

/// A signal for the program.
#[derive(Debug, Clone, Copy)]
struct Received {
    signal: libc::c_int,

    /// The sender and the value of a signal that the sender queued with `sigqueue(3)`.
    queued: Option<sys::Queued>,
}

impl Received {
    fn new(info: &libc::signalfd_siginfo) -> Self {
        let queued = (info.ssi_code == libc::SI_QUEUE).then_some(sys::Queued {
            pid: info.ssi_pid as libc::pid_t,
            uid: info.ssi_uid,
            value: info.ssi_ptr,
        });
        Self {
            signal: info.ssi_signo as libc::c_int,
            queued,
        }
    }

    /// Sends the signal to the program, with the sender and the value of a queued signal.
    fn forward(self, pidfd: BorrowedFd<'_>) {
        let Self { signal, queued } = self;
        let result = match queued {
            Some(queued) => sys::pidfd_send_queued_signal(pidfd, signal, queued),
            None => sys::pidfd_send_signal(pidfd, signal),
        };
        match result {
            Ok(()) => tracing::debug!(signal, ?queued, "forwarded the signal"),
            // The forward fails, for example, with `ESRCH` when the program has already exited, and
            // the supervisor will report its status.
            Err(error) => tracing::warn!(signal, %error, "failed to forward the signal"),
        }
    }
}

/// Forwards signals to the program.
struct Forwarder {
    /// The pid of the supervisor, which no other process can get while the wrapper runs, because
    /// the supervisor is the wrapper's child.
    supervisor: libc::pid_t,

    program: Program,
}

/// What the [`Forwarder`] knows of the program.
enum Program {
    /// The supervisor hasn't reported the program's start yet.
    Waiting {
        /// The signals received meanwhile.
        queued: Vec<Received>,
    },

    /// The supervisor reported the program's start.
    Started {
        /// The program's pidfd, which came with [`Status::Started`].
        pidfd: OwnedFd,
    },
}

impl Forwarder {
    fn new(supervisor: libc::pid_t) -> Self {
        Self {
            supervisor,
            program: Program::Waiting { queued: Vec::new() },
        }
    }

    /// Handles a signal that the wrapper received.
    fn handle(&mut self, info: &libc::signalfd_siginfo) {
        /// The signals that a terminal can generate. With `si_code == SI_KERNEL`, they come from
        /// the terminal, which sends them to the whole foreground process group, so the wrapper
        /// doesn't forward them. The wrapper forwards the other signals that the kernel
        /// generates, like the `SIGALRM` that an inherited `ITIMER_REAL` sent before the wrapper
        /// disarmed it, see [`RealTimer`].
        const TTY_SIGNALS: &[libc::c_int] = &[
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGWINCH,
            libc::SIGHUP,
            libc::SIGCONT,
        ];

        let received = Received::new(info);
        let signal = received.signal;
        let from_terminal = info.ssi_code == libc::SI_KERNEL && TTY_SIGNALS.contains(&signal);
        // The supervisor sends the wrapper `SIGCONT` after the program has continued. Forwarding it
        // could continue the program after it has stopped again.
        let from_supervisor =
            info.ssi_code == libc::SI_USER && info.ssi_pid == self.supervisor as u32;
        // The kernel names the wrapper itself as the sender of the signals that it sends the
        // wrapper for the wrapper's own syscalls, like the `SIGPIPE` of a write to a closed
        // stdout, which the Rust runtime ignores, and which don't concern the program.
        let from_wrapper = info.ssi_code == libc::SI_USER && info.ssi_pid == std::process::id();
        tracing::debug!(
            signal,
            code = info.ssi_code,
            sender = info.ssi_pid,
            "received a signal"
        );

        match &mut self.program {
            _ if from_supervisor => {
                tracing::debug!(
                    signal,
                    "the signal is from the supervisor, not forwarding it"
                );
            }
            _ if from_wrapper => {
                tracing::debug!(signal, "the signal is for the wrapper, not forwarding it");
            }
            Program::Waiting { queued } => {
                tracing::debug!(signal, "the program hasn't started, queueing the signal");
                queued.push(received);
            }
            Program::Started { .. } if from_terminal => {
                tracing::debug!(
                    signal,
                    "the signal is from the terminal, which sent it to the program too"
                );
            }
            Program::Started { pidfd } => received.forward(pidfd.as_fd()),
        }
    }

    /// Stores the program's pidfd, and forwards the queued signals.
    fn started(&mut self, pid: libc::pid_t, pidfd: OwnedFd) {
        let queued = match &mut self.program {
            Program::Waiting { queued } => mem::take(queued),
            Program::Started { .. } => Vec::new(),
        };
        tracing::info!(pid, ?queued, "the program started");
        for received in queued {
            received.forward(pidfd.as_fd());
        }

        self.program = Program::Started { pidfd };
    }

    /// Kills the program with `SIGKILL`, once the supervisor is gone. Before [`Status::Started`],
    /// the wrapper has no pidfd of the program, and the supervisor's child exits by itself when the
    /// supervisor dies, see `supervisor::launch`.
    fn kill_program(&self) {
        let Program::Started { pidfd } = &self.program else {
            return;
        };
        match sys::pidfd_send_signal(pidfd.as_fd(), libc::SIGKILL) {
            Ok(()) => tracing::info!("killed the program, which can't run without the supervisor"),
            // `ESRCH` when the program is already reaped.
            Err(error) => tracing::debug!(%error, "failed to kill the program"),
        }
    }
}

/// Discards the pending signals of the set, which must be blocked. Async-signal-safe.
fn discard_pending(signals: &SigSet) {
    let no_wait = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    while unsafe { libc::sigtimedwait(signals.as_ref(), std::ptr::null_mut(), &no_wait) } > 0 {}
}

/// How the wrapper's [`EventLoop`] ended.
enum Outcome {
    /// The program exited.
    Exited {
        /// The program's exit code.
        code: i32,
    },

    /// The program was killed by a signal.
    Signaled {
        /// The signal that killed the program.
        signal: libc::c_int,
    },

    /// The status channel closed without the program's exit status.
    SupervisorLost,
}

/// Forwards signals, and mirrors the program's state, until the supervisor reports the program's
/// exit.
struct EventLoop<'a> {
    signals: &'a SignalFd,

    /// The wrapper's end of the status channel.
    status: &'a WrapperEnd,

    forwarder: Forwarder,

    /// The signal that stopped the program, when the wrapper must stop too.
    stop: Option<libc::c_int>,

    /// Whether the supervisor reported a message, like the error that it failed with.
    message_reported: bool,

    /// The request to print `Ready!` once the program's session has started, when `mirrord exec`
    /// asked the wrapper with [`MIRRORD_LAYER_READY`], as it asks the `LD_PRELOAD` layer.
    ///
    /// `exec` replaces itself with the wrapper, which keeps its pid, and `Ready!` then means that
    /// the layer has started, which the wrapper learns from [`Status::SessionStarted`]. The request
    /// names `exec`'s pid, so a wrapper that a process of the program runs with the inherited
    /// variable ignores it.
    ready: Option<ReadyRequest>,
}

impl EventLoop<'_> {
    fn run(&mut self) -> anyhow::Result<Outcome> {
        loop {
            let mut fds = [
                PollFd::new(self.status.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.signals.fd.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(errno) => return Err(errno).context("poll failed"),
            }
            let [status_ready, signals_ready] =
                fds.map(|fd| fd.revents().is_some_and(|revents| !revents.is_empty()));

            // The status first, so that the queued signals are forwarded right away.
            if status_ready {
                let status = self.status.recv().context("failed to receive the status")?;
                if let Some(outcome) = self.on_status(status)? {
                    return Ok(outcome);
                }
            }
            if signals_ready {
                self.drain_signals()?;
            }
            if let Some(signal) = self.stop
                && let Some(outcome) = self.stop_self(signal)?
            {
                return Ok(outcome);
            }
        }
    }

    /// Handles a status from the supervisor. Returns the outcome when the run ended.
    fn on_status(
        &mut self,
        received: Option<(Status, Option<OwnedFd>)>,
    ) -> anyhow::Result<Option<Outcome>> {
        match received {
            Some((Status::Started { pid }, pidfd)) => {
                let pidfd = pidfd.context("the supervisor didn't pass the program's pidfd")?;
                // The signals that came before the status are queued with the others, see the
                // module docs.
                self.drain_signals()?;
                self.forwarder.started(pid, pidfd);
                self.status
                    .send_answer(Answer::Forwarded)
                    .context("failed to answer the supervisor")?;
            }
            Some((Status::SessionStarted, _)) => {
                tracing::info!("the program's session started");
                if let Some(ready) = self.ready.take() {
                    let mut stdout = io::stdout().lock();
                    if let Err(error) = stdout
                        .write_all(ready.line().as_bytes())
                        .and_then(|()| stdout.flush())
                    {
                        tracing::warn!(%error, "failed to print Ready!");
                    }
                }
                sys::replace_with_null(&[libc::STDIN_FILENO, libc::STDOUT_FILENO])
                    .context("failed to replace the stdin and the stdout with /dev/null")?;
                self.status
                    .send_answer(Answer::SessionReported)
                    .context("failed to answer the supervisor")?;
            }
            Some((Status::Stopped { signal }, _)) => {
                tracing::debug!(signal, "the program stopped");
                // The supervisor stops the wrapper with `SIGSTOP` itself.
                self.stop = (signal != libc::SIGSTOP).then_some(signal);
            }
            Some((Status::Continued, _)) => {
                tracing::debug!("the program continued");
                self.stop = None;
            }
            Some((Status::Exited { code }, _)) => return Ok(Some(Outcome::Exited { code })),
            Some((Status::Signaled { signal }, _)) => {
                return Ok(Some(Outcome::Signaled { signal }));
            }
            Some((Status::Message(message), _)) => {
                tracing::warn!(message, "the supervisor reported a message");
                eprintln!("mirrord: {message}");
                self.message_reported = true;
            }
            None => return Ok(Some(Outcome::SupervisorLost)),
        }

        Ok(None)
    }

    /// Handles all pending signals.
    fn drain_signals(&mut self) -> anyhow::Result<()> {
        while let Some(info) = self
            .signals
            .fd
            .read_signal()
            .context("failed to read the signals")?
        {
            self.forwarder.handle(&info);
        }

        Ok(())
    }

    /// Stops the wrapper with the stop signal that stopped the program, until the wrapper receives
    /// `SIGCONT`. Returns the outcome when the run ended meanwhile.
    ///
    /// The wrapper raises the signal while the signal is blocked, so that it stays pending. It then
    /// handles the statuses that arrived meanwhile, and only then unblocks the signal. A `SIGCONT`
    /// generated after the raise discards the pending signal, or continues the wrapper, and the
    /// supervisor sends one after every [`Status::Continued`]. So when the program continues before
    /// the wrapper stops, the wrapper either sees the status, or doesn't stay stopped.
    ///
    /// Raising the same signal makes the shell report the same reason for the stop as for the
    /// program. The kernel discards it in an orphaned process group, as it does for the program.
    fn stop_self(&mut self, signal: libc::c_int) -> anyhow::Result<Option<Outcome>> {
        let stop_signal = sigset_of([signal]);

        // Raising a stop signal discards a pending `SIGCONT`, which may need forwarding. A
        // `SIGCONT` sent to the wrapper alone between this and the raise is lost.
        self.drain_signals()?;

        unsafe {
            // The supervisor runs already, so the wrapper's dispositions don't matter to it
            // anymore.
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        loop {
            match self.status.try_recv() {
                Ok(status) => {
                    if let Some(outcome) = self.on_status(status)? {
                        discard_pending(&stop_signal);
                        return Ok(Some(outcome));
                    }
                }
                Err(ChannelError::Socket(Errno::EAGAIN)) => break,
                Err(error) => return Err(error).context("failed to receive the status"),
            }
        }
        if self.stop.is_none() {
            tracing::debug!(signal, "the program continued meanwhile, not stopping");
            discard_pending(&stop_signal);
            return Ok(None);
        }

        tracing::debug!(signal, "stopping the wrapper");
        let _ = sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&stop_signal), None);
        let _ = sigprocmask(SigmaskHow::SIG_BLOCK, Some(&stop_signal), None);
        self.stop = None;
        tracing::debug!("the wrapper continued");

        Ok(None)
    }
}

/// Kills the wrapper with the signal, without dumping core.
///
/// The wrapper doesn't dump core, because its core is of no use, so the shell never reports
/// `(core dumped)` for it, even when the program dumped core.
///
/// Returns `128 + signal` when the wrapper survives it.
fn die_by_signal(signal: libc::c_int) -> i32 {
    let _ = setrlimit(Resource::RLIMIT_CORE, 0, 0);
    // A `core_pattern` that pipes the core to a program may ignore the limit.
    let _ = prctl::set_dumpable(false);

    unsafe { libc::signal(signal, libc::SIG_DFL) };
    let _ = sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&sigset_of([signal])), None);
    unsafe { libc::raise(signal) };

    tracing::warn!(signal, "survived the signal, exiting with 128 + signal");

    128 + signal
}
