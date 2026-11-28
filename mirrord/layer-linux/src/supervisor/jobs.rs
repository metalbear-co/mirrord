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

use std::{convert::Infallible, os::fd::BorrowedFd};

use tokio::io::{Interest, unix::AsyncFd};

use crate::sys;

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
