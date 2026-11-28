//! Job control around the program's process group, and the end of the program's processes.
//!
//! The program runs in the wrapper's process group, the job, so that the shell's job control and
//! the terminal's signals reach it as they would reach the program without the seccomp layer. The
//! supervisor, which is the program's parent, and the parent of the program's orphaned processes,
//! runs in a session of its own (see [`super::launch`]), so that the kernel applies the orphaned
//! process group rule to the job as it would without the seccomp layer.
//!
//! The kernel considers a process group orphaned when none of its members has a parent in a
//! different process group of the same session. When a group becomes orphaned and has stopped
//! members, the kernel sends it `SIGHUP` and `SIGCONT`, so that a stopped job that an exiting
//! shell left behind doesn't stay stopped forever. In an orphaned group, the kernel also discards
//! the stop signals that the terminal generates (`SIGTSTP`, `SIGTTIN`, `SIGTTOU`), and fails the
//! reads from the terminal with `EIO`. A supervisor in the job's session would keep the job, and
//! every process group of the program, from being orphaned for as long as it runs. In a session of
//! its own, it keeps none of them from being orphaned, like `init`, which adopts the orphaned
//! processes of a program that runs without the seccomp layer. The wrapper keeps the job from being
//! orphaned while it runs, as the program would, because its parent, normally the shell, is in
//! another process group of the same session.
//!
//! The supervisor can't run in the job's process group either, because it would then receive
//! every signal sent to the job, like `kill %1` from the shell or `kill 0` from the program. It
//! can't ignore `SIGSTOP` and `SIGKILL`, and it must keep serving the program's daemons, which
//! live in other process groups.

use std::{collections::HashSet, convert::Infallible, fs, io, os::fd::BorrowedFd, time::Duration};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use rustix::process::{WaitId, WaitIdOptions, waitid};
use tokio::io::{Interest, unix::AsyncFd};

use crate::sys;

#[cfg(test)]
mod tests;

/// Kills the program with `SIGKILL` once the wrapper exits, when the program still runs. Never
/// returns.
///
/// The wrapper exits by itself only after the supervisor has reported the program's exit, and the
/// signal then does nothing. So the program still runs only when something killed the wrapper,
/// like an IDE that stops the program with `SIGKILL`, which it sends to the wrapper, because the
/// wrapper is the process that the IDE started. Without the seccomp layer, the signal would have
/// killed the program, and nothing else would end the program and its session in the intproxy.
/// The program's other processes keep running, like the daemons of a program that exits normally:
/// without the seccomp layer, such a signal kills the program's process alone too.
///
/// * `wrapper` - the wrapper's pidfd, which becomes readable when the wrapper exits.
/// * `program` - the program's pidfd.
pub async fn kill_program_with_wrapper(
    wrapper: BorrowedFd<'_>,
    program: BorrowedFd<'_>,
) -> Infallible {
    // SAFETY: the `AsyncFd` lives in this function, so the borrowed descriptor stays open while
    // it's registered.
    match unsafe { AsyncFd::register_with_interest(wrapper, Interest::READABLE) } {
        Ok(wrapper) => match wrapper.readable().await {
            Ok(_) => match sys::pidfd_send_signal(program, libc::SIGKILL) {
                Ok(()) => tracing::info!("the wrapper exited, killed the program if it still ran"),
                // The program has exited already.
                Err(error) => tracing::debug!(%error, "the wrapper exited after the program"),
            },
            Err(error) => tracing::warn!(%error, "failed to poll the wrapper's pidfd"),
        },
        Err(error) => {
            tracing::warn!(error = %error.into_parts().1, "failed to register the wrapper's pidfd");
        }
    }

    std::future::pending().await
}

/// Returns the pids of the supervisor's children.
///
/// The kernel lists the children of each thread in the thread's own `children` file, which a
/// kernel without `CONFIG_PROC_CHILDREN` lacks, so the call fails then, rather than reporting no
/// children: the supervisor would exit while the program's daemons still run. The probe checks
/// for the file, see [`mod@crate::probe`]. The main thread lives as long as the supervisor, but
/// another thread may exit while the call reads the list, and take its file along, so a missing
/// file of such a thread only means that the thread is gone. Its children then belong to another
/// thread.
///
/// The files are read here rather than with procfs's `Task::children`, because procfs's list of
/// the threads skips a thread whose directory it fails to open, for example with `EMFILE`, which
/// would turn a failure into a list without that thread's children.
pub fn children() -> io::Result<Vec<libc::pid_t>> {
    let main_thread = std::process::id().to_string();
    let mut children = Vec::new();
    for task in fs::read_dir("/proc/self/task")? {
        let task = task?;
        let list = match fs::read_to_string(task.path().join("children")) {
            Ok(list) => list,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && task.file_name() != *main_thread =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        children.extend(
            list.split_whitespace()
                .filter_map(|child| child.parse::<libc::pid_t>().ok()),
        );
    }

    Ok(children)
}

/// Terminates all the program's processes: sends them `SIGTERM`, and `SIGKILL` 2 seconds later,
/// as the `LD_PRELOAD` layer does when it loses the intproxy. Never returns: the caller stops
/// polling it once none of the processes is left.
///
/// It signals only the supervisor's children, whose pids can't belong to another process before
/// the supervisor reaps them, which it doesn't do in the middle of a round. The deeper descendants
/// become the supervisor's children, because it's a subreaper, as soon as their parents die, and
/// get the signal in the next round. Signalling them while they still have another parent could
/// hit another process, which got the pid of one that the parent had reaped meanwhile.
pub async fn terminate() -> Infallible {
    let mut termination = Termination::new();
    loop {
        if let Err(error) = termination.signal_children() {
            tracing::warn!(%error, "failed to list the program's processes to terminate them");
        }
        tokio::time::sleep(TERMINATE_INTERVAL).await;
    }
}

/// Terminates all the program's processes like [`terminate`], for a supervisor that failed and
/// can no longer learn when they're gone. Returns once none of them is left, see
/// [`Termination::signal_children`]. The supervisor then exits, and `init`, or the supervisor's
/// own subreaper, reaps the dead processes.
///
/// When a round fails to list the children, for example with `EMFILE`, the supervisor lists them
/// again in the next round, rather than ending the termination as if none were left. It gives up
/// 10 seconds after the grace period, and exits even though a process that never dies, like one in
/// an uninterruptible sleep, or one that it can't list, may be left.
pub async fn terminate_before_exit() {
    /// How long after the grace period the supervisor gives up.
    const GIVE_UP_AFTER: Duration = Duration::from_secs(10);

    let mut termination = Termination::new();
    let give_up_at = termination.kill_at + GIVE_UP_AFTER;
    loop {
        match termination.signal_children() {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "failed to list the program's processes to terminate them");
            }
        }
        if tokio::time::Instant::now() >= give_up_at {
            tracing::error!("gave up terminating the program, some of its processes may be left");
            return;
        }
        tokio::time::sleep(TERMINATE_INTERVAL).await;
    }
}

/// How often [`terminate`] and [`terminate_before_exit`] signal the supervisor's new children.
const TERMINATE_INTERVAL: Duration = Duration::from_millis(100);

/// The state of [`terminate`] and [`terminate_before_exit`] between their rounds.
struct Termination {
    /// When the grace period between `SIGTERM` and `SIGKILL` ends.
    kill_at: tokio::time::Instant,

    /// The children that got `SIGTERM`.
    terminated: HashSet<libc::pid_t>,
}

impl Termination {
    fn new() -> Self {
        /// How long the program's processes get between `SIGTERM` and `SIGKILL`.
        const TERMINATE_GRACE: Duration = Duration::from_secs(2);

        Self {
            kill_at: tokio::time::Instant::now() + TERMINATE_GRACE,
            terminated: HashSet::new(),
        }
    }

    /// Signals the supervisor's children that are still alive: sends `SIGTERM` to each new child
    /// during the grace period, and `SIGKILL` to every child after it. Returns whether none of
    /// the program's processes is left.
    ///
    /// None is left when every child has exited, and is a zombie that the supervisor hasn't
    /// reaped. The kernel gives a dying process's children to the subreaper before the process
    /// becomes a zombie. So once every child of the first list is a zombie, a second list holds
    /// every process that their deaths gave to the supervisor, and none is left when the second
    /// list holds no other child.
    fn signal_children(&mut self) -> io::Result<bool> {
        let kill_now = tokio::time::Instant::now() >= self.kill_at;
        let listed = children()?;

        let mut alive = false;
        for &pid in &listed {
            if has_exited(pid) {
                continue;
            }
            alive = true;

            let signal = if kill_now {
                Signal::SIGKILL
            } else if self.terminated.insert(pid) {
                Signal::SIGTERM
            } else {
                continue;
            };
            if let Err(error) = kill(Pid::from_raw(pid), signal) {
                tracing::debug!(pid, %signal, %error, "failed to signal");
            }
        }
        if alive {
            return Ok(false);
        }

        Ok(children()?.iter().all(|pid| listed.contains(pid)))
    }
}

/// Whether the supervisor's child `pid` has exited, reaped or not.
fn has_exited(pid: libc::pid_t) -> bool {
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return false;
    };
    // A wait with `WNOHANG` never sleeps, so a signal can't interrupt it.
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match waitid(WaitId::Pid(pid), options) {
        Ok(status) => status.is_some(),
        // Somebody reaped it.
        Err(rustix::io::Errno::CHILD) => true,
        Err(_) => false,
    }
}
