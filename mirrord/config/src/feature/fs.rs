//! <!--${internal}-->
//! mirrord file operations support 2 modes of configuration:
//!
//! 1. [`FsUserConfig::Simple`]: controls only the option for enabling read-only, read-write, or
//!    disable file operations;
//!
//! 2. [`FsUserConfig::Advanced`]: All of the above, plus allows setting up
//!    `mirrord_layer_lib::file::filter::FileFilter` to control which files should be opened locally
//!    or remotely.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use self::{advanced::*, mode::*};
use crate::{
    config::{
        ConfigContext, ConfigError, MirrordConfig, from_env::FromEnv, source::MirrordConfigSource,
    },
    util::MirrordToggleableConfig,
};

pub mod advanced;
pub mod mode;

/// ## feature.fs {#fs}
///
/// Changes file operations behavior based on user configuration.
///
/// See the file operations [reference](https://metalbear.com/mirrord/docs/reference/fileops)
/// for more details, and [fs advanced](#fs-advanced) for more information on how to fully setup
/// mirrord file operations.
///
/// ### Minimal `fs` config {#fs-minimal}
///
/// ```json
/// {
///   "feature": {
///     "fs": "read"
///   }
/// }
/// ```
///
/// ### Advanced `fs` config {#fs-advanced}
///
/// ```json
/// {
///   "feature": {
///     "fs": {
///       "mode": "write",
///       "read_write": ".+\\.json" ,
///       "read_only": [ ".+\\.yaml", ".+important-file\\.txt" ],
///       "local": [ ".+\\.js", ".+\\.mjs" ],
///       "prefetch": [ "/etc/ssl" ]
///     }
///   }
/// }
/// ```
// `Advanced` is much larger than `Simple`, but this config is deserialized once on startup,
// so boxing it would only add indirection to a public type.
#[expect(
    clippy::large_enum_variant,
    reason = "deserialized once on startup; boxing Advanced would add indirection to a public type"
)]
#[derive(Deserialize, Serialize, PartialEq, Eq, Clone, Debug, JsonSchema)]
#[serde(untagged, deny_unknown_fields, rename_all = "lowercase")]
pub enum FsUserConfig {
    /// <!--${internal}-->
    /// Basic configuration that controls the env vars `MIRRORD_FILE_OPS` and `MIRRORD_FILE_RO_OPS`
    /// (default).
    Simple(FsModeConfig),

    /// <!--${internal}-->
    /// Allows the user to specify both [`FsModeConfig`] (as above), and configuration for the
    /// overrides.
    Advanced(AdvancedFsUserConfig),
}

impl Default for FsUserConfig {
    fn default() -> Self {
        FsUserConfig::Simple(FsModeConfig::Read)
    }
}

impl MirrordConfig for FsUserConfig {
    type Generated = FsConfig;

    fn generate_config(self, context: &mut ConfigContext) -> Result<Self::Generated, ConfigError> {
        let config = match self {
            FsUserConfig::Simple(mode) => FsConfig {
                mode: mode.generate_config(context)?,
                read_write: FromEnv::new("MIRRORD_FILE_READ_WRITE_PATTERN")
                    .source_value(context)
                    .transpose()?,
                read_only: FromEnv::new("MIRRORD_FILE_READ_ONLY_PATTERN")
                    .source_value(context)
                    .transpose()?,
                local: FromEnv::new("MIRRORD_FILE_LOCAL_PATTERN")
                    .source_value(context)
                    .transpose()?,
                not_found: None,
                mapping: None,
                readonly_file_buffer: READONLY_FILE_BUFFER_DEFAULT,
                prefetch: None,
                prefetch_timeout: PREFETCH_TIMEOUT_DEFAULT,
            },
            FsUserConfig::Advanced(advanced) => advanced.generate_config(context)?,
        };

        Ok(config)
    }
}

impl MirrordToggleableConfig for FsUserConfig {
    fn disabled_config(context: &mut ConfigContext) -> Result<Self::Generated, ConfigError> {
        let mode = FsModeConfig::disabled_config(context)?;
        let read_write = FromEnv::new("MIRRORD_FILE_READ_WRITE_PATTERN")
            .source_value(context)
            .transpose()?;
        let read_only = FromEnv::new("MIRRORD_FILE_READ_ONLY_PATTERN")
            .source_value(context)
            .transpose()?;
        let local = FromEnv::new("MIRRORD_FILE_LOCAL_PATTERN")
            .source_value(context)
            .transpose()?;

        Ok(FsConfig {
            mode,
            read_write,
            read_only,
            local,
            not_found: None,
            mapping: None,
            readonly_file_buffer: READONLY_FILE_BUFFER_DEFAULT,
            prefetch: None,
            prefetch_timeout: PREFETCH_TIMEOUT_DEFAULT,
        })
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::config::MirrordConfig;

    #[rstest]
    fn fs_config_default() {
        let expect = FsConfig {
            mode: FsModeConfig::Read,
            readonly_file_buffer: READONLY_FILE_BUFFER_DEFAULT,
            prefetch_timeout: PREFETCH_TIMEOUT_DEFAULT,
            ..Default::default()
        };

        let mut cfg_context = ConfigContext::default().strict_env(true);
        let fs_config = FsUserConfig::default()
            .generate_config(&mut cfg_context)
            .unwrap();

        assert_eq!(fs_config, expect);
    }
}
