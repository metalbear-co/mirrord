//! The CLI's side of the seccomp layer, `mirrord_layer_linux`: the arguments and the environment
//! with which the CLI runs a program under the layer, the probe that checks that this machine can
//! run the layer, and the errors of running a program under the layer. `mirrord layer-linux` runs
//! the layer's roles, see `mirrord_layer_linux::Role`.

use std::{ffi::OsString, io, os::fd::RawFd, path::Path, process::ExitStatus};

use miette::Diagnostic;
use mirrord_command::resolve_command;
use mirrord_progress::Progress;
use thiserror::Error;

use crate::{error::GENERAL_HELP, process_env::ProcessEnv};

/// The arguments with which this executable runs a program under the seccomp layer, as its
/// wrapper.
///
/// * `executable` - the path of the program's executable, or [`None`] to look `argv[0]` up in
///   `PATH`.
/// * `exec_errno_fd` - the number of the descriptor of `ci start`'s pipe that tells whether the
///   program is executed, see `mirrord_layer_linux::Role::Wrapper`.
/// * `argv` - the program's arguments, starting with the `argv[0]` that the program gets.
pub(crate) fn wrapper_args<A: Into<OsString>>(
    executable: Option<&Path>,
    exec_errno_fd: Option<RawFd>,
    argv: impl IntoIterator<Item = A>,
) -> impl Iterator<Item = OsString> {
    let executable = executable
        .into_iter()
        .flat_map(|executable| [OsString::from("--executable"), executable.into()]);
    let exec_errno_fd = exec_errno_fd
        .into_iter()
        .flat_map(|fd| [OsString::from("--exec-errno-fd"), fd.to_string().into()]);

    ["layer-linux", "wrapper"]
        .into_iter()
        .map(OsString::from)
        .chain(executable)
        .chain(exec_errno_fd)
        .chain([OsString::from("--")])
        .chain(argv.into_iter().map(Into::into))
}

/// Renames, in `env`, the variables that the dynamic loader reads, see
/// `mirrord_layer_linux::hidden_loader_variable`. `env` is the environment of the wrapper, which is
/// this executable, so the dynamic loader would apply the variables to the wrapper otherwise.
pub(crate) fn hide_loader_variables(env: ProcessEnv) -> ProcessEnv {
    env.into_iter()
        .map(|(name, value)| {
            let name = mirrord_layer_linux::hidden_loader_variable(&name).unwrap_or(name);
            (name, value)
        })
        .collect()
}

/// Checks that this machine can run programs under the seccomp layer, and reports the check in a
/// subtask of `progress`.
///
/// The check runs `mirrord layer-linux probe` (`mirrord_layer_linux::Role::Probe`) in a process of
/// its own, because the probe changes the disposition of `SIGCHLD` for the whole process while
/// it waits for its child.
pub(crate) fn probe<P: Progress>(progress: &P) -> Result<(), SeccompLayerError> {
    let mut sub_progress =
        progress.subtask("checking that this machine supports the seccomp layer");

    // With `SIGCHLD` ignored, which this process can inherit, the kernel would reap the probe
    // itself, and `output` would fail with `ECHILD`. The guard lives until `output` has reaped the
    // probe, and then restores the disposition, which the program inherits.
    let result = mirrord_layer_linux::default_sigchld()
        .map_err(io::Error::from)
        .and_then(|_default_sigchld| {
            resolve_command(std::env::current_exe()?)
                .args(["layer-linux", "probe"])
                .output()
        })
        .map_err(ProbeError::Spawn)
        .and_then(|output| {
            if output.status.success() {
                return Ok(());
            }

            match String::from_utf8_lossy(&output.stderr).trim() {
                "" => Err(ProbeError::Silent(output.status)),
                reason => Err(ProbeError::Reported(reason.to_owned())),
            }
        });

    match result {
        Ok(()) => {
            sub_progress.success(Some("this machine supports the seccomp layer"));
            Ok(())
        }
        Err(error) => {
            sub_progress.failure(None);
            Err(error.into())
        }
    }
}

/// An error of running the program under the seccomp layer.
#[derive(Debug, Error, Diagnostic)]
pub(crate) enum SeccompLayerError {
    #[error("This machine can't run programs under the seccomp layer")]
    #[diagnostic(help(
        "Turn off `experimental.seccomp_layer` to run the program under the `LD_PRELOAD` layer instead.{GENERAL_HELP}"
    ))]
    Unsupported(#[from] ProbeError),

    #[error(
        "Failed to execute the binary: execve failed with {}",
        nix::errno::Errno::E2BIG
    )]
    #[diagnostic(help(
        "This can happen when the environment of the target is too large to load locally through execve arguments. The seccomp layer gives the program the remote environment through execve, even with `feature.env.load_from_process`, so leave out the remote variables that the program doesn't need with `feature.env.include` or `feature.env.exclude`.{GENERAL_HELP}"
    ))]
    ExecveE2Big,

    #[error("mirrord can't hold `{0}` for a debugger under the seccomp layer")]
    #[diagnostic(help(
        "The `LD_PRELOAD` layer holds the program for the debugger. Turn off `experimental.seccomp_layer` to debug the program.{GENERAL_HELP}"
    ))]
    DebugHold(String),
}

/// The reason why this machine can't run programs under the seccomp layer, from
/// `mirrord layer-linux probe`.
#[derive(Debug, Error)]
pub(crate) enum ProbeError {
    /// This process couldn't run `mirrord layer-linux probe`.
    #[error("failed to run the probe")]
    Spawn(#[source] io::Error),

    /// `mirrord layer-linux probe` failed and printed why, and what the machine usually lacks.
    #[error("{0}")]
    Reported(String),

    /// `mirrord layer-linux probe` failed without printing why, for example because the `SIGSYS`
    /// of a seccomp filter killed it.
    #[error("the probe printed nothing and ended with {0}")]
    Silent(ExitStatus),
}
