//! Keeps the adapter and the runtime it started stopping together.
//!
//! The developer, an IDE or `mirrord up` stops the process it started, which is the adapter. Dying
//! from the signal would leave the runtime running with no Runtime API to poll, so the adapter
//! passes the signal on, and exits when the runtime does.

use std::{
    io::{self, IsTerminal},
    process::ExitStatus,
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use tokio::{process::Child, signal::unix::SignalKind};

pub(super) struct Signals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

impl Signals {
    pub(super) fn listen() -> io::Result<Self> {
        Ok(Self {
            terminate: tokio::signal::unix::signal(SignalKind::terminate())?,
            interrupt: tokio::signal::unix::signal(SignalKind::interrupt())?,
            hangup: tokio::signal::unix::signal(SignalKind::hangup())?,
        })
    }

    pub(super) async fn forward_until_exit(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        // A terminal sends these two to its whole foreground process group, so the runtime has
        // already got them. A second interrupt would cut short the shutdown that the first began.
        let from_terminal = io::stdin().is_terminal();

        loop {
            let signal = tokio::select! {
                status = child.wait() => return status,
                Some(()) = self.terminate.recv() => Signal::SIGTERM,
                Some(()) = self.interrupt.recv() => Signal::SIGINT,
                Some(()) = self.hangup.recv() => Signal::SIGHUP,
            };
            if from_terminal && signal != Signal::SIGTERM {
                continue;
            }

            if let Some(pid) = child.id().and_then(|pid| pid.try_into().ok())
                && let Err(error) = kill(Pid::from_raw(pid), signal)
            {
                tracing::debug!(%error, %signal, "Failed to pass a signal on to the local runtime");
            }
        }
    }
}
