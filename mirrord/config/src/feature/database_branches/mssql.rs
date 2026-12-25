use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{BranchBaseConfig, BranchPodConfig, DatabaseSourceConfig, SqlBranchMigrationsConfig};

/// When configuring a branch for MSSQL, set `type` to `mssql`.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MssqlBranchConfig {
    #[serde(flatten)]
    pub base: BranchBaseConfig,

    #[serde(flatten)]
    pub pod: BranchPodConfig,

    #[serde(flatten)]
    pub database: DatabaseSourceConfig,

    #[serde(default)]
    pub copy: MssqlBranchCopyConfig,

    /// <!--${internal}-->
    /// Documented on `DatabaseBranchConfig` (shared across SQL engines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrations: Option<SqlBranchMigrationsConfig>,
}

/// Users can choose from the following copy mode to bootstrap their MSSQL branch database:
///
/// - Empty
///
///   Creates an empty database. If the source DB connection options are found from the chosen
///   target, mirrord operator extracts the database name and create an empty DB. Otherwise, mirrord
///   operator looks for the `name` field from the branch DB config object. This option is useful
///   for users that run DB migrations themselves before starting the application.
///
///   With `tables`, copies only the listed tables, with the rows their filters match. Requires
///   operator 3.249.2 or later: an earlier one ignores `tables` and creates an empty database.
///
/// - Schema
///
///   Creates an empty database and copies schema of all tables.
///
/// - All
///
///   Copies both schema and data of all tables. This option shall only be used
///   when the data volume of the source database is minimal.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum MssqlBranchCopyConfig {
    Empty {
        tables: Option<BTreeMap<String, MssqlBranchTableCopyConfig>>,
    },

    Schema {
        tables: Option<BTreeMap<String, MssqlBranchTableCopyConfig>>,
    },

    All,
}

impl Default for MssqlBranchCopyConfig {
    fn default() -> Self {
        MssqlBranchCopyConfig::Empty {
            tables: Default::default(),
        }
    }
}

pub type MssqlBranchTableCopyConfig = super::BranchItemCopyConfig;
