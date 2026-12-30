use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use miette::Diagnostic;
use mirrord_auth::error::ApiKeyError;
use thiserror::Error;

#[cfg(not(target_os = "windows"))]
use crate::ci::stop::StopTarget;

#[derive(Error, Debug, Diagnostic)]
pub(crate) enum CiError {
    #[error("File operation failed: {0}!")]
    IO(#[from] std::io::Error),

    /// A file operation on the state of a CI session failed. A session's directory holds several
    /// files (the lock file, the state file, and the temporary state file), so the error names the
    /// operation and the path that it failed on.
    #[error("failed to {operation} {}: {source}", path.display())]
    SessionFile {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },

    #[error("`MIRRORD_CI_API_KEY` does not contain a valid mirrord CI API key.")]
    #[diagnostic(help(
        "mirrord uses the key in this variable to sign in to the operator, but it could not decode \
         the value. The value may be empty, because the secret is missing in your CI or not \
         available to this job, or it may be cut off, a placeholder, or another kind of key. Check \
         the secret in your CI first. If you have no key, generate one with `mirrord ci api-key` \
         and set it as `MIRRORD_CI_API_KEY` on the Enterprise plan, or unset the variable on the \
         Free and Team plans, which need no key."
    ))]
    InvalidCiApiKey(#[source] ApiKeyError),

    #[cfg_attr(windows, allow(unused))]
    #[error("Failed to execute binary `{0}` with args {1:?}")]
    BinaryExecuteFailed(String, Vec<String>),

    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),

    #[error("another mirrord process held the mirrord ci session's lock for more than {timeout:?}")]
    #[diagnostic(help(
        "A `mirrord ci stop` in another CI job on this runner was most likely stopping this \
         session. Run this CI job again once that stop is done."
    ))]
    SessionLocked { timeout: Duration },

    /// Lists each process, process group, and container that `mirrord ci stop` could not stop,
    /// and each session whose lock or state it could not open, read, write, or remove, with the
    /// reason. The stop prints no other report of these failures, so the user needs the pids and
    /// container ids here to find what is still running.
    #[cfg(not(target_os = "windows"))]
    #[error(
        "`mirrord ci stop` failed on these:{}",
        .failures
            .iter()
            .map(|(target, error)| format!("\n- {target}: {error}"))
            .collect::<String>()
    )]
    #[diagnostic(help("Fix the reasons above, then run `mirrord ci stop` again to retry them."))]
    TargetsNotStopped {
        failures: Vec<(StopTarget, CiError)>,
    },

    #[error("`MIRRORD_CI_API_KEY` is required to start a mirrord CI session, and it is not set.")]
    #[diagnostic(help(
        "`mirrord ci start`, `mirrord ci container`, and `mirrord exec` on a CI runner start a \
         mirrord CI session. On the Enterprise plan, the operator identifies these sessions by a \
         CI API key, so that each CI runner doesn't register as a new user and take up a seat. \
         Generate a key with `mirrord ci api-key`, and set it as `MIRRORD_CI_API_KEY` in your CI."
    ))]
    MissingCiApiKey,

    #[error(
        "mirrord operator {operator_version} is too old to start a mirrord CI session without a CI \
         API key."
    )]
    #[diagnostic(help(
        "`mirrord ci start`, `mirrord ci container`, and `mirrord exec` on a CI runner start a \
         mirrord CI session. Newer operators can start such a session without a key on the Free \
         and Team plans, so upgrade the operator if you are on one of them. The Enterprise plan \
         always requires a key: generate one with `mirrord ci api-key`, and set it as \
         `MIRRORD_CI_API_KEY` in your CI."
    ))]
    OperatorTooOldForKeylessCi { operator_version: String },

    #[cfg(not(target_os = "windows"))]
    #[error("`mirrord ci` failed to execute command with `{0}`!")]
    #[diagnostic(help(
        "`mirrord ci` failed to execute an internal command for this operation, please report it to us."
    ))]
    NixErrno(#[from] nix::errno::Errno),

    #[cfg(not(target_os = "windows"))]
    #[error("`mirrord ci container` runtime command `{command}` failed with {message}")]
    ContainerRuntimeCommand { command: String, message: String },
}

impl CiError {
    /// Turns the [`io::Error`] of `operation` on `path` into [`CiError::SessionFile`], for use in
    /// `map_err`.
    pub(crate) fn session_file(
        operation: &'static str,
        path: &Path,
    ) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_owned();
        move |source| Self::SessionFile {
            operation,
            path,
            source,
        }
    }
}
