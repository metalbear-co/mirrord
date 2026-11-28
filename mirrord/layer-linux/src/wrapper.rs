//! The wrapper role: what the user runs in place of the program.
//!
//! The wrapper executes the supervisor as its child, with the same executable, and exits with the
//! supervisor's exit code, which is the program's.

use std::{
    ffi::OsString,
    io,
    os::unix::process::{CommandExt, ExitStatusExt},
};

use anyhow::Context;
use mirrord_command::resolve_command;

use crate::sys;

/// Runs the wrapper, and exits with the program's exit status.
///
/// * `prefix` - the arguments before the role's name with which this executable runs a role, see
///   [`crate::Role::run`].
/// * `command` - the program and its arguments.
pub fn main(prefix: &[&str], command: Vec<OsString>) -> ! {
    mirrord_layer_lib::logging::init_tracing();

    let code = match run(prefix, command) {
        Ok(code) => code,
        Err(error) => {
            tracing::error!(
                error = error.as_ref() as &dyn std::error::Error,
                "wrapper failed"
            );
            eprintln!("mirrord: the seccomp layer's wrapper failed: {error:#}");
            1
        }
    };

    std::process::exit(code)
}

fn run(prefix: &[&str], command: Vec<OsString>) -> anyhow::Result<i32> {
    tracing::info!(?command, "wrapper starting");

    let sigpipe = sys::original_sigpipe();
    // The supervisor is the same executable as the wrapper.
    let mut supervisor = resolve_command(std::env::current_exe()?);
    supervisor
        .args(prefix)
        .args(["supervisor", "--"])
        .args(command);

    // SAFETY: the hook only makes an async-signal-safe call.
    unsafe {
        // `Command` sets `SIGPIPE` to `SIG_DFL` in the child, and the supervisor must know the
        // disposition that the user's program should start with.
        supervisor.pre_exec(move || {
            if libc::signal(libc::SIGPIPE, sigpipe) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let status = supervisor
        .status()
        .context("failed to run the supervisor")?;
    tracing::info!(%status, "supervisor exited");

    Ok(match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(signal)) => 128 + signal,
        (None, None) => 1,
    })
}
