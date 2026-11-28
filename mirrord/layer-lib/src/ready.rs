//! The `Ready!` line of `mirrord exec`, which `exec` leaves to the layer to print (see
//! [`MIRRORD_LAYER_READY`]).

use std::{ffi::OsStr, ops::Not};

use mirrord_config::MIRRORD_LAYER_READY;
use mirrord_progress::{
    LineMode, finished_task_line,
    messages::{EXEC_RUNNING_TASK, SESSION_READY_MESSAGE},
};

/// A request in [`MIRRORD_LAYER_READY`] to print `Ready!`.
#[derive(Debug, Clone, Copy)]
pub struct ReadyRequest {
    /// The progress mode in which `exec` would have printed `Ready!`.
    mode: LineMode,

    /// The pid of the only process that prints it.
    ///
    /// `mirrord exec` sets the pid to its own, then replaces itself with the program through
    /// `execve`, which keeps the pid. So the pid names the program.
    pid: u32,
}

impl ReadyRequest {
    /// Parses `request`, the value of [`MIRRORD_LAYER_READY`], and returns the request if it names
    /// this process. A process that inherited the variable, under another pid, gets [`None`].
    pub fn for_this_process(request: &OsStr) -> Option<Self> {
        let pid = std::process::id();
        match Self::parse(request) {
            Some(parsed) if parsed.pid == pid => Some(parsed),
            Some(parsed) => {
                tracing::debug!(
                    bound_to = parsed.pid,
                    pid,
                    "Ready! is bound to another process"
                );
                None
            }
            None => {
                tracing::warn!(?request, "ignoring a malformed {MIRRORD_LAYER_READY}");
                None
            }
        }
    }

    /// Parses the value `<mode>:<pid>` of [`MIRRORD_LAYER_READY`], or returns [`None`] for any
    /// other value.
    ///
    /// The mode is one of the modes that machines read. In a terminal's `std` mode, `exec` prints
    /// `Ready!` in its own spinner tree before `execve`, and never asks the layer.
    fn parse(request: &OsStr) -> Option<Self> {
        let (mode, pid) = request.to_str()?.split_once(':')?;
        let mode = LineMode::from_name(mode)?;
        // Digits only: `u32::from_str` also takes a leading `+`.
        if pid.is_empty() || pid.bytes().all(|byte| byte.is_ascii_digit()).not() {
            return None;
        }
        Some(Self {
            mode,
            pid: pid.parse().ok()?,
        })
    }

    /// The `Ready!` line, newline included, as `exec`'s progress would have printed it.
    pub fn line(&self) -> String {
        finished_task_line(self.mode, EXEC_RUNNING_TASK, SESSION_READY_MESSAGE)
    }
}
