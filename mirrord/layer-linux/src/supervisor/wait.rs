//! Holding a trapped syscall, and waiting for the readiness of local descriptors.
//!
//! The filter is installed with `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV` (see
//! [`super::filter::install`]): once the supervisor has received a notification, only a fatal
//! signal aborts the syscall, and the supervisor's reply always reaches the thread. While the
//! supervisor holds a syscall, the signals for the thread wait, and so does a stop (`^Z`) or a
//! debugger that attaches to it: they reach the thread right after the reply. That is what file
//! syscalls get, see [`Call::handle_file`].
//!
//! # The D rule
//!
//! The trapped thread first sleeps interruptibly (`S` in `/proc/<tid>/stat`). The kernel switches
//! it to the killable sleep (`D`) only when something that wants the thread's attention wakes it: a
//! handled signal routed to it (directed at the thread or at the process), a job control stop
//! (including one that another thread initiated), a ptrace attach or interrupt, a cgroup freeze, a
//! core dump. Another thread never clears its pending signal flag, so `D` while the supervisor
//! holds the notification means exactly that a reply with a restart code (`-ERESTARTSYS`,
//! `-ERESTARTNOINTR`) behaves as the syscall would without the seccomp layer: the kernel handles
//! the signal (runs the handler, stops the thread, ...), and restarts the syscall or fails it
//! with `EINTR`. A restart code in a reply to a thread that isn't in `D` leaks to the program as
//! errno 512 or 513. Any other reply completes the syscall, and the signal is handled right after
//! it.
//!
//! `SECCOMP_IOCTL_NOTIF_ADDFD` without `SECCOMP_ADDFD_FLAG_SEND` would wake the thread too, so it
//! is never used. Fatal signals and exits make the notification invalid
//! ([`Listener::is_valid`](super::notify::Listener::is_valid)).
//!
//! A test in [`super::filter`] asserts this behavior of the kernel.
//!
//! # Watching a hold
//!
//! Once a hold has lasted 10 ms, the notification is checked every 10 ms (every 50 ms once the
//! hold has lasted 1 s), so that the supervisor learns when the thread is gone, see [`Call::gone`].
//! Only long holds pay for the checks, see [`next_sample`].

use std::{io, os::fd::BorrowedFd, time::Duration};

use tokio::{
    io::{Interest, unix::AsyncFd},
    time::Instant,
};

use super::Call;

#[cfg(test)]
mod tests;

impl Call {
    /// Resolves once the thread is gone (killed, or exited), checked on the schedule in the
    /// module's docs.
    pub(super) async fn gone(&self) {
        loop {
            tokio::time::sleep_until(next_sample(self.trapped_at, Instant::now())).await;
            if !self.listener.is_valid(self.notif.id) {
                return;
            }
        }
    }
}

/// When to look at the thread next, for a hold since `since`, see the module's docs.
fn next_sample(since: Instant, now: Instant) -> Instant {
    /// How long a hold lasts before the thread is watched.
    const WATCH_DELAY: Duration = Duration::from_millis(10);

    /// How often the thread is watched.
    const WATCH_INTERVAL: Duration = Duration::from_millis(10);

    /// How long a hold lasts before the thread is watched less often.
    const WATCH_SLOW_AFTER: Duration = Duration::from_secs(1);

    /// How often the thread is watched after `WATCH_SLOW_AFTER`.
    const WATCH_SLOW_INTERVAL: Duration = Duration::from_millis(50);

    let held = now.saturating_duration_since(since);
    if held < WATCH_DELAY {
        since + WATCH_DELAY
    } else if held < WATCH_SLOW_AFTER {
        now + WATCH_INTERVAL
    } else {
        now + WATCH_SLOW_INTERVAL
    }
}

/// Waits until the local descriptor is ready. Fails with `EPERM` for descriptors that epoll
/// doesn't support, like regular files.
///
/// Waits as long as it takes, because the file syscalls that wait here hold their thread anyway.
pub async fn wait_ready(fd: BorrowedFd<'_>, interest: Interest) -> io::Result<()> {
    // SAFETY: the borrow keeps the descriptor open as long as the registration lives.
    let registered = unsafe { AsyncFd::register_with_interest(fd, interest)? };
    registered.ready(interest).await?.clear_ready();

    Ok(())
}
