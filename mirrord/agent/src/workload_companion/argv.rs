//! The application's command line, which the workload companion serves as
//! [`APP_ARGV_ENV`](mirrord_remote_layer_protocol::APP_ARGV_ENV), so that a developer can start a
//! local process with the task's own arguments.
//!
//! The arguments can carry secrets, so nothing here logs them.

use std::io;

use mirrord_remote_layer_protocol::{APP_ARGV_MAX_LEN, APP_PID_ENV};

/// Why the companion serves no command line. The message is served to clients as
/// [`APP_ARGV_ERROR_ENV`](mirrord_remote_layer_protocol::APP_ARGV_ERROR_ENV), so it never quotes
/// the arguments.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ArgvUnavailable {
    #[error("the companion was started without a valid application PID in {APP_PID_ENV}")]
    NoPid,
    #[error("the companion can't read the application's command line from /proc/{pid}/cmdline")]
    Unreadable {
        pid: u32,
        #[source]
        error: io::Error,
    },
    #[error("the application's command line is empty, as it is for a process that has exited")]
    Empty,
    #[error(
        "the application's command line is {len} bytes as JSON, longer than the \
         {APP_ARGV_MAX_LEN} bytes the companion serves"
    )]
    TooLong { len: usize },
}

/// The command line of the application whose PID the bootstrap set in [`APP_PID_ENV`], as a JSON
/// array of strings, with bytes that aren't UTF-8 replaced.
///
/// # Errors
///
/// [`ArgvUnavailable`] when the PID is missing or invalid, when the command line can't be read or
/// is empty, or when the JSON is longer than [`APP_ARGV_MAX_LEN`].
pub(crate) async fn application_argv() -> Result<String, ArgvUnavailable> {
    let pid = std::env::var(APP_PID_ENV)
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok())
        .ok_or(ArgvUnavailable::NoPid)?;

    let cmdline = tokio::fs::read(format!("/proc/{pid}/cmdline"))
        .await
        .map_err(|error| ArgvUnavailable::Unreadable { pid, error })?;
    if cmdline.is_empty() {
        return Err(ArgvUnavailable::Empty);
    }

    // Each argument ends with a NUL. A process that rewrote its command line may have dropped
    // the last one.
    let cmdline = cmdline.strip_suffix(&[0]).unwrap_or(&cmdline);
    let argv = cmdline
        .split(|byte| *byte == 0)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>();

    // serde_json fails only on maps with keys that aren't strings, and on failing `Serialize`
    // impls, neither of which a list of strings has.
    let argv = serde_json::to_string(&argv).expect("a list of strings serializes to JSON");
    if argv.len() > APP_ARGV_MAX_LEN {
        return Err(ArgvUnavailable::TooLong { len: argv.len() });
    }

    Ok(argv)
}
