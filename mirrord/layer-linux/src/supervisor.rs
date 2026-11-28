//! The supervisor role: forks the program under the seccomp filter, handles its notifications, and
//! reports its state to the wrapper.
//!
//! The order of the startup matters:
//!
//! 1. The supervisor forks the program first, while it still has a single thread. The forked child
//!    installs the filter and waits, see [`Launch::fork`].
//! 2. The supervisor reports the start to the wrapper, which forwards the signals that it received
//!    meanwhile, see [`crate::wrapper`].
//! 3. The supervisor starts its runtime, which serves the notifications.
//! 4. Only then is the program executed.
//!
//! Every trapped syscall continues in the kernel.

use std::{
    ffi::OsString,
    os::fd::{AsFd, OwnedFd, RawFd},
    rc::Rc,
};

use anyhow::{Context, anyhow, bail};
use itertools::Itertools;
use nix::{
    errno::Errno,
    sys::signal::{SigHandler, Signal as NixSignal},
};
use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};

use self::{
    launch::{Launch, RealTimer, Restore},
    notify::{Listener, Response},
};
use crate::{
    status::{Answer, Status, SupervisorEnd},
    sys,
};

mod filter;
mod jobs;
pub(crate) mod launch;
mod notify;

/// The variable in which the wrapper hands the [`Handover`] over to the supervisor, as JSON.
pub(crate) const HANDOVER_ENV: &str = "MIRRORD_LAYER_LINUX_HANDOVER";

/// What the wrapper hands over to the supervisor, in [`HANDOVER_ENV`], see
/// [`crate::wrapper`]. The descriptors are inherited, and only the supervisor holds them.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Handover {
    /// The number of the descriptor of the status channel's supervisor end, see
    /// [`crate::status`].
    pub status: RawFd,

    /// The number of the descriptor of a pidfd of the wrapper, see [`jobs`].
    pub wrapper_pidfd: RawFd,

    /// The wrapper's process group, which the program joins.
    pub pgid: libc::pid_t,

    /// The wrapper's `ITIMER_REAL`, when it was armed, see [`launch::RealTimer`].
    pub real_timer: Option<RealTimer>,
}

/// What the supervisor takes from the [`Handover`], other than the status channel, which outlives
/// the rest, see [`Self::take`].
struct FromWrapper {
    /// The wrapper's process group, see [`Handover::pgid`].
    pgid: libc::pid_t,

    /// A pidfd of the wrapper, see [`Handover::wrapper_pidfd`].
    wrapper: OwnedFd,

    /// The wrapper's `ITIMER_REAL`, see [`Handover::real_timer`].
    real_timer: Option<RealTimer>,
}

impl FromWrapper {
    /// Takes the [`Handover`] out of the environment, which the program inherits, and takes the
    /// descriptors that it names. Also returns the supervisor's end of the status channel.
    ///
    /// # Safety
    ///
    /// The process must have a single thread, because this changes the environment.
    unsafe fn take() -> anyhow::Result<(SupervisorEnd, Self)> {
        let handover = std::env::var(HANDOVER_ENV).map_err(|_| {
            anyhow!("{HANDOVER_ENV} is missing, the supervisor must be started by the wrapper")
        })?;
        let handover: Handover =
            serde_json::from_str(&handover).with_context(|| format!("invalid {HANDOVER_ENV}"))?;
        let take = |fd, name| {
            // SAFETY: the wrapper passed the descriptors of the handover to the supervisor alone.
            unsafe { sys::take_inherited_fd(fd) }
                .with_context(|| format!("failed to take the descriptor of the {name}"))
        };
        let status = take(handover.status, "status channel")?;
        let wrapper = take(handover.wrapper_pidfd, "wrapper's pidfd")?;

        // SAFETY: the caller guarantees that no other thread reads the environment.
        unsafe { std::env::remove_var(HANDOVER_ENV) };

        let from_wrapper = Self {
            pgid: handover.pgid,
            wrapper,
            real_timer: handover.real_timer,
        };

        Ok((status.into(), from_wrapper))
    }
}

/// Runs the supervisor. Exits with 0 once the program exits, because the wrapper gets the program's
/// exit status from the status channel.
///
/// `command` is the program and its arguments.
pub fn main(command: Vec<OsString>) -> ! {
    // This must come before the supervisor changes any attribute. It opens nothing, so it can come
    // before `prepare`, but its failure is reported through the status channel, which `prepare`
    // takes.
    let restore = Restore::record();

    let code = match prepare() {
        Ok((status, from_wrapper)) => {
            // The console logger starts a thread, which can only start once `Launch::fork` has
            // forked the program, see `run`.
            mirrord_layer_lib::logging::init_tracing_sinks();
            let status = Rc::new(status);

            // SAFETY: the CLI runs the roles before it starts any thread, and the supervisor has
            // started no thread since.
            match restore
                .and_then(|restore| unsafe { run(&command, from_wrapper, &status, &restore) })
            {
                Ok(()) => 0,
                Err(error) => {
                    tracing::error!(
                        error = error.as_ref() as &dyn std::error::Error,
                        "supervisor failed"
                    );
                    status.report_to_user(&format!(
                        "the seccomp layer's supervisor failed: {error:#}"
                    ));
                    1
                }
            }
        }
        // Without the status channel, the supervisor can only report to its stderr.
        Err(error) => {
            eprintln!("mirrord: the seccomp layer's supervisor failed: {error:#}");
            1
        }
    };

    std::process::exit(code)
}

/// Sets up the supervisor's process, and takes the status channel and the rest of what the wrapper
/// passed, see [`FromWrapper::take`].
fn prepare() -> anyhow::Result<(SupervisorEnd, FromWrapper)> {
    // This must come before the supervisor opens anything, because it replaces its stdio
    // descriptors later.
    sys::ensure_stdio_open().context("failed to open /dev/null in place of the closed stdio")?;

    // `SIGTTIN` and `SIGTTOU` would stop the supervisor when it writes to the terminal from the
    // background with `stty tostop`, as it does when it prints an error before it detaches from its
    // stdio. The stopped supervisor would then hold the program's trapped syscalls.
    for signal in [NixSignal::SIGTTIN, NixSignal::SIGTTOU] {
        // SAFETY: `SIG_IGN` runs no code in the supervisor.
        unsafe { nix::sys::signal::signal(signal, SigHandler::SigIgn) }
            .with_context(|| format!("failed to ignore {signal}"))?;
    }
    // The supervisor may inherit an ignored `SIGCHLD`. The kernel would then reap the
    // supervisor's children itself, and the supervisor would never learn the program's exit
    // status.
    // SAFETY: `SIG_DFL` runs no code in the supervisor.
    unsafe { nix::sys::signal::signal(NixSignal::SIGCHLD, SigHandler::SigDfl) }
        .context("failed to set SIGCHLD to its default action")?;

    // SAFETY: the CLI runs the roles before it starts any thread.
    unsafe { FromWrapper::take() }
}

/// Forks the program, and serves it until it exits.
///
/// * `status` - the supervisor's end of the status channel.
///
/// # Safety
///
/// The process must have a single thread, see [`Launch::fork`]. The supervisor starts its threads
/// once the program is forked.
unsafe fn run(
    command: &[OsString],
    from_wrapper: FromWrapper,
    status: &Rc<SupervisorEnd>,
    restore: &Restore,
) -> anyhow::Result<()> {
    let pgid = from_wrapper.pgid;
    let inherited_fds = sys::inherited_fds().collect_vec();
    tracing::info!(?command, pgid, ?inherited_fds, "supervisor starting");

    // SAFETY: the caller guarantees it.
    let (launched, starter, listener) = match unsafe {
        Launch::fork(command, restore, from_wrapper.real_timer)
    }? {
        Launch::Ready {
            launched,
            starter,
            listener,
        } => (launched, starter, listener),
        Launch::Died { wstatus } if libc::WIFSIGNALED(wstatus) => {
            let exit = Status::Signaled {
                signal: libc::WTERMSIG(wstatus),
            };
            tracing::info!(?exit, "the program was killed before it was executed");
            return Ok(status.send(&exit, None)?);
        }
        Launch::Died { wstatus } => {
            bail!("the program failed to install the seccomp filter (wait status {wstatus:#x})");
        }
    };

    // The program joins the job before the wrapper learns that it started, because from then on
    // the wrapper leaves the terminal's signals to the program, which only gets them as a member
    // of the job.
    launched.join_job(pgid).context(
        "failed to move the program into the wrapper's process group, and the supervisor into a \
         session of its own",
    )?;
    mirrord_layer_lib::logging::init_console_logger();
    tracing::info!(
        pid = launched.pid,
        "the program is forked, and its filter is installed"
    );

    for fd in inherited_fds {
        let _ = nix::unistd::close(fd);
    }
    // Only the program needs the supervisor's stdio. The supervisor may outlive the wrapper, with
    // daemons, and must not keep, for example, the reading end of `$(mirrord ...)` waiting.
    sys::replace_with_null(&[libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO])
        .context("failed to detach from the stdio")?;

    status
        .send(
            &Status::Started { pid: launched.pid },
            Some(launched.pidfd.as_fd()),
        )
        .context("failed to report the program's start to the wrapper")?;
    // The signals that the wrapper forwards meanwhile must reach the program before it's executed,
    // see `crate::wrapper`.
    status
        .recv_answer(Answer::Forwarded)
        .context("failed to wait for the wrapper's answer")?;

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
                let exit = if libc::WIFEXITED(wstatus) {
                    Status::Exited {
                        code: libc::WEXITSTATUS(wstatus),
                    }
                } else {
                    Status::Signaled {
                        signal: libc::WTERMSIG(wstatus),
                    }
                };
                tracing::info!(pid, ?exit, "the program exited");
                return Ok(status.send(&exit, None)?);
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
