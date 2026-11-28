//! Spawning the program with the seccomp filter installed (see [`filter`]).
//!
//! The child installs the filter, and must then hand its listener over to the supervisor. It sends
//! the descriptor's number over a socket, and the supervisor takes the descriptor with
//! `pidfd_getfd(2)`. The child then waits until the supervisor serves the notifications, closes its
//! copy of the listener, and executes the program.
//!
//! The supervisor moves the child into the wrapper's process group, the job, once it has taken the
//! listener, see [`Launched::join_job`]. Before that, a `^Z` from the terminal would stop the
//! child while the supervisor waits for it, and nobody would report the stop to the wrapper.
//!
//! Until it closes its copy of the listener, the child must not make a trapped syscall, because
//! nobody answers its notification before the supervisor serves the notifications. If the
//! supervisor had died, the child would wait for the reply on its own listener forever. So the
//! child uses sockets for both steps, with `send` and `recv`, which the filter never traps, rather
//! than `sendmsg(SCM_RIGHTS)` or `read` and `write`.
//!
//! Right after the fork, the child closes its copies of the supervisor's ends of the sockets, so
//! that it never waits for itself: when the supervisor dies or gives up before
//! [`Starter::start`], the child reads EOF and exits. Dropping a [`Starter`] before
//! [`Starter::start`] also kills the child.
//!
//! The program runs with a pid of its own, while the process that started the wrapper knows only
//! the wrapper's pid. A service manager's socket activation (`sd_listen_fds(3)`) names the
//! process that gets the sockets in `LISTEN_PID`, so when that's the wrapper, the child names
//! itself there instead, see [`Exec::new`]. A service manager that takes the notifications of
//! `sd_notify(3)` only from the process that it started, like systemd with `NotifyAccess=main`,
//! ignores the program's notifications, and needs `NotifyAccess=all`.

use std::{
    ffi::{CString, OsString},
    io::{self, Read, Write},
    mem::{self, DropGuard},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd, RawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            net::UnixStream,
        },
    },
    path::Path,
    time::Duration,
};

use anyhow::{Context, bail};
use itertools::Itertools;
use nix::{
    errno::Errno,
    sys::{
        prctl,
        resource::{Resource, getrlimit, setrlimit},
        signal::{SigSet, SigmaskHow, Signal, kill, sigprocmask},
        socket::{MsgFlags, recv, send},
        stat::{Mode, umask},
    },
    time::{ClockId, clock_gettime},
    unistd::{ForkResult, Pid, fork, getpid, getppid, setpgid, setsid, write},
};
use rustix::process::{
    PidfdFlags, PidfdGetfdFlags, WaitId, WaitIdOptions, WaitIdStatus, WaitOptions, pidfd_getfd,
    pidfd_open, waitid, waitpid,
};

use serde::{Deserialize, Serialize};

use super::filter;
use crate::sys;

#[cfg(test)]
pub(super) mod tests;

/// The variable in which a service manager's socket activation names the process that gets the
/// sockets, see `sd_listen_fds(3)`.
const LISTEN_PID: &str = "LISTEN_PID";

/// The variable that identifies the pidfd of the process of [`LISTEN_PID`].
const LISTEN_PIDFDID: &str = "LISTEN_PIDFDID";

/// The process attributes that the supervisor changes for itself, which the program gets back
/// before it's executed.
pub struct Restore {
    /// The signal dispositions. The Rust runtime ignores `SIGPIPE`, the supervisor ignores
    /// `SIGTTIN` and `SIGTTOU`, and the supervisor sets `SIGCHLD` to its default action.
    signals: Vec<(libc::c_int, libc::sigaction)>,

    /// The umask. The supervisor runs with umask 0, because it creates files for the program with
    /// the program's umask, see [`super::files`].
    umask: Mode,

    /// `RLIMIT_NOFILE`, whose soft limit the supervisor raises, see [`Self::raise_nofile`].
    nofile: libc::rlimit,

    /// The signal mask that the wrapper was executed with, which the wrapper passes on to the
    /// supervisor. The supervisor unblocks every signal for itself, see [`Self::record`].
    mask: SigSet,
}

/// An `ITIMER_REAL` that the wrapper was executed with, which it hands over to the program.
///
/// Timers survive `execve` but not `fork`, so the wrapper has the timer, and the program, which
/// the supervisor forks, doesn't. If the wrapper kept the timer and forwarded its `SIGALRM`, the
/// program couldn't cancel or read the timer. So the wrapper disarms its timer ([`Self::take`]),
/// hands it over to the supervisor (see [`super::Handover`]), and the program arms it again with
/// the same deadline right before it's executed ([`Self::arm`]). A
/// `SIGALRM` that the timer sent before the wrapper disarmed it reaches the program like the other
/// signals that the wrapper receives during the startup.
///
/// The wrapper hands over only `ITIMER_REAL`. `ITIMER_VIRTUAL` and `ITIMER_PROF`, which count the
/// CPU time of their process, stay in the wrapper, which uses almost no CPU, so the program runs
/// without them, while it would keep them without the seccomp layer. Programs rarely inherit them
/// on purpose: an inherited `ITIMER_PROF` kills a program that doesn't handle `SIGPROF`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct RealTimer {
    /// The time of the timer's next expiration, since the start of `CLOCK_MONOTONIC`.
    deadline: Duration,

    /// The timer's interval, or zero when it expires once.
    interval: Duration,
}

impl RealTimer {
    /// Disarms the process's `ITIMER_REAL`, and returns it, if it was armed.
    pub(crate) fn take() -> io::Result<Option<Self>> {
        let duration = |time: libc::timeval| {
            Duration::from_secs(time.tv_sec as u64) + Duration::from_micros(time.tv_usec as u64)
        };

        // SAFETY: zeroed `itimerval`s are valid values, and the zeroed one disarms the timer.
        let disarmed: libc::itimerval = unsafe { mem::zeroed() };
        let mut timer: libc::itimerval = unsafe { mem::zeroed() };
        Errno::result(unsafe { libc::setitimer(libc::ITIMER_REAL, &disarmed, &mut timer) })?;
        let remaining = duration(timer.it_value);
        if remaining.is_zero() {
            return Ok(None);
        }

        let now = Duration::from(clock_gettime(ClockId::CLOCK_MONOTONIC)?);

        Ok(Some(Self {
            deadline: now + remaining,
            interval: duration(timer.it_interval),
        }))
    }

    /// Arms the process's `ITIMER_REAL` with the timer, so that it expires at the wrapper's
    /// deadline. A deadline that has passed expires right away, because the timer would have
    /// expired in the wrapper by now. Async-signal-safe, like [`Restore::apply`].
    ///
    /// The child calls this right before it executes the program, which keeps the timer.
    ///
    /// # Safety
    ///
    /// Only the child of [`Launch::fork`] may call this, because it arms the process's timer.
    unsafe fn arm(&self) {
        // `clock_gettime` can't fail for `CLOCK_MONOTONIC`.
        let now = clock_gettime(ClockId::CLOCK_MONOTONIC).map_or(Duration::ZERO, Duration::from);

        let timeval = |duration: Duration| libc::timeval {
            tv_sec: duration.as_secs() as _,
            tv_usec: duration.subsec_micros() as _,
        };
        // An `it_value` of 0 would disarm the timer.
        let timer = libc::itimerval {
            it_interval: timeval(self.interval),
            it_value: timeval(
                self.deadline
                    .saturating_sub(now)
                    .max(Duration::from_micros(1)),
            ),
        };
        unsafe { libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut()) };
    }
}

impl Restore {
    /// Records the current attributes, and then unblocks every signal, because a blocked
    /// `SIGCHLD` would keep the supervisor from learning about the program's state.
    ///
    /// Must be called before the supervisor changes any of the attributes.
    ///
    /// `SIGPIPE` and the signal mask are recorded as they were before the Rust runtime changed them,
    /// see [`sys::original_sigpipe`] and [`sys::original_sigmask`].
    ///
    /// # Safety
    ///
    /// The process must have a single thread, because this changes the umask for a moment to read
    /// it.
    pub unsafe fn record() -> anyhow::Result<Self> {
        /// The signals whose dispositions the child restores.
        const SIGNALS: [libc::c_int; 4] =
            [libc::SIGPIPE, libc::SIGTTIN, libc::SIGTTOU, libc::SIGCHLD];

        let mut signals = Vec::with_capacity(SIGNALS.len());
        for signal in SIGNALS {
            // SAFETY: a zeroed `sigaction` is a valid value, which `sigaction` overwrites.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            Errno::result(unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) })
                .with_context(|| format!("failed to read the disposition of signal {signal}"))?;
            if signal == libc::SIGPIPE {
                action.sa_sigaction = sys::original_sigpipe();
            }
            signals.push((signal, action));
        }

        let current_umask = umask(Mode::empty());
        umask(current_umask);

        let (rlim_cur, rlim_max) =
            getrlimit(Resource::RLIMIT_NOFILE).context("failed to read RLIMIT_NOFILE")?;
        let nofile = libc::rlimit { rlim_cur, rlim_max };

        sigprocmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None)
            .context("failed to unblock the signals")?;

        Ok(Self {
            signals,
            umask: current_umask,
            nofile,
            mask: sys::original_sigmask(),
        })
    }

    /// Raises the supervisor's soft `RLIMIT_NOFILE` to the hard limit, because it holds
    /// descriptors for the program, such as the dummies of remote files until the program has
    /// received them, and copies of the program's sockets while it works on them.
    pub fn raise_nofile(&self) {
        let hard = self.nofile.rlim_max;
        if let Err(error) = setrlimit(Resource::RLIMIT_NOFILE, hard, hard) {
            tracing::warn!(%error, "failed to raise RLIMIT_NOFILE");
        }
    }

    /// Restores the attributes. Async-signal-safe, because each call makes only its syscall.
    ///
    /// # Safety
    ///
    /// Only the child of [`Launch::fork`] may call this, because it changes the state of the whole
    /// process.
    unsafe fn apply(&self) {
        for (signal, action) in &self.signals {
            unsafe { libc::sigaction(*signal, action, std::ptr::null_mut()) };
        }
        umask(self.umask);
        let _ = setrlimit(
            Resource::RLIMIT_NOFILE,
            self.nofile.rlim_cur,
            self.nofile.rlim_max,
        );
        let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&self.mask), None);
    }
}

/// The result of [`Launch::fork`].
pub enum Launch {
    /// The child installed the filter, and waits for [`Starter::start`].
    Ready {
        launched: Launched,

        starter: Starter,

        /// The filter's listener, which the supervisor took from the child.
        listener: OwnedFd,
    },

    /// The child died before it handed over the listener, for example because a signal killed it.
    /// The supervisor has reaped it.
    Died {
        /// The child's status from `waitpid(2)`.
        wstatus: libc::c_int,
    },
}

impl Launch {
    /// Forks the child that executes the program, and waits until the child has installed the
    /// filter.
    ///
    /// * `command` - the program's arguments, starting with the program's `argv[0]`.
    /// * `executable` - the path that the child executes, or [`None`] to look `command[0]` up in
    ///   `PATH`.
    /// * `restore` - the attributes that the child restores before it executes the program.
    /// * `real_timer` - the wrapper's `ITIMER_REAL`, which the child arms before it executes the
    ///   program, if the wrapper's timer was armed.
    /// * `traps` - which syscalls the filter traps, see [`filter`].
    /// * `exec_errno` - the write end of a pipe to which the child writes a byte right before
    ///   `execve`, and the errno of a failed `execve` after it, see the wrapper's
    ///   `--exec-errno-fd` in [`crate::Role`]. It must have `FD_CLOEXEC`, so that the program's
    ///   `execve` closes it.
    ///
    /// # Safety
    ///
    /// The process must have a single thread, because the child makes a few calls before `execve`
    /// that aren't async-signal-safe, like taking a lock that another thread could have held
    /// during the fork, see [`Exec::run`].
    pub unsafe fn fork(
        command: &[OsString],
        executable: Option<&Path>,
        restore: &Restore,
        real_timer: Option<RealTimer>,
        traps: filter::Traps,
        exec_errno: Option<OwnedFd>,
    ) -> anyhow::Result<Self> {
        let exec = Exec::new(command, executable, restore, real_timer, traps, exec_errno)?;

        // The supervisor's copies of the child's ends close at the end of the block, so that it
        // reads EOF when the child dies.
        let (pid, handover_rx, go_tx) = {
            let (handover_rx, handover_tx) =
                UnixStream::pair().context("failed to create the handover socket")?;
            let (go_rx, go_tx) = UnixStream::pair().context("failed to create the go socket")?;

            // SAFETY: the caller guarantees that the process has a single thread.
            let child = match unsafe { fork() }.context("failed to fork the program")? {
                ForkResult::Parent { child } => child,
                ForkResult::Child => {
                    // With these open, the child would never read EOF from a dead supervisor.
                    let _ = nix::unistd::close(handover_rx);
                    let _ = nix::unistd::close(go_tx);

                    // SAFETY: this is the child of a process with a single thread.
                    unsafe { exec.run(&handover_tx, &go_rx) }
                }
            };
            (child.as_raw(), handover_rx, go_tx)
        };

        let pidfd = rustix::process::Pid::from_raw(pid)
            .ok_or(rustix::io::Errno::SRCH)
            .and_then(|pid| pidfd_open(pid, PidfdFlags::empty()));
        let pidfd = match pidfd {
            Ok(pidfd) => pidfd,
            Err(error) => {
                kill_and_reap(pid).context("failed to reap the program")?;
                return Err(error).context("failed to open a pidfd of the program");
            }
        };
        let launched = Launched { pid, pidfd };
        let starter = Starter::new(pid, go_tx.into());

        // Dropping `starter` kills the child when this fails.
        match launched
            .receive_listener(&handover_rx)
            .context("failed to take the filter's listener from the program")?
        {
            Some(listener) => Ok(Self::Ready {
                launched,
                starter,
                listener,
            }),
            None => {
                let wstatus = starter.kill().context("failed to reap the program")?;
                tracing::info!(
                    pid,
                    wstatus,
                    "the program died before it handed over the filter's listener"
                );
                Ok(Self::Died { wstatus })
            }
        }
    }
}

/// The child that executes the program once [`Starter::start`] tells it to, see [`Launch::fork`].
pub struct Launched {
    /// The child's pid, which the program keeps.
    pub pid: libc::pid_t,

    /// A pidfd of the child, which stays the program's after the exec.
    pub pidfd: OwnedFd,
}

impl Launched {
    /// Receives the filter's listener from the child: its number over `handover`, and then the
    /// descriptor with `pidfd_getfd`. Returns [`None`] when the child died before it handed the
    /// listener over.
    fn receive_listener(&self, mut handover: &UnixStream) -> io::Result<Option<OwnedFd>> {
        let mut raw = [0u8; 4];
        // Only the child had the other end, so it's dead, or about to die after a short write.
        if handover.read_exact(&mut raw).is_err() {
            return Ok(None);
        }

        match pidfd_getfd(
            self.pidfd.as_fd(),
            RawFd::from_ne_bytes(raw),
            PidfdGetfdFlags::empty(),
        ) {
            Ok(listener) => Ok(Some(listener)),
            // The child died after the handover.
            Err(rustix::io::Errno::SRCH) => Ok(None),
            Err(errno) => Err(errno.into()),
        }
    }

    /// Moves the child into the job, the process group `pgid`, and the supervisor into a session of
    /// its own, see [`super::jobs`]. When it fails, the caller drops the [`Starter`], which kills
    /// the child.
    ///
    /// `setsid` fails in the leader of a process group, which the supervisor is, so the supervisor
    /// first moves into a group that the child leads for a moment. The child must join the job
    /// before the supervisor leaves the session, because `setpgid` only moves a process into a
    /// group of the caller's session.
    pub fn join_job(&self, pgid: libc::pid_t) -> Result<(), Errno> {
        let child = Pid::from_raw(self.pid);
        setpgid(child, child)?;
        setpgid(Pid::from_raw(0), child)?;
        setpgid(child, Pid::from_raw(pgid))?;
        setsid()?;

        Ok(())
    }

    /// `waitid(P_PIDFD, pidfd, options | WNOHANG)`: the next state change of the child, if it has
    /// one.
    ///
    /// Fails when `waitid` fails, rather than reporting no state change, because the supervisor
    /// would then wait for a `SIGCHLD` that may never come, for example after the program's exit,
    /// in a container whose seccomp profile denies `waitid`.
    pub fn next_state_change(
        &self,
        options: WaitIdOptions,
    ) -> anyhow::Result<Option<WaitIdStatus>> {
        // A wait with `WNOHANG` never sleeps, so a signal can't interrupt it.
        match waitid(
            WaitId::PidFd(self.pidfd.as_fd()),
            options | WaitIdOptions::NOHANG,
        ) {
            Ok(status) => Ok(status),
            // The program is a zombie after its exit, because the supervisor never reaps it, and the
            // kernel fails a wait on a zombie that doesn't ask for exits.
            Err(rustix::io::Errno::CHILD) if !options.contains(WaitIdOptions::EXITED) => Ok(None),
            Err(errno) => Err(io::Error::from(errno)).context("failed to wait for the program"),
        }
    }
}

/// Tells the child of [`Launch::fork`] to start the program, once, see [`Self::start`].
///
/// Dropping it before [`Self::start`] kills and reaps the child, so that the program never runs,
/// and the child leaves no zombie behind.
pub struct Starter {
    /// The child's pid, in a guard that kills and reaps the child when it's dropped. The guard
    /// comes before [`Self::go`], so that the child is killed while it still waits to start.
    unstarted: DropGuard<libc::pid_t, fn(libc::pid_t)>,

    /// The supervisor's end of the socket that tells the child to start the program.
    go: OwnedFd,
}

impl Starter {
    fn new(pid: libc::pid_t, go: OwnedFd) -> Self {
        let kill: fn(libc::pid_t) = |pid| {
            tracing::warn!(pid, "killing the program that was never started");
            if let Err(error) = kill_and_reap(pid) {
                tracing::warn!(pid, %error, "failed to kill the program");
            }
        };

        Self {
            unstarted: DropGuard::new(pid, kill),
            go,
        }
    }

    /// Kills the child, which was never started, reaps it, and returns its `wstatus`.
    fn kill(self) -> io::Result<libc::c_int> {
        let wstatus = kill_and_reap(*self.unstarted)?;
        DropGuard::dismiss(self.unstarted);

        Ok(wstatus)
    }

    /// Tells the child to start the program. Must be called once the supervisor serves the
    /// notifications.
    ///
    /// When the child is already dead, for example because a signal killed it, this succeeds,
    /// and the caller reaps the child as usual and reports its real exit status.
    pub fn start(self) -> Result<(), Errno> {
        let pid = DropGuard::dismiss(self.unstarted);

        match send(self.go.as_raw_fd(), &[1], MsgFlags::MSG_NOSIGNAL) {
            Ok(_) => Ok(()),
            // Only the child has the other end.
            Err(Errno::EPIPE | Errno::ECONNRESET) => {
                tracing::info!(pid, "the program died before it was executed");
                Ok(())
            }
            Err(errno) => Err(errno),
        }
    }
}

/// Kills the child `pid` with `SIGKILL`, waits for it to exit, and returns its `wstatus`.
///
/// The child must not be reaped yet, so that its pid can't belong to another process. When the
/// kill fails, this returns before the wait, which might never end.
fn kill_and_reap(pid: libc::pid_t) -> io::Result<libc::c_int> {
    kill(Pid::from_raw(pid), Signal::SIGKILL)?;

    let pid = rustix::process::Pid::from_raw(pid).ok_or(Errno::ESRCH)?;
    loop {
        match waitpid(Some(pid), WaitOptions::empty()) {
            Ok(Some((_, status))) => return Ok(status.as_raw()),
            Ok(None) | Err(rustix::io::Errno::INTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// What the child executes, with everything else that it needs, which is prepared before the fork
/// so that the child doesn't allocate, see [`Launch::fork`].
struct Exec<'a> {
    /// The path of the program's executable, or the name that the child looks up in `PATH`.
    program: CString,

    /// Whether the child looks `program` up in `PATH`, like a shell does with a name without a
    /// `/`.
    search_path: bool,

    /// The program's arguments, which [`Self::argv`] points into.
    _args: Vec<CString>,

    /// The array of the arguments that `execve` and `execvpe` take, which ends with a null
    /// pointer.
    argv: Vec<*const libc::c_char>,

    /// The program's environment, `NAME=value` for each variable, which [`Self::envp`] points
    /// into.
    _env: Vec<CString>,

    /// The array of the environment that `execve` and `execvpe` take, which ends with a null
    /// pointer.
    envp: Vec<*const libc::c_char>,

    /// The index in [`Self::envp`] of `LISTEN_PID`, when it names the wrapper, see [`Self::new`].
    listen_pid: Option<usize>,

    /// The seccomp filter, see [`filter::build`].
    filter: Vec<libc::sock_filter>,

    /// The start of the line that reports a failed `execve`, before the errno, see
    /// [`Self::exit_failed`].
    error_prefix: Vec<u8>,

    /// The write end of the pipe that tells whether the child executes the program, see
    /// [`Launch::fork`].
    exec_errno: Option<OwnedFd>,

    /// The attributes that the child restores before it executes the program.
    restore: &'a Restore,

    /// The wrapper's `ITIMER_REAL`, which the child arms before it executes the program.
    real_timer: Option<RealTimer>,
}

impl<'a> Exec<'a> {
    /// Prepares the execution of `command`, see [`Launch::fork`] for the parameters.
    ///
    /// The program gets the supervisor's environment. When a service manager's socket activation
    /// names the wrapper, the supervisor's parent, in `LISTEN_PID`, the child replaces the value
    /// with its own pid, see [`Self::run`], and the program gets no `LISTEN_PIDFDID`, which
    /// identifies the wrapper's pidfd. `sd_listen_fds(3)` then checks `LISTEN_PID` alone.
    fn new(
        command: &[OsString],
        executable: Option<&Path>,
        restore: &'a Restore,
        real_timer: Option<RealTimer>,
        traps: filter::Traps,
        exec_errno: Option<OwnedFd>,
    ) -> anyhow::Result<Self> {
        let Some(argv0) = command.first() else {
            bail!("the command is empty");
        };
        let program = executable.map_or(argv0.as_os_str(), Path::as_os_str);

        let args: Vec<CString> = command
            .iter()
            .map(|arg| CString::new(arg.as_bytes()))
            .try_collect()
            .context("an argument of the command contains NUL")?;
        let mut argv = args.iter().map(|arg| arg.as_ptr()).collect_vec();
        argv.push(std::ptr::null());

        let activates_wrapper = std::env::var_os(LISTEN_PID)
            .is_some_and(|pid| pid.as_bytes() == getppid().to_string().as_bytes());
        let env: Vec<CString> = std::env::vars_os()
            .filter(|(name, _)| !(activates_wrapper && name == LISTEN_PIDFDID))
            .map(|(name, value)| {
                let mut variable = name.into_vec();
                variable.push(b'=');
                variable.extend(value.into_vec());
                CString::new(variable)
            })
            .try_collect()
            .context("a variable of the environment contains NUL")?;
        let mut envp = env.iter().map(|variable| variable.as_ptr()).collect_vec();
        envp.push(std::ptr::null());
        let listen_pid = activates_wrapper
            .then(|| {
                env.iter().position(|variable| {
                    variable
                        .as_bytes()
                        .strip_prefix(LISTEN_PID.as_bytes())
                        .is_some_and(|rest| rest.starts_with(b"="))
                })
            })
            .flatten();

        let mut error_prefix = b"mirrord: failed to execute ".to_vec();
        error_prefix.extend_from_slice(program.as_bytes());
        error_prefix.extend_from_slice(b": errno ");

        Ok(Self {
            program: CString::new(program.as_bytes()).context("the program's path contains NUL")?,
            search_path: executable.is_none(),
            _args: args,
            argv,
            _env: env,
            envp,
            listen_pid,
            filter: filter::build(traps),
            error_prefix,
            exec_errno,
            restore,
            real_timer,
        })
    }

    /// The child's side of [`Launch::fork`]: installs the filter, sends the listener's number over
    /// `handover`, waits for [`Starter::start`] on `go`, and executes the program. Exits with 126
    /// when a step before `execve` fails, see [`Self::exit_failed`] for `execve` itself.
    ///
    /// The child must not allocate, so it calls the raw `execve` and `execvpe`: nix's allocate the
    /// arrays of the arguments and the environment. It never returns, so no destructors run except
    /// the listener's.
    ///
    /// # Safety
    ///
    /// Only the child of [`Launch::fork`] may call this, because it changes the state of the whole
    /// process, and the process that forked it must have had a single thread, because `execvpe`
    /// takes locks.
    unsafe fn run(mut self, handover: &UnixStream, go: &UnixStream) -> ! {
        // SAFETY: `_exit` ends the child without running anything of the supervisor's, like its
        // destructors.
        let fail = || -> ! { unsafe { libc::_exit(126) } };

        // SAFETY: the caller guarantees that this is the child of `Launch::fork`.
        unsafe { self.restore.apply() };
        if prctl::set_no_new_privs().is_err() {
            fail();
        }

        // The child's copy of the listener closes at the end of the block, before the program
        // runs.
        {
            let Ok(listener) = filter::install(&self.filter) else {
                fail();
            };
            let raw = listener.as_raw_fd().to_ne_bytes();
            if send(handover.as_raw_fd(), &raw, MsgFlags::MSG_NOSIGNAL) != Ok(raw.len()) {
                fail();
            }

            let mut byte = [0u8];
            if recv(go.as_raw_fd(), &mut byte, MsgFlags::empty()) != Ok(1) {
                fail();
            }
        }

        // The variable lives on the stack until the exec. Formatting a number into a buffer on the
        // stack neither allocates nor takes a lock.
        let mut listen_pid = [0u8; 32];
        if let Some(slot) = self.listen_pid.and_then(|index| self.envp.get_mut(index)) {
            let mut cursor = listen_pid.as_mut_slice();
            if write!(cursor, "{LISTEN_PID}={}\0", getpid()).is_err() {
                fail();
            }
            *slot = listen_pid.as_ptr().cast();
        }

        if let Some(real_timer) = &self.real_timer {
            // SAFETY: as above.
            unsafe { real_timer.arm() };
        }

        // The byte tells the reader that the child got as far as `execve`. Without it, a failure
        // before this point, which closes the pipe without data, would look like a successful
        // `execve`.
        if let Some(exec_errno) = &self.exec_errno {
            let _ = write(exec_errno, &[0]);
        }

        // SAFETY: `program`, the arguments and the variables are NUL-terminated, and `argv` and
        // `envp` end with a null pointer. The caller guarantees that `execvpe` may take locks.
        unsafe {
            if self.search_path {
                libc::execvpe(
                    self.program.as_ptr(),
                    self.argv.as_ptr(),
                    self.envp.as_ptr(),
                );
            } else {
                libc::execve(
                    self.program.as_ptr(),
                    self.argv.as_ptr(),
                    self.envp.as_ptr(),
                );
            }
        }
        // SAFETY: as above.
        unsafe { self.exit_failed() }
    }

    /// Reports the failed `execve` on stderr, as the error prefix and the errno, and to the pipe of
    /// [`Self::exec_errno`], and exits like a shell: with 127 when the program wasn't found, and
    /// with 126 otherwise. Async-signal-safe.
    ///
    /// # Safety
    ///
    /// Only the child of [`Launch::fork`] may call this, because it ends the process.
    unsafe fn exit_failed(&self) -> ! {
        let errno = Errno::last_raw();
        // Formatting a number into a buffer on the stack neither allocates nor takes a lock.
        let mut line = [0u8; 16];
        let unused = {
            let mut cursor = line.as_mut_slice();
            let _ = writeln!(cursor, "{errno}");
            cursor.len()
        };
        let line = line.get(..line.len() - unused).unwrap_or_default();

        // SAFETY: both buffers are valid for their lengths, and `_exit` ends the child without
        // running anything of the supervisor's.
        unsafe {
            libc::write(
                libc::STDERR_FILENO,
                self.error_prefix.as_ptr().cast(),
                self.error_prefix.len(),
            );
            libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());

            if let Some(exec_errno) = &self.exec_errno {
                let bytes = errno.to_ne_bytes();
                libc::write(exec_errno.as_raw_fd(), bytes.as_ptr().cast(), bytes.len());
            }

            libc::_exit(if errno == libc::ENOENT { 127 } else { 126 })
        }
    }
}
