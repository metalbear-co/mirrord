//! The supervisor role: forks the program under the seccomp filter, and handles its notifications.
//!
//! The order of the startup matters:
//!
//! 1. The supervisor forks the program first, while it still has a single thread. The forked child
//!    installs the filter and waits, see [`Launch::fork`].
//! 2. The supervisor starts its runtime, which serves the notifications.
//! 3. Only then is the program executed.
//!
//! Every trapped syscall continues in the kernel.

use std::ffi::OsString;

use anyhow::{Context, bail};
use nix::errno::Errno;
use tokio::signal::unix::{SignalKind, signal};

use self::{
    launch::{Launch, Restore},
    notify::{Listener, Response},
};

mod filter;
mod jobs;
mod launch;
mod notify;

/// Runs the supervisor, and exits with the program's exit status, or with 128 plus the signal that
/// killed it, as a shell reports it.
///
/// `command` is the program and its arguments.
pub fn main(command: Vec<OsString>) -> ! {
    // Before the supervisor changes any attribute.
    let restore = Restore::record();

    // The console logger starts a thread, which can only start once `Launch::fork` has forked the
    // program, see `run`.
    mirrord_layer_lib::logging::init_tracing_sinks();

    // SAFETY: the CLI runs the roles before it starts any thread, and the supervisor has started
    // no thread since.
    let code = match restore.and_then(|restore| unsafe { run(&command, &restore) }) {
        Ok(code) => code,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "supervisor failed");
            eprintln!("mirrord: the seccomp layer's supervisor failed: {error:#}");
            1
        }
    };

    std::process::exit(code)
}

/// Runs the program, and returns its exit code.
///
/// # Safety
///
/// The process must have a single thread, see [`Launch::fork`]. The supervisor starts its threads
/// once the program is forked.
unsafe fn run(command: &[OsString], restore: &Restore) -> anyhow::Result<i32> {
    tracing::info!(?command, "supervisor starting");

    // SAFETY: the caller guarantees it.
    let (launched, starter, listener) = match unsafe { Launch::fork(command, restore) }? {
        Launch::Ready {
            launched,
            starter,
            listener,
        } => (launched, starter, listener),
        Launch::Died { wstatus } if libc::WIFSIGNALED(wstatus) => {
            tracing::info!(wstatus, "the program was killed before it was executed");
            return Ok(128 + libc::WTERMSIG(wstatus));
        }
        Launch::Died { wstatus } => {
            bail!("the program failed to install the seccomp filter (wait status {wstatus:#x})");
        }
    };
    mirrord_layer_lib::logging::init_console_logger();
    tracing::info!(
        pid = launched.pid,
        "the program is forked, and its filter is installed"
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the runtime")?;
    runtime.block_on(async {
        let listener =
            Listener::new(listener).context("failed to register the filter's listener")?;
        tokio::spawn(serve_notifications(listener));

        // Created before the program runs, so that no `SIGCHLD` is missed.
        let mut sigchld = signal(SignalKind::child()).context("failed to watch SIGCHLD")?;
        starter.start().context("failed to start the program")?;

        loop {
            let mut wstatus = 0;
            let pid =
                Errno::result(unsafe { libc::waitpid(launched.pid, &mut wstatus, libc::WNOHANG) })
                    .context("failed to wait for the program")?;
            if pid == launched.pid {
                tracing::info!(pid, wstatus, "the program exited");
                return Ok(if libc::WIFEXITED(wstatus) {
                    libc::WEXITSTATUS(wstatus)
                } else {
                    128 + libc::WTERMSIG(wstatus)
                });
            }

            sigchld.recv().await;
        }
    })
}

/// Receives the notifications, and lets the kernel execute every trapped syscall.
async fn serve_notifications(listener: Listener) {
    loop {
        match listener.recv().await {
            Ok(Some(notif)) => {
                tracing::trace!(tid = notif.tid, nr = notif.nr, args = ?notif.args, "trapped syscall");

                // Fails when the task was killed meanwhile, which needs no reply.
                if let Err(error) = listener.respond(notif.id, Response::Continue) {
                    tracing::debug!(tid = notif.tid, %error, "failed to reply to a notification");
                }
            }
            Ok(None) => {
                tracing::info!("no task uses the filter anymore");
                return;
            }
            Err(error) => {
                tracing::error!(%error, "failed to receive a seccomp notification");
                return;
            }
        }
    }
}
