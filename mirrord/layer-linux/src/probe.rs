use std::{io, time::Duration};

use nix::{errno::Errno, sys::wait::WaitStatus, unistd::Pid};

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
