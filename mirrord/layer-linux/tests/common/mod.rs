//! The harness that the seccomp layer's integration tests share. It runs the test programs under
//! the CLI's `mirrord layer-linux wrapper`, with a real intproxy, waits for conditions with
//! deadlines, and reads the state of processes from `/proc`.
#![allow(dead_code, reason = "each test uses a part of the harness")]

pub mod fake_intproxy;
pub mod remote_fs;
pub mod remote_net;

use std::{
    cell::OnceCell,
    ffi::OsStr,
    fmt,
    fs::{self, File},
    net::SocketAddr,
    os::unix::process::{CommandExt, ExitStatusExt},
    panic,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use mirrord_command::resolve_command;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, config::ConfigContext, util::VecOrSingle,
};
use mirrord_layer_tests::{Layer, TestIntProxy};
use nix::{
    errno::Errno,
    sys::{
        prctl::set_no_new_privs,
        signal::{Signal, kill, killpg},
    },
    unistd::Pid,
};
use procfs::process::Process;
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::oneshot};

/// How long a run may take before the test kills it.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(30);

/// The environment variable that sets the remote timeout: how long, in milliseconds, the supervisor
/// waits for the answer to a remote request that it makes for the program. When the timeout
/// passes, the syscall that waits for the request fails.
pub const REMOTE_TIMEOUT_ENV: &str = "MIRRORD_LAYER_LINUX_REMOTE_TIMEOUT_MS";

pub use mirrord_layer_tests::{Flavor, program};

/// The path of the CLI in the test's runfiles.
pub fn cli() -> PathBuf {
    mirrord_runfiles::runfile_program("cli/mirrord")
}

/// The path of the given build of the test program `name` of the package `apps/<package>` in the
/// test's runfiles.
pub fn app(package: &str, name: &str, flavor: Flavor) -> PathBuf {
    program(&format!("layer-linux/apps/{package}"), name, flavor)
}

/// The configuration of the runs, resolved the way the CLI resolves it.
///
/// The run is targetless, so the supervisor keeps the files local (`localwithoverrides`), except
/// for the files under `/remote`, which `feature.fs.read_write` sends to the remote. The outgoing
/// traffic goes to the remote, except for the traffic to loopback (`ignore_localhost`), because
/// the tests' programs run their own servers there.
pub fn config() -> LayerConfig {
    let mut config = LayerConfig::resolve(&mut ConfigContext::default().strict_env(true))
        .expect("resolve the default configuration");
    config.feature.fs.read_write = Some(VecOrSingle::Single("^/remote(/|$)".to_owned()));
    config.feature.network.outgoing.ignore_localhost = true;

    config
}

/// Passes `config` to the supervisor in the wrapper's environment, as the CLI does.
pub fn set_config(command: &mut Command, config: &LayerConfig) {
    command.env(
        LayerConfig::RESOLVED_CONFIG_ENV,
        config.encode().expect("encode the configuration"),
    );
}

/// `mirrord layer-linux wrapper -- <command>`, with the [default configuration](config).
///
/// The caller should set the address of its intproxy in [`MIRRORD_LAYER_INTPROXY_ADDR`], unless it
/// starts the command with [`RunDir::start`], which sets the address of a [`SessionIntproxy`] when
/// the command has none.
pub fn wrapper<I, S>(command: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    wrapper_with(&config(), command)
}

/// `mirrord layer-linux wrapper -- <command>`, which connects to the intproxy at `intproxy`, with
/// `config`.
pub fn wrapper_for<I, S>(intproxy: SocketAddr, config: &LayerConfig, command: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut wrapper = wrapper_with(config, command);
    wrapper.env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.to_string());
    wrapper
}

/// `mirrord layer-linux wrapper -- <command>`, with `config` and without an intproxy address.
fn wrapper_with<I, S>(config: &LayerConfig, command: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut wrapper = resolve_command(cli());
    wrapper.args(["layer-linux", "wrapper", "--"]).args(command);
    set_config(&mut wrapper, config);
    wrapper
}

/// A real intproxy, for the runs whose programs need nothing from the remote but their sessions.
///
/// Its agent is a [`TestIntProxy`] under the seccomp layer, which answers the reads of the remote
/// `/etc/hostname` itself (see [`TestIntProxy::try_recv`]), because the supervisor reads the file
/// at the program's first `uname`. Any other request to the agent fails the test, when the value
/// is dropped.
///
/// The intproxy runs on a thread of its own until the value is dropped. Dropping the value closes
/// the connections of the layers right away, as when the intproxy's process dies.
pub struct SessionIntproxy {
    address: SocketAddr,

    /// The sender whose drop ends the thread.
    stop_tx: Option<oneshot::Sender<()>>,

    /// The thread that runs the intproxy and its agent.
    thread: Option<JoinHandle<()>>,
}

impl SessionIntproxy {
    pub fn start() -> Self {
        let (address_tx, address_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build the intproxy's runtime");
            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind the intproxy's listener");
                address_tx
                    .send(listener.local_addr().expect("the listener has an address"))
                    .expect("the test waits for the address");
                let mut agent = TestIntProxy::for_layer(listener, None, Layer::Seccomp).await;
                tokio::select! {
                    message = agent.try_recv() => if let Some(message) = message {
                        panic!("the agent got an unexpected message: {message:?}");
                    },
                    // The runtime drops the intproxy once `block_on` returns.
                    _ = stop_rx => {}
                }
            });
        });

        Self {
            address: address_rx
                .recv()
                .expect("the intproxy's thread sends its address"),
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        }
    }

    /// The address that the wrapper connects to, in [`MIRRORD_LAYER_INTPROXY_ADDR`].
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Stops the intproxy as if its process died, which is what dropping the value does.
    pub fn kill(self) {}
}

impl Drop for SessionIntproxy {
    fn drop(&mut self) {
        // Closing the channel ends the thread.
        self.stop_tx.take();
        let Some(thread) = self.thread.take() else {
            return;
        };
        // The thread fails when the agent gets an unexpected message.
        if let Err(failure) = thread.join()
            && !thread::panicking()
        {
            panic::resume_unwind(failure);
        }
    }
}

/// Calls `check` every 10 ms until it returns [`Some`], for at most `timeout`. The last call comes
/// after the deadline, so a zero `timeout` checks once.
pub fn wait_until<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        let last = Instant::now() >= deadline;
        if let Some(value) = check() {
            return Some(value);
        }
        if last {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A temporary directory for one run of the wrapper, which holds the run's stdout and stderr.
pub struct RunDir {
    /// The intproxy of the runs whose commands have no intproxy address, which [`Self::start`]
    /// starts. It's dropped before the directory, so that the supervisor ends what still runs,
    /// like a daemon, before the directory's files are removed.
    intproxy: OnceCell<SessionIntproxy>,

    dir: TempDir,
}

impl RunDir {
    pub fn new() -> Self {
        Self {
            intproxy: OnceCell::new(),
            dir: tempfile::tempdir().expect("create the run directory"),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The command that runs the wrapper with `command` in this directory, to pass to
    /// [`Self::start`] or [`Self::run`].
    ///
    /// Its stdin is `/dev/null`. Its stdout and stderr are files in the directory rather than
    /// pipes, because a daemon that the program starts could keep a pipe open. It runs in its own
    /// process group, so that the test can signal the whole job and kill the whole job at the
    /// timeout.
    pub fn command<I, S>(&self, command: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.in_dir(wrapper(command))
    }

    /// Like [`Self::command`], but against the intproxy at `intproxy`, with `config`.
    pub fn command_for<I, S>(
        &self,
        intproxy: SocketAddr,
        config: &LayerConfig,
        command: I,
    ) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.in_dir(wrapper_for(intproxy, config, command))
    }

    /// Sets up `wrapper` to run in this directory, as [`Self::command`] describes.
    fn in_dir(&self, mut wrapper: Command) -> Command {
        wrapper
            .current_dir(self.path())
            .stdin(Stdio::null())
            .stdout(File::create(self.path().join("stdout")).expect("create the stdout file"))
            .stderr(File::create(self.path().join("stderr")).expect("create the stderr file"))
            .process_group(0);

        wrapper
    }

    /// Starts a command from [`Self::command`].
    ///
    /// A command without [`MIRRORD_LAYER_INTPROXY_ADDR`] connects to a [`SessionIntproxy`], which
    /// the directory keeps for all its runs, and which lives as long as the directory, so that it
    /// also serves the daemons that the program leaves behind.
    pub fn start(&self, mut command: Command) -> Running {
        if command
            .get_envs()
            .all(|(name, _)| name != MIRRORD_LAYER_INTPROXY_ADDR)
        {
            let intproxy = self.intproxy.get_or_init(SessionIntproxy::start);
            command.env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string());
        }

        let command_line = format!("{command:?}");
        let child = command.spawn().expect("start the wrapper");

        Running {
            pid: Pid::from_raw(child.id() as libc::pid_t),
            child,
            start: Instant::now(),
            timeout: RUN_TIMEOUT,
            command_line,
            dir: self.path().to_owned(),
        }
    }

    /// Runs a command from [`Self::command`] to its end.
    pub fn run(&self, command: Command) -> Outcome {
        self.start(command).wait()
    }
}

/// A run of the wrapper that [`RunDir::start`] started, and that may still be running.
pub struct Running {
    child: Child,

    /// The wrapper's pid, which is also the pid of its process group.
    pub pid: Pid,

    start: Instant,
    timeout: Duration,
    command_line: String,
    dir: PathBuf,
}

impl Running {
    /// Changes how long the run may take, from its start, before [`Self::wait`] kills it.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The stdout so far.
    pub fn stdout(&self) -> String {
        fs::read_to_string(self.dir.join("stdout")).unwrap_or_default()
    }

    /// Whether the wrapper still runs.
    pub fn is_running(&mut self) -> bool {
        self.child
            .try_wait()
            .expect("wait for the wrapper")
            .is_none()
    }

    /// Waits until a line of the stdout starts with `prefix`, and returns the line. Returns
    /// [`None`] when the wrapper exits first, or after `timeout`.
    pub fn wait_for_line(&mut self, prefix: &str, timeout: Duration) -> Option<String> {
        wait_until(timeout, || {
            let exited = !self.is_running();
            // The stdout is read after the check, because the program may have written the line
            // right before it exited.
            match self.stdout().lines().find(|line| line.starts_with(prefix)) {
                Some(line) => Some(Some(line.to_owned())),
                None => exited.then_some(None),
            }
        })
        .flatten()
    }

    /// The pid of the supervisor, which is the wrapper's child, or [`None`] while the wrapper
    /// hasn't started it.
    pub fn supervisor(&self) -> Option<Pid> {
        children(self.pid).next()
    }

    /// Waits for the wrapper to exit. At the run's timeout, kills the wrapper, its descendants and
    /// its process group.
    pub fn wait(mut self) -> Outcome {
        let remaining = self.timeout.saturating_sub(self.start.elapsed());
        let mut timed_out = false;
        let status = wait_until(remaining, || {
            self.child.try_wait().expect("wait for the wrapper")
        })
        .unwrap_or_else(|| {
            timed_out = true;
            kill_tree(self.pid);
            self.child.wait().expect("wait for the wrapper")
        });

        Outcome {
            command_line: self.command_line,
            status,
            timed_out,
            elapsed: self.start.elapsed(),
            stdout: fs::read_to_string(self.dir.join("stdout")).unwrap_or_default(),
            dir: self.dir,
        }
    }

    /// Kills the run now, and returns its outcome, which counts as timed out.
    pub fn kill(mut self) -> Outcome {
        self.timeout = Duration::ZERO;
        self.wait()
    }
}

/// The result of one run. Its `Display` shows everything about the run, for the messages of the
/// checks that fail.
pub struct Outcome {
    pub command_line: String,
    pub status: ExitStatus,
    pub timed_out: bool,
    pub elapsed: Duration,

    /// The stdout when the wrapper exited.
    pub stdout: String,

    dir: PathBuf,
}

impl Outcome {
    /// The rest of each line of the stdout that starts with `prefix`.
    pub fn lines_after<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> {
        self.stdout
            .lines()
            .filter_map(move |line| line.strip_prefix(prefix))
    }

    /// The stderr of the run, as it is now.
    pub fn stderr(&self) -> String {
        fs::read_to_string(self.dir.join("stderr")).unwrap_or_default()
    }

    pub fn not_timed_out(&self) -> &Self {
        assert!(!self.timed_out, "the run timed out\n{self}");
        self
    }

    pub fn expect_code(&self, code: i32) -> &Self {
        self.not_timed_out();
        assert_eq!(
            self.status.code(),
            Some(code),
            "the wrapper should exit with the code {code}\n{self}"
        );

        self
    }

    pub fn expect_signal(&self, signal: Signal) -> &Self {
        self.not_timed_out();
        assert_eq!(
            self.status.signal(),
            Some(signal as libc::c_int),
            "the signal {signal} should kill the wrapper\n{self}"
        );

        self
    }

    pub fn expect_stdout(&self, expected: &str) -> &Self {
        assert_eq!(self.stdout, expected, "the wrapper's stdout\n{self}");
        self
    }

    pub fn expect_stdout_contains(&self, expected: &str) -> &Self {
        assert!(
            self.stdout.contains(expected),
            "the stdout should contain {expected:?}\n{self}"
        );

        self
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "=== command: {}", self.command_line)?;
        if self.timed_out {
            writeln!(f, "=== status: timed out after {:?}, killed", self.elapsed)?;
        } else {
            writeln!(f, "=== status: {} after {:?}", self.status, self.elapsed)?;
        }
        writeln!(f, "=== stdout:\n{}", self.stdout)?;
        writeln!(f, "=== stderr:\n{}", self.stderr())
    }
}

/// The state of the process `pid` in `/proc/<pid>/stat`, for example `R`, `S`, `T` (stopped) or
/// `Z` (zombie), or [`None`] when the process is gone.
pub fn state(pid: Pid) -> Option<char> {
    Process::new(pid.as_raw())
        .and_then(|process| process.stat())
        .ok()
        .map(|stat| stat.state)
}

/// Waits up to 10 seconds until the process is gone or a zombie. Returns whether it is.
pub fn wait_dead(pid: Pid) -> bool {
    wait_until(Duration::from_secs(10), || {
        let alive = Process::new(pid.as_raw()).is_ok_and(|process| process.is_alive());
        (!alive).then_some(())
    })
    .is_some()
}

/// All the descendants of the process, from `/proc/<pid>/task/*/children`.
pub fn descendants(pid: Pid) -> Vec<Pid> {
    let mut descendants = Vec::new();
    let mut queue = vec![pid];
    while let Some(pid) = queue.pop() {
        for child in children(pid) {
            if !descendants.contains(&child) {
                descendants.push(child);
                queue.push(child);
            }
        }
    }

    descendants
}

/// Kills the process, its process group and all its descendants. The descendants are killed one by
/// one, because the supervisor runs in a session of its own and so isn't in the process group.
pub fn kill_tree(pid: Pid) {
    let descendants = descendants(pid);
    // Any of them may be gone already.
    let _ = killpg(pid, Signal::SIGKILL);
    let _ = kill(pid, Signal::SIGKILL);
    for descendant in descendants {
        let _ = kill(descendant, Signal::SIGKILL);
    }
}

/// The children of the process, from `/proc/<pid>/task/*/children`.
pub fn children(pid: Pid) -> impl Iterator<Item = Pid> {
    Process::new(pid.as_raw())
        .and_then(|process| process.tasks())
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|task| task.children().unwrap_or_default())
        .map(|child| Pid::from_raw(child as libc::pid_t))
}

/// The action of a seccomp filter that makes a syscall fail with `EPERM`, like the seccomp profile
/// of a container does with the syscalls that it denies.
pub const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;

/// Installs a seccomp filter that makes the process that `command` starts, and its children, take
/// `action`, a `SECCOMP_RET_*` value like [`DENY`], when they make `syscall`.
pub fn filter_syscall(command: &mut Command, syscall: libc::c_long, action: u32) {
    let stmt = |code: u32, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    // The filter loads the syscall's number, and returns `action` for `syscall`, and
    // `SECCOMP_RET_ALLOW` for the other syscalls.
    let program = [
        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: syscall as u32,
        },
        stmt(libc::BPF_RET | libc::BPF_K, action),
        stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW),
    ];

    // SAFETY: the closure only makes syscalls, which are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            let fprog = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr().cast_mut(),
            };
            set_no_new_privs()?;
            Errno::result(libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &raw const fprog,
            ))?;
            Ok(())
        })
    };
}

/// Installs a seccomp filter in the processes that `command` starts, which makes the creation of
/// `sock_diag` sockets fail with `EACCES`, like an environment that restricts netlink does.
pub fn deny_sock_diag(command: &mut Command) {
    // `AUDIT_ARCH_*` from `linux/audit.h`: the ELF machine, 64-bit, little-endian.
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xc000_00b7;

    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    // The jump continues with the next instruction when the loaded value is `k`, and skips `jf`
    // instructions otherwise.
    const JUMP_UNLESS_EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
    let instruction = |code: u32, jf: u8, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };

    // The loads read `struct seccomp_data` at the offsets of its fields: 4 for the architecture, 0
    // for the syscall number, and 16 and 32 for the first and the third argument. On a
    // little-endian machine, these offsets point at the low halves of the arguments.
    let filter = [
        instruction(LOAD, 0, 4),
        instruction(JUMP_UNLESS_EQUAL, 7, AUDIT_ARCH),
        instruction(LOAD, 0, 0),
        instruction(JUMP_UNLESS_EQUAL, 5, libc::SYS_socket as u32),
        instruction(LOAD, 0, 16),
        instruction(JUMP_UNLESS_EQUAL, 3, libc::AF_NETLINK as u32),
        instruction(LOAD, 0, 32),
        instruction(JUMP_UNLESS_EQUAL, 1, libc::NETLINK_SOCK_DIAG as u32),
        instruction(RETURN, 0, libc::SECCOMP_RET_ERRNO | libc::EACCES as u32),
        instruction(RETURN, 0, libc::SECCOMP_RET_ALLOW),
    ];

    // SAFETY: the closure only makes syscalls, which is safe between `fork` and `exec`.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_ptr().cast_mut(),
            };
            set_no_new_privs()?;
            Errno::result(libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ))?;
            Ok(())
        });
    }
}
