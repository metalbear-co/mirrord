//! The handlers of the trapped path syscalls.

use std::io;

use nix::errno::Errno;

use super::CallError;

mod decode;
mod paths;

/// Why a handler doesn't emulate the syscall.
enum Bail {
    /// The kernel executes the syscall.
    Continue,

    /// The syscall fails with this error.
    Fail(CallError),
}

impl From<CallError> for Bail {
    /// A path request that the remote leaves to the local filesystem continues in the kernel.
    fn from(error: CallError) -> Self {
        match error {
            CallError::LeftLocal(..) => Self::Continue,
            error => Self::Fail(error),
        }
    }
}

impl From<io::Error> for Bail {
    fn from(error: io::Error) -> Self {
        Self::Fail(error.into())
    }
}

impl From<Errno> for Bail {
    fn from(errno: Errno) -> Self {
        Self::Fail(errno.into())
    }
}

type Outcome<T> = Result<T, Bail>;
