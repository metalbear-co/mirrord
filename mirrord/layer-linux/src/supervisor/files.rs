//! The handlers of the trapped path syscalls.

use std::io;

use nix::{errno::Errno, sys::stat::stat};

use super::{Call, CallError};
use crate::sys;

mod decode;
mod local;
mod paths;
mod proxied;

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

/// The state of the trapped thread that the file operations check.
impl Call {
    /// The umask of the trapped thread, from its `/proc/<tid>/status`. The supervisor applies it
    /// when it creates a file, because neither the supervisor's umask (0) nor the remote's umask
    /// is the program's.
    ///
    /// Fails when the supervisor can't read it, rather than creating the file with a mode that
    /// the program doesn't allow.
    pub(super) fn thread_umask(&self) -> super::CallResult<libc::mode_t> {
        let status = sys::task_status(self.notif.tid as libc::pid_t)
            .map_err(|error| CallError::Umask(Some(error)))?;

        status.umask.ok_or(CallError::Umask(None))
    }

    /// Fails with `EMFILE` when the trapped thread has no free descriptor below its
    /// `RLIMIT_NOFILE`.
    ///
    /// The kernel takes the program's descriptor before it opens the file, so an open that fails
    /// with `EMFILE` never creates or truncates the file. The supervisor opens the file before it
    /// injects the descriptor into the program, so an open that creates or truncates a remote
    /// file ([`proxied`]) or a local one ([`local`]) checks first. The check races with the
    /// program's other threads. When the supervisor can't tell, the open goes ahead.
    pub(super) fn ensure_free_descriptor(&self) -> io::Result<()> {
        let tid = self.notif.tid;
        // nix's `getrlimit` reads the supervisor's own limits, and rustix's `prlimit` always sets
        // new ones, so the syscall reads the thread's limits directly.
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `prlimit` only writes the current limits into `limits`.
        let read =
            unsafe { libc::prlimit(tid, libc::RLIMIT_NOFILE, std::ptr::null(), &mut limits) };
        if Errno::result(read).is_err() {
            return Ok(());
        }
        let limit = limits.rlim_cur;

        // On the supported kernels, the size of the directory is the number of open descriptors.
        // So when that number is below the limit, the supervisor doesn't need to list the
        // descriptors.
        let path = format!("/proc/{tid}/fd");
        let open = stat(path.as_str()).map_or(0, |fds| fds.st_size as u64);
        if open > 0 && open < limit {
            return Ok(());
        }

        // The number includes the descriptors at or above the limit, which the program may have
        // opened before it lowered the limit, so the supervisor counts the ones below it.
        let Ok(entries) = std::fs::read_dir(&path) else {
            return Ok(());
        };
        let open_below_limit = entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u64>().ok())
            .filter(|&fd| fd < limit)
            .count();
        if open_below_limit as u64 >= limit {
            return Err(io::Error::from(Errno::EMFILE));
        }

        Ok(())
    }
}
