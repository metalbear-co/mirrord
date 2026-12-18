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

    #[error(transparent)]
    Store(SessionStoreError),

    #[error(transparent)]
    CiApiKey(#[from] ApiKeyError),

    #[error("The environment variable {0} contains an invalid character!")]
    #[diagnostic(help(
        "`mirrord ci start` and `mirrord ci container` use `{0}` for CI credentials; \
         it is optional with supporting Free or Teams operators. CI retains the license tier's \
         features, including with a supplied key. For Free and Teams CI, the operator caps each \
         target-routing loader at one ready pod per participating cluster. Terminating pods may \
         drain while replacements attach. Enterprise and legacy installations require a key from \
         `mirrord ci api-key`. Without the operator, leave it unset. \
         Local `mirrord ci stop` requires no API key."
    ))]
    EnvVar(&'static str, std::env::VarError),

    #[cfg_attr(windows, allow(unused))]
    #[error("Failed to execute binary `{0}` with args {1:?}")]
    BinaryExecuteFailed(String, Vec<String>),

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

    #[error(
        "`MIRRORD_CI_API_KEY` is required for operator-backed `mirrord ci start` and `mirrord ci container` when the operator does not advertise keyless CI."
    )]
    #[diagnostic(help(
        "Supporting Free or Teams operators advertise keyless CI and use automatic ordinary \
         credentials without a CI key. CI retains the license tier's features, including with a \
         supplied key. For Free and Teams CI, the operator caps each target-routing loader at one \
         ready pod per participating cluster. Terminating pods may drain while replacements \
         attach. Enterprise and legacy installations require this environment variable to contain \
         a key from `mirrord ci api-key`. \
         Without the operator, no CI API key is required. Local `mirrord ci stop` requires no API key."
    ))]
    MissingCiApiKey,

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

impl From<SessionStoreError> for CiError {
    fn from(error: SessionStoreError) -> Self {
        match error {
            SessionStoreError::SessionLocked { timeout } => Self::SessionLocked { timeout },
            other => Self::Store(other),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum SessionStoreError {
    /// A file operation on the state of a session failed. A session's directory holds several
    /// files (the lock file, the state file, and the temporary state file), so the error names the
    /// operation and the path that it failed on.
    #[error("failed to {operation} {}: {source}", path.display())]
    SessionFile {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },

    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),

    #[error("another mirrord process held the session's lock for more than {timeout:?}")]
    SessionLocked { timeout: Duration },
}

impl SessionStoreError {
    /// Turns the [`io::Error`] of `operation` on `path` into [`SessionStoreError::SessionFile`], for use in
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_ci_api_key_guides_start_and_container() {
        let error = CiError::MissingCiApiKey;
        let message = error.to_string();
        assert!(message.contains("operator-backed"));
        assert!(message.contains("mirrord ci start"));
        assert!(message.contains("mirrord ci container"));
        assert!(message.contains("does not advertise keyless CI"));

        let help = error.help().unwrap().to_string();
        assert!(help.contains("mirrord ci api-key"));
        assert!(help.contains("Supporting Free or Teams operators"));
        assert!(help.contains("advertise keyless CI"));
        assert!(help.contains("CI retains the license tier's features"));
        assert!(
            help.contains("each target-routing loader at one ready pod per participating cluster")
        );
        assert!(help.contains("Terminating pods may drain while replacements attach"));
        assert!(help.contains("including with a supplied key"));
        assert!(help.contains("Without the operator, no CI API key is required"));
        assert!(help.contains("mirrord ci stop` requires no API key"));
    }
}
