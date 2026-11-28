//! The listener of the seccomp notifications, driven by the Tokio runtime.

use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    rc::Rc,
};

use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use tokio::io::{Interest, unix::AsyncFd};

use super::CallError;
use crate::sys;

/// A trapped syscall.
#[derive(Debug, Clone, Copy)]
pub struct Notification {
    pub id: u64,

    /// The thread id of the trapped task, in the supervisor's pid namespace.
    pub tid: libc::pid_t,

    pub nr: libc::c_long,
    pub args: [u64; 6],
}

/// How a trapped syscall completes.
#[derive(Debug)]
pub enum Response {
    /// The kernel executes the syscall as if the filter had let it through.
    Continue,

    /// The syscall returns this value when it's not negative, and fails with the negated errno
    /// otherwise.
    Return(i64),

    /// The descriptor is installed in the program, and the syscall returns its number, in one
    /// step.
    InjectFd {
        /// The supervisor's copy of the descriptor that the program gets.
        fd: OwnedFd,

        /// Whether the program's descriptor gets `O_CLOEXEC`.
        cloexec: bool,
    },
}

impl Response {
    /// A response that returns the value of a successful result, and fails with the errno of a
    /// failed one, see [`Self::error`].
    pub fn from_result<T: Into<i64>, E: Into<CallError>>(result: Result<T, E>) -> Self {
        match result {
            Ok(value) => Self::Return(value.into()),
            Err(error) => Self::error(error),
        }
    }

    /// A response that fails with the error's errno, or with `EIO` for an error without one. A
    /// thread that is gone never gets the reply, and a path request that the remote left local
    /// continues in [`super::files`] before it gets here.
    pub fn error(error: impl Into<CallError>) -> Self {
        let errno = error.into().raw_os_error().unwrap_or(libc::EIO);

        Self::Return(-i64::from(errno))
    }
}

/// A handle to the listener, shared by the tasks that handle the notifications.
#[derive(Clone)]
pub struct Listener {
    fd: Rc<AsyncFd<OwnedFd>>,
}

impl Listener {
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        Ok(Self {
            // SAFETY: the `AsyncFd` owns the descriptor, so it stays open while it's registered.
            fd: Rc::new(unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE)? }),
        })
    }

    fn raw(&self) -> BorrowedFd<'_> {
        self.fd.get_ref().as_fd()
    }

    /// Waits for the next notification.
    ///
    /// Returns [`None`] once no task uses the filter anymore.
    ///
    /// `SECCOMP_IOCTL_NOTIF_RECV` waits until a notification comes, rather than failing with
    /// `EAGAIN`, and Tokio's readiness is edge-triggered, so the readiness doesn't show whether a
    /// notification is still pending. A receive that waited would block the runtime's thread, and
    /// with it the replies to the notifications that the supervisor received before, so the
    /// listener receives only when `poll` reports a notification.
    ///
    /// The listener waits for errors too: when a signal interrupts the kernel's wait for the
    /// listener's lock, the listener reports `EPOLLERR` in place of `EPOLLIN`, and epoll then
    /// consumes the edge of the pending notification with that error, see [`Self::has_pending`].
    pub async fn recv(&self) -> io::Result<Option<Notification>> {
        loop {
            let mut guard = self.fd.ready(Interest::READABLE | Interest::ERROR).await?;
            if guard.ready().is_read_closed() {
                return Ok(None);
            }
            if !self.has_pending()? {
                guard.clear_ready();
                continue;
            }

            let notif = match sys::seccomp_notif_recv(self.raw()) {
                Ok(notif) => notif,
                // The task was killed before the supervisor received the notification.
                Err(Errno::ENOENT | Errno::EINTR) => continue,
                Err(errno) => return Err(errno.into()),
            };

            return Ok(Some(Notification {
                id: notif.id,
                tid: notif.pid as libc::pid_t,
                nr: notif.data.nr as libc::c_long,
                args: notif.data.args,
            }));
        }
    }

    /// Whether a notification waits to be received.
    ///
    /// Only [`Self::recv`] receives the notifications, so the notification stays pending until it
    /// does, unless its task is killed meanwhile, and the receive then fails with `ENOENT` rather
    /// than waiting.
    ///
    /// The listener reports `POLLERR` rather than its notifications when a signal comes while the
    /// kernel waits for the listener's lock, which a trapping thread holds for a moment. The
    /// signal is handled when `poll` returns, so the next `poll` gets the lock.
    fn has_pending(&self) -> io::Result<bool> {
        loop {
            let mut pollfds = [PollFd::new(self.raw(), PollFlags::POLLIN)];
            let polled = poll(&mut pollfds, PollTimeout::ZERO);
            let [pollfd] = pollfds;
            let revents = pollfd.revents().unwrap_or(PollFlags::empty());
            match polled {
                Ok(_) if revents.contains(PollFlags::POLLERR) => {}
                Ok(_) => return Ok(revents.contains(PollFlags::POLLIN)),
                // A signal that comes during the `poll` interrupts it, even without a timeout.
                Err(Errno::EINTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
    }

    /// Whether the notification still waits for its reply, which means that its thread wasn't
    /// killed, because only a fatal signal aborts a received notification (see
    /// [`super::filter::install`]).
    ///
    /// Proves that the thread's tid wasn't reused, so it must be checked after reading the thread's
    /// memory or descriptors, see [`super::memory`].
    ///
    /// The kernel fails with `ENOENT` when the notification is no longer valid, and with `EINTR`
    /// when a signal comes while it waits for the listener's lock, which says nothing about the
    /// notification, so the check is then repeated.
    pub fn is_valid(&self, id: u64) -> bool {
        loop {
            match sys::seccomp_notif_id_valid(self.raw(), id) {
                Ok(()) => return true,
                Err(Errno::EINTR) => {}
                Err(_) => return false,
            }
        }
    }

    /// Completes the trapped syscall.
    ///
    /// Fails with `ENOENT` when the notification is no longer valid, because the task was killed,
    /// and then gives the response back, so that the caller can release what it holds. A
    /// [`Response::InjectFd`] also fails when the kernel can't install the descriptor, for example
    /// with `EMFILE`, and the notification then still waits for its reply.
    pub fn respond(&self, id: u64, response: Response) -> Result<(), (io::Error, Response)> {
        let send = |val, error, flags| {
            let resp = libc::seccomp_notif_resp {
                id,
                val,
                error,
                flags,
            };
            sys::seccomp_notif_send(self.raw(), &resp)
        };

        loop {
            let result = match response {
                // `SECCOMP_ADDFD_FLAG_SEND` installs the descriptor and replies in one step.
                // Without it, the thread would wake up and see a signal pending, see
                // `super::wait`.
                Response::InjectFd { ref fd, cloexec } => {
                    let addfd = libc::seccomp_notif_addfd {
                        id,
                        flags: libc::SECCOMP_ADDFD_FLAG_SEND as u32,
                        srcfd: fd.as_raw_fd() as u32,
                        newfd: 0,
                        newfd_flags: if cloexec { libc::O_CLOEXEC as u32 } else { 0 },
                    };
                    sys::seccomp_notif_addfd(self.raw(), &addfd).map(|_| ())
                }
                Response::Continue => send(0, 0, libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32),
                Response::Return(value) if value < 0 => send(0, value as i32, 0),
                Response::Return(value) => send(value, 0, 0),
            };
            match result {
                Ok(()) => return Ok(()),
                // The kernel fails with `EINTR`, which `SA_RESTART` doesn't restart, when a signal
                // comes while it waits for the listener's lock. The notification then still waits
                // for its reply, and no other ioctl can receive it again.
                Err(Errno::EINTR) => {}
                Err(errno) => return Err((errno.into(), response)),
            }
        }
    }
}
