use std::path::PathBuf;

use mirrord_analytics::CollectAnalytics;
use mirrord_config_derive::MirrordConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::source::MirrordConfigSource;

/// Configuration for mirrord for CI.
///
/// ```json
/// {
///   "ci": {
///     "auto_detect": true,
///     "output_dir": "/var/opt/mirrord"
///   }
/// }
/// ```
#[derive(MirrordConfig, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[config(map_to = "CiFileConfig", derive = "JsonSchema, Serialize")]
#[cfg_attr(test, config(derive = "PartialEq, Eq"))]
pub struct CiConfig {
    /// ### ci.auto_detect {#ci-auto_detect}
    ///
    /// Whether `mirrord exec` starts a mirrord CI session, like `mirrord ci start --foreground`,
    /// when it detects that it runs on a CI runner. It detects CI runners from their environment
    /// variables, such as `CI` and `GITHUB_ACTIONS`. If `CI` is empty, `0`, or `false`, only the
    /// variables of a specific CI provider count, such as `GITHUB_ACTIONS`.
    ///
    /// Set this to `false` to run `mirrord exec` as an ordinary session on a CI runner. With the
    /// mirrord operator, an ordinary session can take a seat.
    ///
    /// This has no effect on `mirrord ci` commands, or when `MIRRORD_CI_API_KEY` is set, because
    /// `mirrord exec` then always starts a mirrord CI session. It has no effect on Windows either,
    /// which has no mirrord CI sessions.
    ///
    /// If mirrord versions older than `3.302.0` use the same config file, set the environment
    /// variable `MIRRORD_CI_AUTO_DETECT` instead, because they reject a file with this option.
    ///
    /// Defaults to `true`.
    #[config(env = "MIRRORD_CI_AUTO_DETECT", default = true)]
    pub auto_detect: bool,

    /// ### ci.output_dir {#ci-output_dir}
    ///
    /// Path to a directory where mirrord CI sessions write the application's stdout and stderr. Each
    /// run gets its own subdirectory.
    ///
    /// Sessions in the background always write these files, by default to a `mirrord` directory in
    /// the system's temporary directory, such as `/tmp/mirrord/`.
    ///
    /// Sessions in the foreground leave the output in the terminal. If this option is set,
    /// `mirrord ci start --foreground` and a `mirrord exec` that runs as a CI session write it to
    /// files instead. `mirrord ci container --foreground` ignores this option.
    pub output_dir: Option<PathBuf>,
}

impl CollectAnalytics for &CiConfig {
    fn collect_analytics(&self, analytics: &mut mirrord_analytics::Analytics) {
        analytics.add("auto_detect", self.auto_detect);
        analytics.add("stdio_dir", self.output_dir.is_some());
    }
}
