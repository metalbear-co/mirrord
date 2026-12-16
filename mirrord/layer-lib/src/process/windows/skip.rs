//! Which programs a Windows launcher creates without loading the layer into them, from
//! `skip_processes`.
//!
//! The Unix layer is preloaded into every process and decides inside it whether to stay inert.
//! On Windows the launcher injects the layer, so it decides before injecting: a skipped program
//! runs without the layer, and so do the processes it creates, since there is no layer in it to
//! inject theirs.

use std::path::Path;

use mirrord_config::LayerConfig;

use super::environment::WindowsEnv;

/// The programs skipped when `skip_processes` is not set.
///
/// Chrome's sandbox rejects a module injected into its processes, so a Chrome started by the
/// program under mirrord (a test runner driving a browser, say) fails to start with the layer in
/// it.
pub const DEFAULT_SKIP_PROCESSES: &[&str] = &["chrome.exe"];

/// The `skip_processes` a child created with `environment` gets, read from the resolved
/// configuration in that environment, the same one the child's layer would read.
///
/// [`DEFAULT_SKIP_PROCESSES`] when the setting is unset, or when the environment carries no
/// configuration that can be read. An empty list, set explicitly, skips nothing.
pub fn skip_processes_for(environment: &WindowsEnv) -> Vec<String> {
    let configured = environment
        .get(LayerConfig::RESOLVED_CONFIG_ENV)
        .map(LayerConfig::decode)
        .transpose()
        .inspect_err(|error| {
            tracing::warn!(
                %error,
                "the child's resolved configuration could not be read, so it gets the default skip_processes"
            )
        })
        .ok()
        .flatten()
        .and_then(|config| config.skip_processes);

    match configured {
        Some(configured) => configured.to_vec(),
        None => DEFAULT_SKIP_PROCESSES
            .iter()
            .map(ToString::to_string)
            .collect(),
    }
}

/// Whether the program whose image is `image_name` (e.g. `chrome.exe`) is one of
/// `skip_processes`.
///
/// Windows file names are case-insensitive, so the match is too. An entry may name the image
/// with or without its extension: `chrome` and `chrome.exe` both skip `chrome.exe`.
pub fn is_skipped<S: AsRef<str>>(skip_processes: &[S], image_name: &str) -> bool {
    let stem = Path::new(image_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(image_name);

    skip_processes.iter().any(|entry| {
        let entry = entry.as_ref();
        entry.eq_ignore_ascii_case(image_name) || entry.eq_ignore_ascii_case(stem)
    })
}
