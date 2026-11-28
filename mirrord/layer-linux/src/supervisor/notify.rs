//! The listener of the seccomp notifications, driven by the Tokio runtime.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::Arc,
};

use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use tokio::io::{Interest, unix::AsyncFd};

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
}

/// A handle to the listener, shared by the tasks that handle the notifications.
#[derive(Clone)]
pub struct Listener {
    fd: Arc<AsyncFd<OwnedFd>>,
}

impl Listener {
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        Ok(Self {
            // SAFETY: the `AsyncFd` owns the descriptor, so it stays open while it's registered.
            fd: Arc::new(unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE)? }),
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

    /// Completes the trapped syscall.
    ///
    /// Fails with `ENOENT` when the notification is no longer valid, because the task was killed.
    pub fn respond(&self, id: u64, response: Response) -> io::Result<()> {
        let (val, error, flags) = match response {
            Response::Continue => (0, 0, libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32),
        };
        let resp = libc::seccomp_notif_resp {
            id,
            val,
            error,
            flags,
        };

        loop {
            match sys::seccomp_notif_send(self.raw(), &resp) {
                Ok(()) => return Ok(()),
                // The kernel fails with `EINTR`, which `SA_RESTART` doesn't restart, when a signal
                // comes while it waits for the listener's lock. The notification then still waits
                // for its reply, and no other ioctl can receive it again.
                Err(Errno::EINTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
    }
}
