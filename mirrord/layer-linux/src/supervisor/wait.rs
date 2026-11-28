//! Holding a trapped syscall while its thread may want attention, and waiting for the readiness of
//! local descriptors.
//!
//! The filter is installed with `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV` (see
//! [`super::filter::install`]): once the supervisor has received a notification, only a fatal
//! signal aborts the syscall, and the supervisor's reply always reaches the thread. While the
//! supervisor holds a syscall, the signals for the thread wait, and so does a stop (`^Z`) or a
//! debugger that attaches to it: they reach the thread right after the reply. That is what file
//! syscalls get, see [`Call::handle_file`]. The emulated socket syscalls may wait for a long time,
//! for a datagram or a connection, so the supervisor watches their threads, and ends such a
//! syscall with a restart code as soon as something wants its thread's attention, see
//! [`Call::until_interrupted`].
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
//! Once a hold has lasted 10 ms, the thread is sampled every 10 ms (every 50 ms once the hold has
//! lasted 1 s), so that only long holds pay for the samples, see [`next_sample`]. A sample of a
//! socket syscall's thread reads its state from `/proc/<tid>/task/<tid>/stat`, which the first
//! sample opens, and checks the notification, which proves that the file is the trapped thread's,
//! because the tid could have been reused. A read costs about half a microsecond, whatever the
//! number of the process's threads, while a read of `/proc/<tid>/stat` sums the times of all the
//! threads, and costs about 20 µs in a process of 1024 threads. A sample of a file syscall's
//! thread only checks the notification, see [`Call::gone`].
//!
//! The samples of all the holds land on the same instants, the multiples of the interval since
//! the supervisor's first sample, so that a single wakeup of the runtime samples all the threads
//! that wait, including the hundreds of threads of a server that wait in `accept` or `recv`.

use std::{
    fs::File,
    io,
    os::{fd::BorrowedFd, unix::fs::FileExt},
    sync::OnceLock,
    time::Duration,
};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use procfs::process::ProcState;
use tokio::{
    io::{Interest, unix::AsyncFd},
    time::Instant,
};

use super::Call;

#[cfg(test)]
mod tests;

/// Why a hold ended before its work was done, see [`Call::until_interrupted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupted {
    /// Something wants the thread's attention (the D rule, see the module's docs), so a reply
    /// with a restart code right away behaves as the syscall would without the seccomp layer.
    Attention,

    /// The thread is gone (killed, or exited), and nothing reaches it anymore.
    Gone,
}

impl Call {
    /// Runs `wait` until the thread wants attention or is gone, while the syscall is held.
    ///
    /// Nothing may have been done for the syscall when `wait` is dropped, because its thread then
    /// runs a signal handler or stops, and the syscall restarts or fails with `EINTR`. On
    /// [`Interrupted::Attention`], the caller must reply with a restart code, with no await in
    /// between: `-ERESTARTSYS`, which is restarted after a handler with `SA_RESTART` and fails with
    /// `EINTR` otherwise, or `-ERESTARTNOINTR`, which is always restarted. On [`Interrupted::Gone`],
    /// the caller may drop its work, because no reply reaches the thread anymore.
    pub async fn until_interrupted<F: Future>(&self, wait: F) -> Result<F::Output, Interrupted> {
        tokio::select! {
            biased;
            output = wait => Ok(output),
            interrupted = self.interruption() => Err(interrupted),
        }
    }

    /// Resolves when the thread wants attention or is gone, see the module's docs.
    async fn interruption(&self) -> Interrupted {
        loop {
            tokio::time::sleep_until(next_sample(self.trapped_at, Instant::now(), epoch())).await;

            let mut stat = self.thread_stat.borrow_mut();
            if stat.is_none() {
                // The next sample retries when this fails, for example when the supervisor is out
                // of descriptors.
                *stat = File::open(format!("/proc/{0}/task/{0}/stat", self.notif.tid)).ok();
            }
            let state = stat.as_ref().and_then(thread_state);
            // The check right after the read proves that the state was the thread's, see the
            // module's docs.
            if !self.listener.is_valid(self.notif.id) {
                return Interrupted::Gone;
            }
            // `D`, see the D rule in the module's docs.
            if state == Some(ProcState::Waiting) {
                return Interrupted::Attention;
            }
        }
    }

    /// Resolves once the thread is gone (killed, or exited), checked on the schedule in the
    /// module's docs.
    pub(super) async fn gone(&self) {
        loop {
            tokio::time::sleep_until(next_sample(self.trapped_at, Instant::now(), epoch())).await;
            if !self.listener.is_valid(self.notif.id) {
                return;
            }
        }
    }
}

/// When to look at the thread next, for a hold since `since`, see the module's docs. Past
/// `WATCH_DELAY`, the samples land on the multiples of their interval since `epoch`, the same for
/// every hold, so that one wakeup of the runtime samples all the threads that it watches.
fn next_sample(since: Instant, now: Instant, epoch: Instant) -> Instant {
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
        return since + WATCH_DELAY;
    }
    let interval = if held < WATCH_SLOW_AFTER {
        WATCH_INTERVAL
    } else {
        WATCH_SLOW_INTERVAL
    };
    let ticks = now.saturating_duration_since(epoch).as_nanos() / interval.as_nanos() + 1;

    epoch + Duration::from_nanos((ticks * interval.as_nanos()) as u64)
}

/// The start of the grid of the samples, see [`next_sample`].
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();

    *EPOCH.get_or_init(Instant::now)
}

/// The state of a task from its `/proc/<tid>/stat`, or [`None`] when the task is gone.
///
/// The state is read here rather than with procfs's `Stat`, because the supervisor samples each
/// waiting thread every 10 ms on the runtime's only thread, and `Stat` allocates and parses all
/// the 52 fields of the line, where the supervisor needs one byte.
pub(super) fn thread_state(stat: &File) -> Option<ProcState> {
    // `<pid> (<comm>) <state> ...`, where the comm takes at most 64 bytes.
    let mut buf = [0u8; 128];
    let len = stat.read_at(&mut buf, 0).ok()?;

    parse_state(buf.get(..len)?)
}

/// The state in a `/proc/<tid>/stat` line: the first field after the last `)`, because the comm
/// before it may contain one.
fn parse_state(stat: &[u8]) -> Option<ProcState> {
    let comm_end = stat.iter().rposition(|&byte| byte == b')')?;
    let state = stat
        .get(comm_end + 1..)?
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())?;

    ProcState::from_char(char::from(state))
}

/// Waits until the local descriptor is ready. Fails with `EPERM` for descriptors that epoll
/// doesn't support, like regular files.
///
/// Waits as long as it takes: the file syscalls that wait here hold their thread anyway, and the
/// socket syscalls wait through [`Call::until_interrupted`].
pub async fn wait_ready(fd: BorrowedFd<'_>, interest: Interest) -> io::Result<()> {
    // SAFETY: the borrow keeps the descriptor open as long as the registration lives.
    let registered = unsafe { AsyncFd::register_with_interest(fd, interest)? };
    registered.ready(interest).await?.clear_ready();

    Ok(())
}

/// Whether the descriptor is ready for any of `events` right now.
pub fn poll_now(fd: BorrowedFd<'_>, events: libc::c_short) -> bool {
    let events = PollFlags::from_bits_retain(events);
    let mut pollfds = [PollFd::new(fd, events)];
    let polled = poll(&mut pollfds, PollTimeout::ZERO);
    let [pollfd] = pollfds;
    polled.is_ok_and(|ready| ready > 0)
        && pollfd
            .revents()
            .is_some_and(|revents| revents.intersects(events))
}
