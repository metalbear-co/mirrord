use std::{
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    time::Duration,
};

use nix::{
    errno::Errno,
    sys::{
        prctl,
        signal::Signal,
        socket::{MsgFlags, send},
        wait::WaitStatus,
    },
    unistd::{Pid, getpgrp, getppid, setpgid, setsid},
};
use serde::{Deserialize, Serialize};

use crate::supervisor::filter;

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
