//! The probe role: checks that the machine lets the seccomp layer run a program, before the CLI
//! gives up its terminal output to the program.
//!
//! The probe forks a child, which first makes the calls with which the wrapper and the supervisor
//! set themselves up: it becomes a child subreaper, moves itself into a process group with
//! `setpgid`, and starts a session of its own. The child then installs a seccomp
//! filter and makes a trapped syscall. The probe handles that syscall the way the supervisor
//! handles the program's: it takes the listener with `pidfd_getfd`, opens a pidfd of the trapped
//! thread with `PIDFD_THREAD`, waits for the child with `waitid(P_PIDFD)`, reads and writes the
//! thread's memory, and replies with a descriptor that it injects. It also checks that it may
//! signal the child with `pidfd_send_signal`, with which the wrapper forwards signals to the
//! program. Each step fails on its own on some machines, so the probe names the one that failed,
//! and what usually causes it:
//!
//! - an older kernel, which lacks a flag or a syscall;
//! - a container whose seccomp profile denies `pidfd_getfd`, `process_vm_readv` and
//!   `process_vm_writev`, like Docker's default profile without the `SYS_PTRACE` capability;
//! - a container whose seccomp profile denies `prctl`, `setpgid`, `setsid`, `waitid` or
//!   `pidfd_send_signal`;
//! - Yama's `ptrace_scope` 2 or 3, which deny reading another process's memory and descriptors
//!   even to its ancestors;
//! - a kernel built without `CONFIG_PROC_CHILDREN`, which lacks the lists of a process's children
//!   that the supervisor reads to learn when the program's processes are gone.

use std::{
    io::{self, IoSlice, IoSliceMut},
    mem::DropGuard,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
        unix::net::UnixStream,
    },
    thread,
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        prctl,
        signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, sigaction},
        socket::{MsgFlags, recv, send},
        uio::{RemoteIoVec, process_vm_readv, process_vm_writev},
        wait::{Id, WaitPidFlag, WaitStatus, waitid, waitpid},
    },
    unistd::{ForkResult, Pid, fork, getpgrp, getpid, getppid, setpgid, setsid},
};
use rustix::process::{PidfdFlags, PidfdGetfdFlags, pidfd_getfd, pidfd_open};
use serde::{Deserialize, Serialize};

use crate::{
    supervisor::{filter, jobs},
    sys,
};

#[cfg(test)]
mod tests;

/// A step of the probe that failed.
#[derive(Debug, thiserror::Error)]
#[error("failed to {step}")]
pub struct ProbeError {
    /// What the probe tried, like "take the listener with `pidfd_getfd`".
    step: &'static str,

    /// Why the step failed.
    #[source]
    cause: Cause,

    /// What usually makes this step fail, if the probe knows.
    hint: Option<&'static str>,
}

impl ProbeError {
    /// Returns a function that makes the error of a failed `step` from its cause, with the hint of
    /// `hints` that matches the cause's errno, if any.
    fn step<E: Into<Cause>>(step: &'static str, hints: Hints) -> impl FnOnce(E) -> Self {
        move |cause| {
            let cause = cause.into();
            Self {
                step,
                hint: cause.errno().and_then(|errno| hints.for_errno(errno)),
                cause,
            }
        }
    }

    /// What usually makes the failed step fail, like a capability that a container lacks, if the
    /// probe knows. The error's chain of causes doesn't hold it, so a caller that shows the error
    /// should show the hint too.
    pub fn hint(&self) -> Option<&'static str> {
        self.hint
    }
}

/// The usual causes of a failed step of the probe, by errno, see [`ProbeError::hint`]. Other
/// errnos, like `EMFILE`, have causes that the machine doesn't decide, and get no hint.
#[derive(Clone, Copy, Default)]
struct Hints {
    /// Whether the step needs a syscall or a flag that older kernels lack, which they refuse with
    /// `EINVAL` or `ENOSYS`.
    new_kernel: bool,

    /// What denies the step when it fails with `EPERM` or `EACCES`, like a container's seccomp
    /// profile.
    denied: Option<&'static str>,

    /// What the kernel lacks when the step fails with `ENOENT`, like a file of `/proc`.
    missing: Option<&'static str>,
}

impl Hints {
    /// The hint for a failure of the step with `errno`, if any.
    fn for_errno(self, errno: Errno) -> Option<&'static str> {
        const OLD_KERNEL: &str = "The seccomp layer needs Linux 6.9 or newer.";

        match errno {
            Errno::EINVAL | Errno::ENOSYS if self.new_kernel => Some(OLD_KERNEL),
            Errno::EPERM | Errno::EACCES => self.denied,
            Errno::ENOENT => self.missing,
            _ => None,
        }
    }
}

/// Why a step of the probe failed.
#[derive(Debug, thiserror::Error)]
enum Cause {
    #[error(transparent)]
    Os(#[from] Errno),

    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("the child died")]
    ChildDied,

    #[error("the child sent an invalid report")]
    InvalidReport(#[source] bincode::error::DecodeError),

    #[error("the child ended with {0:?}")]
    ChildEnded(WaitStatus),

    #[error("the list {children:?} doesn't hold the child {child}")]
    NotListed {
        child: Pid,
        children: Vec<libc::pid_t>,
    },

    #[error("nothing arrived within {TIMEOUT:?}")]
    TimedOut,
}

impl From<rustix::io::Errno> for Cause {
    fn from(errno: rustix::io::Errno) -> Self {
        Self::Os(Errno::from_raw(errno.raw_os_error()))
    }
}

impl Cause {
    /// The errno of the cause, if it has one.
    fn errno(&self) -> Option<Errno> {
        match self {
            Self::Os(errno) => Some(*errno),
            Self::Io(error) => error.raw_os_error().map(Errno::from_raw),
            Self::ChildDied
            | Self::InvalidReport(..)
            | Self::ChildEnded(..)
            | Self::NotListed { .. }
            | Self::TimedOut => None,
        }
    }
}

/// How long the probe waits for each message from the child.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Runs the probe, and exits with 0 when the seccomp layer can run a program, or prints the reason
/// and exits with 1.
///
/// The reason is the failed step with its chain of causes on one line, and the hint on a line of
/// its own.
pub fn main() -> ! {
    let code = match probe() {
        Ok(()) => 0,
        Err(error) => {
            let hint = error.hint();
            eprintln!("{:#}", anyhow::Error::new(error));
            if let Some(hint) = hint {
                eprintln!("{hint}");
            }
            1
        }
    };

    std::process::exit(code)
}

/// Runs the probe, and returns the step that failed.
pub fn probe() -> Result<(), ProbeError> {
    // The filter traps `getppid`, which the child calls only once after it installs the filter.
    let program = [
        filter::stmt(filter::LOAD, filter::DATA_NR),
        filter::jump(filter::JEQ, libc::SYS_getppid as u32, 0, 1),
        filter::stmt(filter::RET, libc::SECCOMP_RET_USER_NOTIF),
        filter::stmt(filter::RET, libc::SECCOMP_RET_ALLOW),
    ];
    let parent = getpid();

    // With `SIGCHLD` ignored, the kernel would reap the child itself, and the probe couldn't wait
    // for it, so the probe sets `SIGCHLD` to its default action, like the supervisor does for its
    // own waits. The guard restores the disposition, which a role that runs after the probe in
    // this process passes on to the program.
    let _default_sigchld = default_sigchld().map_err(ProbeError::step(
        "set `SIGCHLD` to its default action",
        Hints::default(),
    ))?;

    // The probe's copy of the child's end closes at the end of the block, so that the probe reads
    // EOF when the child dies.
    let (parent_socket, pid) = {
        let (parent_socket, child_socket) = UnixStream::pair()
            .map_err(ProbeError::step("create a socket pair", Hints::default()))?;

        // SAFETY: the child makes only async-signal-safe calls, see `child`, so it can't wait for a
        // lock that another thread of this process held during the fork.
        let forked = unsafe { fork() }.map_err(ProbeError::step("fork", Hints::default()))?;
        let pid = match forked {
            ForkResult::Parent { child } => child,
            // SAFETY: this is the child of the fork.
            ForkResult::Child => unsafe { child(&program, &child_socket, parent) },
        };
        (parent_socket, pid)
    };

    if let Err(error) = handle_child(pid, &parent_socket) {
        /// How long the probe waits for the child to exit after it has killed the child.
        const KILL_TIMEOUT: Duration = Duration::from_secs(1);

        // A child that waits in its trapped syscall keeps waiting until it's killed, and a machine
        // that denies a step can deny `kill` too. So the probe waits for a bounded time, and
        // reports the failed step either way. A child that's still alive dies with this process,
        // because it set its parent-death signal. The wait polls, because the failed step may be
        // the one that opens a pidfd of the child.
        //
        // `pid` is the child, which this process hasn't reaped yet.
        let _ = kill(pid, Signal::SIGKILL);
        let deadline = Instant::now() + KILL_TIMEOUT;
        while matches!(
            waitpid(pid, Some(WaitPidFlag::WNOHANG)),
            Ok(WaitStatus::StillAlive)
        ) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }
        return Err(error);
    }

    let status = loop {
        match waitpid(pid, None) {
            Err(Errno::EINTR) => {}
            status => break status,
        }
    };
    match status {
        Ok(WaitStatus::Exited(_, 0)) => Ok(()),
        Ok(status) => Err(Cause::ChildEnded(status)),
        Err(errno) => Err(errno.into()),
    }
    .map_err(ProbeError::step(
        "complete the probe's trapped syscall",
        Hints::default(),
    ))
}

/// Sets `SIGCHLD` to its default action, so that this process can wait for its children, and
/// returns a guard that restores the previous disposition when it's dropped.
pub fn default_sigchld() -> nix::Result<DropGuard<SigAction, impl FnOnce(SigAction)>> {
    let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());

    // SAFETY: `SIG_DFL` runs no code in this process.
    let previous = unsafe { sigaction(Signal::SIGCHLD, &default) }?;
    Ok(DropGuard::new(previous, |previous| {
        // SAFETY: the disposition is the one that this process had before.
        if let Err(error) = unsafe { sigaction(Signal::SIGCHLD, &previous) } {
            tracing::warn!(%error, "failed to restore the disposition of SIGCHLD");
        }
    }))
}

/// A step of the probe's child before its trapped syscall, which the child names when the step
/// fails, see [`ChildReport`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum ChildStep {
    /// `prctl(PR_SET_CHILD_SUBREAPER)`, with which the supervisor adopts the program's orphaned
    /// processes.
    Subreaper,

    /// `setpgid`, with which the wrapper starts the supervisor in a process group of its own, and
    /// the supervisor moves the program into the job, see `supervisor::jobs`.
    ProcessGroup,

    /// `setsid`, with which the supervisor leaves the job, see `supervisor::jobs`.
    Session,

    /// `prctl(PR_SET_NO_NEW_PRIVS)`, which a process without privileges needs before it installs
    /// a seccomp filter.
    NoNewPrivs,

    /// The install of a seccomp filter with a listener.
    Filter,
}

impl ChildStep {
    /// The error of the step's failure with `errno`.
    fn failed(self, errno: Errno) -> ProbeError {
        const SUBREAPER_DENIED: &str = "The seccomp layer needs to become a child subreaper with \
            `prctl(PR_SET_CHILD_SUBREAPER)`, which a container's seccomp profile may deny.";
        const PROCESS_GROUP_DENIED: &str = "The seccomp layer needs to move processes between \
            process groups with `setpgid`, which a container's seccomp profile may deny.";
        const SESSION_DENIED: &str = "The seccomp layer needs to start a session with `setsid`, \
            which a container's seccomp profile may deny.";
        const NO_NEW_PRIVS_DENIED: &str = "The seccomp layer needs to set \
            `prctl(PR_SET_NO_NEW_PRIVS)` to install a seccomp filter, which a container's seccomp \
            profile may deny.";
        const SECCOMP_DENIED: &str = "The seccomp layer needs to install a seccomp filter with a \
            listener, which a container's seccomp profile may deny.";

        let (step, hints) = match self {
            Self::Subreaper => (
                "become a child subreaper with `PR_SET_CHILD_SUBREAPER`",
                Hints {
                    denied: Some(SUBREAPER_DENIED),
                    ..Hints::default()
                },
            ),
            Self::ProcessGroup => (
                "move into a process group with `setpgid`",
                Hints {
                    denied: Some(PROCESS_GROUP_DENIED),
                    ..Hints::default()
                },
            ),
            Self::Session => (
                "start a session with `setsid`",
                Hints {
                    denied: Some(SESSION_DENIED),
                    ..Hints::default()
                },
            ),
            Self::NoNewPrivs => (
                "set `PR_SET_NO_NEW_PRIVS`",
                Hints {
                    denied: Some(NO_NEW_PRIVS_DENIED),
                    ..Hints::default()
                },
            ),
            Self::Filter => (
                "install a seccomp filter with a listener",
                Hints {
                    new_kernel: true,
                    denied: Some(SECCOMP_DENIED),
                    ..Hints::default()
                },
            ),
        };

        ProbeError {
            step,
            cause: errno.into(),
            hint: hints.for_errno(errno),
        }
    }
}

/// What the probe's child sends over its socket before its trapped syscall: the number of the
/// filter's listener, or the step that failed, with its errno.
type ChildReport = Result<RawFd, (ChildStep, i32)>;

/// The longest encoding of a [`ChildReport`].
const MAX_CHILD_REPORT: usize = 16;

/// The child's side of the probe: makes the steps of [`ChildStep`], and sends a [`ChildReport`]
/// over `socket`. Then makes the trapped syscall, and exits with 0 when its result is the probe's
/// reply, the injected descriptor is open, and the probe set the byte that the syscall's argument
/// points to. It makes only async-signal-safe calls, and never returns.
///
/// Only the probe, `parent`, replies to the trapped syscall. When the probe dies, for example from
/// a `^C`, the child's own listener would keep the syscall waiting forever, so the child sets
/// `PR_SET_PDEATHSIG` to die with the probe.
///
/// # Safety
///
/// Only the child of the probe's fork may call this, because it changes the state of the whole
/// process and ends it.
unsafe fn child(program: &[libc::sock_filter], socket: &UnixStream, parent: Pid) -> ! {
    // SAFETY: `_exit` ends the child without running anything of the probe's, like destructors.
    let exit = |code: i32| -> ! { unsafe { libc::_exit(code) } };
    // Sends the report, and returns whether the parent got all of it. The parent waits for the
    // listener's number before it receives the trapped syscall, so without the number the syscall
    // would wait forever. The encoding into a buffer on the stack neither allocates nor takes a
    // lock.
    let report = |message: ChildReport| {
        let mut buffer = [0u8; MAX_CHILD_REPORT];
        let Ok(len) =
            bincode::serde::encode_into_slice(message, &mut buffer, bincode::config::standard())
        else {
            return false;
        };
        let encoded = buffer.get(..len).unwrap_or_default();
        send(socket.as_raw_fd(), encoded, MsgFlags::MSG_NOSIGNAL) == Ok(len)
    };
    let fail = |step: ChildStep, errno: Errno| -> ! {
        report(Err((step, errno as i32)));
        exit(1)
    };

    // The check comes after the death signal is set, so that a probe that died before it can't be
    // missed.
    if prctl::set_pdeathsig(Signal::SIGKILL).is_err() || getppid() != parent {
        exit(1);
    }

    if let Err(errno) = prctl::set_child_subreaper(true) {
        fail(ChildStep::Subreaper, errno);
    }
    // The child moves into the group that it's in already, the probe's, so that it never leads a
    // group, in which `setsid` would fail.
    if let Err(errno) = setpgid(Pid::from_raw(0), getpgrp()) {
        fail(ChildStep::ProcessGroup, errno);
    }
    if let Err(errno) = setsid() {
        fail(ChildStep::Session, errno);
    }
    if let Err(errno) = prctl::set_no_new_privs() {
        fail(ChildStep::NoNewPrivs, errno);
    }
    let listener = match filter::install(program) {
        Ok(listener) => listener,
        Err(error) => {
            let errno = error.raw_os_error().map_or(Errno::EINVAL, Errno::from_raw);
            fail(ChildStep::Filter, errno);
        }
    };
    if !report(Ok(listener.as_raw_fd())) {
        exit(1);
    }

    // The probe sets `written` to 1, and its reply is the number of the descriptor that it
    // injected. `getppid` ignores its argument.
    let mut written = 0u8;
    // SAFETY: the kernel ignores the argument, and the probe writes one byte to it.
    let injected = unsafe { libc::syscall(libc::SYS_getppid, &raw mut written) };
    // SAFETY: `fcntl` only checks the descriptor.
    let open = injected >= 0 && unsafe { libc::fcntl(injected as i32, libc::F_GETFD) } >= 0;

    exit(if open && written == 1 { 0 } else { 1 })
}

/// The parent's side of the probe: the steps of [`probe`] that can fail on some machines.
fn handle_child(pid: Pid, socket: &UnixStream) -> Result<(), ProbeError> {
    const PTRACE_DENIED: &str = "The seccomp layer needs to read the program's memory and \
        descriptors, which a container's seccomp profile denies without the `SYS_PTRACE` \
        capability (for Docker, `--cap-add SYS_PTRACE`), and which Yama's \
        `kernel.yama.ptrace_scope` 2 or 3 denies even to the program's ancestors.";
    const NO_CHILDREN: &str = "The seccomp layer needs the lists of a process's children in \
        `/proc/<pid>/task/<tid>/children`, which a kernel built without `CONFIG_PROC_CHILDREN` \
        lacks.";
    const WAIT_DENIED: &str = "The seccomp layer needs to wait for the program with `waitid`, \
        which a container's seccomp profile may deny.";
    const SIGNAL_DENIED: &str = "The seccomp layer needs to forward signals to the program with \
        `pidfd_send_signal`, which a container's seccomp profile may deny.";

    /// The step of the probe that reads the list of its children.
    const LIST_CHILDREN: &str = "list the probe's children in `/proc/self/task/<tid>/children`";

    let new_kernel = Hints {
        new_kernel: true,
        ..Hints::default()
    };
    let ptrace = Hints {
        denied: Some(PTRACE_DENIED),
        ..Hints::default()
    };

    // The child has sent its report once the socket is readable, or has closed its end.
    let mut buffer = [0u8; MAX_CHILD_REPORT];
    let report: ChildReport = wait_readable(socket.as_fd())
        .and_then(
            |()| match recv(socket.as_raw_fd(), &mut buffer, MsgFlags::MSG_DONTWAIT) {
                Ok(0) => Err(Cause::ChildDied),
                Ok(read) => {
                    let encoded = buffer.get(..read).unwrap_or_default();
                    bincode::serde::decode_from_slice(encoded, bincode::config::standard())
                        .map(|(report, _)| report)
                        .map_err(Cause::InvalidReport)
                }
                Err(errno) => Err(errno.into()),
            },
        )
        .map_err(ProbeError::step(
            "receive the child's report",
            Hints::default(),
        ))?;
    let listener_fd = report.map_err(|(step, errno)| step.failed(Errno::from_raw(errno)))?;

    let pidfd = rustix::process::Pid::from_raw(pid.as_raw())
        .ok_or(rustix::io::Errno::SRCH)
        .and_then(|pid| pidfd_open(pid, PidfdFlags::empty()))
        .map_err(ProbeError::step("open a pidfd of the child", new_kernel))?;
    let listener = pidfd_getfd(pidfd.as_fd(), listener_fd, PidfdGetfdFlags::empty()).map_err(
        ProbeError::step(
            "take the listener with `pidfd_getfd`",
            Hints {
                new_kernel: true,
                ..ptrace
            },
        ),
    )?;

    // The wrapper forwards signals to the program with `pidfd_send_signal`. Signal 0 checks that
    // the probe may signal the child, without sending a signal.
    let signal = Hints {
        new_kernel: true,
        denied: Some(SIGNAL_DENIED),
        ..Hints::default()
    };
    sys::pidfd_send_signal(pidfd.as_fd(), 0).map_err(ProbeError::step(
        "signal the child with `pidfd_send_signal`",
        signal,
    ))?;

    let notif = receive(listener.as_fd()).map_err(ProbeError::step(
        "receive the child's trapped syscall",
        Hints::default(),
    ))?;
    rustix::process::Pid::from_raw(notif.pid as libc::pid_t)
        .ok_or(rustix::io::Errno::SRCH)
        .and_then(|tid| pidfd_open(tid, PidfdFlags::from_bits_retain(libc::PIDFD_THREAD)))
        .map_err(ProbeError::step(
            "open a pidfd of a thread with `PIDFD_THREAD`",
            new_kernel,
        ))?;

    // The supervisor learns the program's state with `waitid(P_PIDFD)`, see `supervisor::Reaper`.
    // The child waits in its trapped syscall, so it has no state to report.
    let wait = Hints {
        new_kernel: true,
        denied: Some(WAIT_DENIED),
        ..Hints::default()
    };
    waitid(
        Id::PIDFd(pidfd.as_fd()),
        WaitPidFlag::WEXITED
            | WaitPidFlag::WSTOPPED
            | WaitPidFlag::WCONTINUED
            | WaitPidFlag::WNOWAIT
            | WaitPidFlag::WNOHANG,
    )
    .map_err(ProbeError::step(
        "wait for the child with `waitid(P_PIDFD)`",
        wait,
    ))?;

    // The supervisor learns from the lists of its children when the program's processes are gone,
    // see `supervisor::jobs`. The child waits in its trapped syscall, so it's listed.
    let list = Hints {
        missing: Some(NO_CHILDREN),
        ..Hints::default()
    };
    let children = jobs::children().map_err(ProbeError::step(LIST_CHILDREN, list))?;
    if !children.contains(&pid.as_raw()) {
        return Err(ProbeError {
            step: LIST_CHILDREN,
            cause: Cause::NotListed {
                child: pid,
                children,
            },
            hint: None,
        });
    }

    // The instruction that made the syscall is in the child's memory.
    let thread = Pid::from_raw(notif.pid as libc::pid_t);
    let mut byte = [0u8];
    let instruction = RemoteIoVec {
        base: notif.data.instruction_pointer as usize,
        len: 1,
    };
    process_vm_readv(thread, &mut [IoSliceMut::new(&mut byte)], &[instruction]).map_err(
        ProbeError::step("read the child's memory with `process_vm_readv`", ptrace),
    )?;

    // The supervisor writes the results of the syscalls that it emulates into the program's
    // memory, as the probe writes the child's byte here.
    let written = RemoteIoVec {
        base: notif.data.args[0] as usize,
        len: 1,
    };
    process_vm_writev(thread, &[IoSlice::new(&[1])], &[written]).map_err(ProbeError::step(
        "write the child's memory with `process_vm_writev`",
        ptrace,
    ))?;

    let null = std::fs::File::open("/dev/null")
        .map_err(ProbeError::step("open /dev/null", Hints::default()))?;
    let addfd = libc::seccomp_notif_addfd {
        id: notif.id,
        flags: libc::SECCOMP_ADDFD_FLAG_SEND as u32,
        srcfd: null.as_raw_fd() as u32,
        newfd: 0,
        newfd_flags: libc::O_CLOEXEC as u32,
    };
    // The kernel waits for the listener's lock interruptibly.
    loop {
        match sys::seccomp_notif_addfd(listener.as_fd(), &addfd) {
            Err(Errno::EINTR) => {}
            result => {
                result.map_err(ProbeError::step(
                    "reply with a descriptor with `SECCOMP_IOCTL_NOTIF_ADDFD`",
                    new_kernel,
                ))?;
                return Ok(());
            }
        }
    }
}

/// Receives the child's notification, waiting for at most [`TIMEOUT`].
fn receive(listener: BorrowedFd<'_>) -> Result<libc::seccomp_notif, Cause> {
    wait_readable(listener)?;

    loop {
        match sys::seccomp_notif_recv(listener) {
            Ok(notif) => return Ok(notif),
            Err(Errno::EINTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// Waits until `fd` is readable, for at most [`TIMEOUT`].
///
/// The wait continues when a signal interrupts it, which happens even without a handler, for
/// example when the process is stopped and continued, see `signal(7)`.
fn wait_readable(fd: BorrowedFd<'_>) -> Result<(), Cause> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let mut pollfds = [PollFd::new(fd, PollFlags::POLLIN)];
        // What's left of `TIMEOUT`, a few seconds, fits in the milliseconds of an `i32`.
        let timeout = PollTimeout::try_from(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(PollTimeout::MAX);
        match poll(&mut pollfds, timeout) {
            Ok(0) => return Err(Cause::TimedOut),
            Ok(_) => return Ok(()),
            Err(Errno::EINTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
}
