use std::path::Path;

/// Controls which files are ignored (opened locally) by mirrord file operations.
///
/// There are 2 ways of setting this up:
///
/// 1. no configuration (default): will bypass file operations for file paths and types that
///    match [`generate_local_set`];
///
/// 2. Using the overrides for `read_only`, `read_write` and `local`.
use mirrord_config::{
    feature::fs::{FsConfig, FsModeConfig},
    util::{VecOrSingle, home_dir_for_path_mapping},
};
use regex::{RegexSet, RegexSetBuilder};

use super::pattern_path::PatternPath;
#[cfg(unix)]
use super::unix::*;
#[cfg(windows)]
use super::windows::*;

/// A `feature.fs` pattern list that is not a valid regex set.
#[derive(Debug, thiserror::Error)]
#[error("`feature.fs.{list}`: {source}")]
pub struct InvalidPatterns {
    /// The list, as the configuration names it.
    pub list: &'static str,
    pub source: regex::Error,
}

/// List of files that mirrord should use locally, as they probably exist only in the local user
/// machine, or are system configuration files (that could break the process if we used the remote
/// version).
///
/// You most likely do **NOT** want to include any of these, but if have a reason to do so, then
/// setting any of the overrides - `MIRRORD_FILE_X_PATTERN` allows you to override this list.
pub fn generate_local_set() -> RegexSet {
    read_local_by_default::regex_set_builder()
        .case_insensitive(true)
        .build()
        .expect("Building local path regex set failed")
}

/// Paths whose entry mirrord describes locally by default, while opening them follows the usual
/// rules. See [`read_local_by_default::entry_regex_set_builder`] for why the two differ.
#[cfg(unix)]
pub fn generate_local_entry_set() -> RegexSet {
    read_local_by_default::entry_regex_set_builder()
        .case_insensitive(true)
        .build()
        .expect("Building local entry regex set failed")
}

/// List of files that mirrord should use remotely read only
pub fn generate_remote_ro_set() -> RegexSet {
    let patterns = read_remote_by_default::PATHS;
    RegexSetBuilder::new(patterns)
        .case_insensitive(true)
        .build()
        .expect("Building remote readonly path regex set failed")
}

pub fn generate_not_found_set() -> RegexSet {
    let Some(home) = home_dir_for_path_mapping() else {
        tracing::warn!("Unable to resolve home directory, generating empty not-found set");
        return Default::default();
    };
    let home_clean = regex::escape(&home);

    let patterns = not_found_by_default::PATHS
        .into_iter()
        .map(|cloud_dir| format!("^{home_clean}/{cloud_dir}"));

    RegexSetBuilder::new(patterns)
        .case_insensitive(true)
        .build()
        .expect("Building not found path regex set failed")
}

#[derive(Debug, PartialEq)]
pub enum FileMode {
    /// `bool` is for whether the decision for this file mode to be local
    /// is from defaults.
    Local(bool),
    /// `bool` is for whether the decision for this file mode to be not found
    /// is from defaults.
    NotFound(bool),
    /// `bool` is for whether the decision for this file mode to be read only
    /// is from defaults.
    ReadOnly(bool),
    /// `bool` is for whether the decision for this file mode to be read write
    /// is from defaults.
    ReadWrite(bool),
}

#[derive(Debug)]
pub struct FileFilter {
    pub read_only: RegexSet,
    pub read_write: RegexSet,
    pub local: RegexSet,
    pub not_found: RegexSet,
    pub default_local: RegexSet,
    /// Like `default_local`, but only for calls that describe a path without opening it. Built
    /// by [`generate_local_entry_set`].
    #[cfg(unix)]
    pub default_local_entries: RegexSet,
    pub default_remote_ro: RegexSet,
    pub default_not_found: RegexSet,
    pub mode: FsModeConfig,
}

impl FileFilter {
    pub fn make_regex_set(patterns: Option<VecOrSingle<String>>) -> Result<RegexSet, regex::Error> {
        RegexSetBuilder::new(patterns.as_deref().map(<[_]>::to_vec).unwrap_or_default())
            .case_insensitive(true)
            .build()
    }

    /// Initializes a `FileFilter` based on the user configuration.
    ///
    /// The filter first checks if the user specified any include/exclude regexes. (This will be
    /// removed) If path matches include, it continues to check if the path has specific
    /// behavior, if not, it checks if the path matches the default exclude list.
    /// If not, it does the default behavior set by user (default is read only remote).
    ///
    /// # Errors
    ///
    /// A configured pattern that is not a valid regex, with the list it is in.
    #[mirrord_layer_macro::instrument(level = "trace")]
    pub fn try_new(fs_config: FsConfig) -> Result<Self, InvalidPatterns> {
        let FsConfig {
            read_write,
            read_only,
            local,
            mode,
            not_found,
            ..
        } = fs_config;

        let make = |list, patterns| {
            Self::make_regex_set(patterns).map_err(|source| InvalidPatterns { list, source })
        };
        let read_write = make("read_write", read_write)?;
        let read_only = make("read_only", read_only)?;
        let local = make("local", local)?;
        let not_found = make("not_found", not_found)?;

        let default_local = generate_local_set();
        #[cfg(unix)]
        let default_local_entries = generate_local_entry_set();
        let default_remote_ro = generate_remote_ro_set();
        let default_not_found = generate_not_found_set();

        Ok(Self {
            read_only,
            read_write,
            local,
            not_found,
            default_local,
            #[cfg(unix)]
            default_local_entries,
            default_remote_ro,
            default_not_found,
            mode,
        })
    }

    /// Which file mode applies to `path`, or [`None`] when it goes to the remote, as `read` and
    /// `write` send every path no pattern matches.
    ///
    /// A pattern applies when it matches any form of the path (see [`PatternPath`]). The lists are
    /// checked in the same order whatever form matched. Under `localwithoverrides`, a path no
    /// pattern matches is [`FileMode::Local`].
    pub fn check<'p>(&self, path: impl Into<PatternPath<'p>>) -> Option<FileMode> {
        let path = path.into();

        match self.mode {
            FsModeConfig::Local => Some(FileMode::Local(false)),
            FsModeConfig::Read | FsModeConfig::Write | FsModeConfig::LocalWithOverrides => {
                if path.is_match(&self.not_found) {
                    Some(FileMode::NotFound(false))
                } else if path.is_match(&self.read_write) {
                    Some(FileMode::ReadWrite(false))
                } else if path.is_match(&self.read_only) {
                    Some(FileMode::ReadOnly(false))
                } else if path.is_match(&self.local) {
                    Some(FileMode::Local(false))
                } else if path.is_match(&self.default_not_found) {
                    Some(FileMode::NotFound(true))
                } else if path.is_match(&self.default_remote_ro) {
                    Some(FileMode::ReadOnly(true))
                } else if path.is_match(&self.default_local)
                    || self.mode == FsModeConfig::LocalWithOverrides
                {
                    Some(FileMode::Local(true))
                } else {
                    None
                }
            }
        }
    }

    pub fn check_not_found(&self, path: &Path) -> bool {
        matches!(
            self.check(path.to_str().unwrap_or_default()),
            Some(FileMode::NotFound(_))
        )
    }
}

impl Default for FileFilter {
    fn default() -> Self {
        Self::try_new(FsConfig::default()).expect("the default configuration has no patterns")
    }
}

#[cfg(test)]
mod tests {
    use mirrord_config::{
        feature::fs::{FsConfig, FsModeConfig},
        util::VecOrSingle,
    };
    use rstest::rstest;

    use super::{FileFilter, FileMode};
    use crate::file::pattern_path::PatternPath;

    /// A filter in `read` mode whose only user list is `read_only`.
    fn read_only(patterns: &[&str]) -> FileFilter {
        FileFilter::try_new(FsConfig {
            mode: FsModeConfig::Read,
            read_only: Some(VecOrSingle::Multiple(
                patterns
                    .iter()
                    .map(|pattern| (*pattern).to_owned())
                    .collect(),
            )),
            ..Default::default()
        })
        .expect("the test patterns are valid regexes")
    }

    /// `C:\Repos\app\appsettings.json` as the Windows layer passes it to the filter.
    const ON_C: PatternPath = PatternPath {
        path: "/Repos/app/appsettings.json",
        with_drive: Some("C:/Repos/app/appsettings.json"),
    };

    /// `D:\Repos\app\appsettings.json`, the same path on another drive.
    const ON_D: PatternPath = PatternPath {
        path: "/Repos/app/appsettings.json",
        with_drive: Some("D:/Repos/app/appsettings.json"),
    };

    /// A pattern without a drive matches the path on every drive.
    #[rstest]
    #[case::anchored("^/Repos/app/")]
    #[case::unanchored(r"appsettings\.json$")]
    fn a_pattern_without_a_drive_matches_every_drive(#[case] pattern: &str) {
        let filter = read_only(&[pattern]);

        assert_eq!(filter.check(ON_C), Some(FileMode::ReadOnly(false)));
        assert_eq!(filter.check(ON_D), Some(FileMode::ReadOnly(false)));
    }

    /// A pattern that names a drive applies to that drive only, whatever case the drive is in.
    #[rstest]
    #[case::upper_case("^C:/Repos/app/")]
    #[case::lower_case("^c:/repos/app/")]
    fn a_pattern_with_a_drive_matches_that_drive_only(#[case] pattern: &str) {
        let filter = read_only(&[pattern]);

        assert_eq!(filter.check(ON_C), Some(FileMode::ReadOnly(false)));
        assert_eq!(
            filter.check(ON_D),
            None,
            "D: is not the drive the pattern names"
        );
    }

    /// A path with one form (every Unix path, and a Windows path off any drive) never matches a
    /// pattern that names a drive.
    #[test]
    fn a_path_without_a_drive_does_not_match_a_drive_pattern() {
        let filter = read_only(&["^C:/Repos/"]);

        assert_eq!(filter.check("/Repos/app/appsettings.json"), None);
    }

    /// Which list wins doesn't depend on which form matched: `not_found` beats `read_only` even
    /// when only the drive form matches it.
    #[test]
    fn list_order_holds_across_forms() {
        let filter = FileFilter::try_new(FsConfig {
            mode: FsModeConfig::Read,
            not_found: Some(VecOrSingle::Single("^C:/Repos/app/".to_owned())),
            read_only: Some(VecOrSingle::Single("^/Repos/".to_owned())),
            ..Default::default()
        })
        .expect("the test patterns are valid regexes");

        assert_eq!(filter.check(ON_C), Some(FileMode::NotFound(false)));
        assert_eq!(filter.check(ON_D), Some(FileMode::ReadOnly(false)));
    }

    /// `localwithoverrides` keeps a path local unless a pattern sends it to the remote, so a
    /// caller that sends every [`None`] to the remote still leaves the rest of the disk alone.
    #[test]
    fn localwithoverrides_keeps_unmatched_paths_local() {
        let filter = FileFilter::try_new(FsConfig {
            mode: FsModeConfig::LocalWithOverrides,
            read_only: Some(VecOrSingle::Single("^D:/Repos/".to_owned())),
            ..Default::default()
        })
        .expect("the test patterns are valid regexes");

        assert_eq!(filter.check(ON_D), Some(FileMode::ReadOnly(false)));
        assert_eq!(
            filter.check(ON_C),
            Some(FileMode::Local(true)),
            "no pattern names C:, so the mode keeps it local"
        );
    }

    /// `read` sends a path no pattern matches to the remote: [`None`] tells the caller so.
    #[test]
    fn read_sends_unmatched_paths_to_the_remote() {
        let filter = read_only(&["^D:/Repos/"]);

        assert_eq!(filter.check(ON_C), None);
    }

    /// The default patterns are written without a drive, so they keep applying on every drive.
    #[cfg(windows)]
    #[rstest]
    #[case::c(PatternPath { path: "/Windows/System32/kernel32.dll", with_drive: Some("C:/Windows/System32/kernel32.dll") })]
    #[case::d(PatternPath { path: "/Windows/System32/kernel32.dll", with_drive: Some("D:/Windows/System32/kernel32.dll") })]
    #[case::windows_root(PatternPath { path: "/Windows/py.exe", with_drive: Some("C:/Windows/py.exe") })]
    #[case::users_c(PatternPath { path: "/Users/me/app.json", with_drive: Some("C:/Users/me/app.json") })]
    #[case::users_d(PatternPath { path: "/Users/me/app.json", with_drive: Some("D:/Users/me/app.json") })]
    #[case::temp_c(PatternPath { path: "/Temp/x.txt", with_drive: Some("C:/Temp/x.txt") })]
    #[case::temp_d(PatternPath { path: "/Temp/x.txt", with_drive: Some("D:/Temp/x.txt") })]
    #[case::program_data(PatternPath { path: "/ProgramData/miniconda3/python.exe", with_drive: Some("C:/ProgramData/miniconda3/python.exe") })]
    #[case::lowercase(PatternPath { path: "/users/me/app.json", with_drive: Some("C:/users/me/app.json") })]
    fn default_local_patterns_apply_on_every_drive(#[case] path: PatternPath) {
        let filter = FileFilter::default();

        assert_eq!(filter.check(path), Some(FileMode::Local(true)));
    }

    /// The folder defaults end at a separator, so they don't catch the pod's paths.
    #[cfg(windows)]
    #[rstest]
    #[case::pod_file(PatternPath { path: "/etc/hosts", with_drive: Some("C:/etc/hosts") })]
    #[case::shared_prefix(PatternPath { path: "/Usersfoo/app.json", with_drive: Some("C:/Usersfoo/app.json") })]
    fn default_local_patterns_leave_other_paths_remote(#[case] path: PatternPath) {
        let filter = FileFilter::default();

        assert_eq!(filter.check(path), None);
    }

    /// The mode the default `localwithoverrides` filter gives `nt_path`, in the forms the Windows
    /// open hook matches.
    #[cfg(windows)]
    fn check_localwithoverrides(nt_path: &str) -> Option<FileMode> {
        let filter = FileFilter::try_new(FsConfig {
            mode: FsModeConfig::LocalWithOverrides,
            ..Default::default()
        })
        .expect("the default configuration has no patterns");
        let file = mirrord_str_win::path_to_unix_path(nt_path).expect("the test paths are rooted");
        let with_drive = file.with_drive();

        filter.check(PatternPath {
            path: &file.path,
            with_drive: with_drive.as_deref(),
        })
    }

    /// The pod's service-account tokens are read from the pod by default, on any drive, as on
    /// Unix, so the app authenticates as the target workload rather than as the developer.
    #[cfg(windows)]
    #[rstest]
    // A projected token, where Azure workload identity mounts it.
    #[case::projected_token(r"\??\C:\var\run\secrets\azure\tokens\azure-identity-token")]
    // The default service-account token, opened from another drive.
    #[case::other_drive(r"\??\D:\var\run\secrets\kubernetes.io\serviceaccount\token")]
    // `/run/secrets`, which `/var/run/secrets` points to on most Linux images.
    #[case::run_secrets(r"\??\C:\run\secrets\kubernetes.io\serviceaccount\token")]
    fn service_account_tokens_are_read_remotely_by_default(#[case] nt_path: &str) {
        assert_eq!(
            check_localwithoverrides(nt_path),
            Some(FileMode::ReadOnly(true)),
            "the token belongs to the pod, so the defaults send it to the remote"
        );
    }

    /// Only the secrets folders go to the remote by default: the rest of the disk stays local.
    #[cfg(windows)]
    #[rstest]
    // An ordinary file in a user's profile.
    #[case::user_file(r"\??\C:\Users\x\file")]
    // A sibling whose name only starts with `secrets`: the patterns end at a separator.
    #[case::shared_prefix(r"\??\C:\var\run\secrets-old\token")]
    fn other_paths_stay_local_under_localwithoverrides(#[case] nt_path: &str) {
        assert_eq!(
            check_localwithoverrides(nt_path),
            Some(FileMode::Local(true)),
            "no default sends this path to the remote, so the mode keeps it local"
        );
    }

    /// A file in `%TEMP%`, in the forms the Windows layer matches.
    #[cfg(windows)]
    fn in_temp() -> mirrord_str_win::UnixPath {
        let temp = std::env::var("TEMP").expect("Windows sets TEMP");
        mirrord_str_win::path_to_unix_path(format!(r"{temp}\cor-1467.txt"))
            .expect("TEMP is a rooted path")
    }

    /// `%TEMP%` is read locally unless a config says otherwise.
    #[cfg(windows)]
    #[test]
    fn temp_is_read_locally_by_default() {
        let file = in_temp();
        let with_drive = file.with_drive();

        let mode = FileFilter::default().check(PatternPath {
            path: &file.path,
            with_drive: with_drive.as_deref(),
        });

        assert_eq!(mode, Some(FileMode::Local(true)));
    }

    /// A config sends `%TEMP%` to the remote by naming it, as the docs show.
    #[cfg(windows)]
    #[test]
    fn a_config_can_send_temp_to_the_remote() {
        let temp = std::env::var("TEMP").expect("Windows sets TEMP");
        let pattern = mirrord_config::template::path_pattern(&temp).expect("TEMP is a plain path");
        let filter = read_only(&[&format!("^{pattern}/")]);
        let file = in_temp();
        let with_drive = file.with_drive();

        let mode = filter.check(PatternPath {
            path: &file.path,
            with_drive: with_drive.as_deref(),
        });

        assert_eq!(mode, Some(FileMode::ReadOnly(false)));
    }

    /// The working directory used by the tests below.
    #[cfg(unix)]
    const CWD: &str = "/workspace/demo/svc";

    /// `patterns` built the way [`super::generate_local_set`] builds its own.
    #[cfg(unix)]
    fn set(patterns: impl IntoIterator<Item = String>) -> regex::RegexSet {
        regex::RegexSetBuilder::new(patterns)
            .case_insensitive(true)
            .build()
            .expect("the working directory patterns are valid regexes")
    }

    /// What [`CWD`] adds to [`super::generate_local_set`].
    #[cfg(unix)]
    fn cwd_set() -> regex::RegexSet {
        set(super::read_local_by_default::cwd_pattern(
            std::path::Path::new(CWD),
        ))
    }

    /// What [`CWD`] adds to [`super::generate_local_entry_set`].
    #[cfg(unix)]
    fn ancestor_set() -> regex::RegexSet {
        set(super::read_local_by_default::cwd_ancestor_patterns(
            std::path::Path::new(CWD),
        ))
    }

    /// The working directory and everything under it is local, whatever the call does with it.
    #[cfg(unix)]
    #[rstest]
    #[case::cwd("/workspace/demo/svc")]
    #[case::under_cwd("/workspace/demo/svc/app.mjs")]
    fn the_working_directory_is_local(#[case] path: &str) {
        assert!(
            cwd_set().is_match(path),
            "{path} is in the working directory, so it must be local"
        );
    }

    /// Resolving a path under the working directory describes each ancestor (Node's
    /// `realpathSync` `lstat`s each one), so they're described locally even when the target
    /// doesn't have them.
    #[cfg(unix)]
    #[rstest]
    #[case::parent("/workspace/demo")]
    #[case::grandparent("/workspace")]
    #[case::trailing_slash("/workspace/")]
    fn the_ancestors_are_described_locally(#[case] path: &str) {
        assert!(
            ancestor_set().is_match(path),
            "{path} is on the way to the working directory, so describing it must stay local"
        );
    }

    /// Opening an ancestor follows the usual rules, so `openat` through its fd can still reach
    /// the target's entries.
    #[cfg(unix)]
    #[rstest]
    #[case::parent("/workspace/demo")]
    #[case::grandparent("/workspace")]
    fn the_ancestors_are_not_opened_locally(#[case] path: &str) {
        assert!(
            !cwd_set().is_match(path),
            "a local fd for {path} would send `openat` on it to the local disk, past the target"
        );
    }

    /// Only the ancestors themselves are local: their other entries still follow the usual rules.
    #[cfg(unix)]
    #[rstest]
    #[case::beside_an_ancestor("/workspace/local-only.txt")]
    #[case::sibling_dir("/workspace/demo/other/config.json")]
    #[case::shared_prefix("/workspace/demo-old")]
    fn entries_beside_the_ancestors_are_not_made_local(#[case] path: &str) {
        assert!(
            !cwd_set().is_match(path) && !ancestor_set().is_match(path),
            "{path} is not on the way to the working directory, so these patterns must not match it"
        );
    }

    /// Root is an ancestor of every working directory, but it never gets an ancestor pattern.
    #[cfg(unix)]
    #[test]
    fn root_is_not_among_the_ancestors() {
        assert!(
            !ancestor_set().is_match("/"),
            "root is the one ancestor without a parent, so it must not get an ancestor pattern"
        );
    }

    /// Root as the working directory adds no patterns, or every path would be local.
    #[cfg(unix)]
    #[test]
    fn root_as_the_working_directory_adds_no_patterns() {
        let root = std::path::Path::new("/");

        assert!(
            super::read_local_by_default::cwd_pattern(root).is_none()
                && super::read_local_by_default::cwd_ancestor_patterns(root).is_empty(),
            "a root working directory must not make every path local"
        );
    }
}
