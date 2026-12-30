use std::{
    borrow::Cow,
    collections::BTreeMap,
    ops::{Deref, Not},
    path::{Path, PathBuf},
};

use fancy_regex::Regex;
use mirrord_analytics::{Analytics, CollectAnalytics};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize, de::Error as _, ser::SerializeMap};
use strum::IntoEnumIterator;
use strum_macros::{EnumDiscriminants, EnumIter, IntoStaticStr};
use wildmatch::WildMatch;

use crate::config::{self, ConfigError};

/// Deserializes from either a single value or a JSON array.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SingleOrVec<T>(pub Vec<T>);

impl<T> SingleOrVec<T> {
    pub fn first(&self) -> Option<&T> {
        self.0.first()
    }
}

impl<T> From<T> for SingleOrVec<T> {
    fn from(value: T) -> Self {
        Self(vec![value])
    }
}

impl<T> From<Vec<T>> for SingleOrVec<T> {
    fn from(value: Vec<T>) -> Self {
        Self(value)
    }
}

impl<T> Deref for SingleOrVec<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for SingleOrVec<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<'a, T> IntoIterator for &'a SingleOrVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut SingleOrVec<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for SingleOrVec<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper<T> {
            Single(T),
            Multiple(Vec<T>),
        }

        match Helper::deserialize(deserializer)? {
            Helper::Single(v) => Ok(SingleOrVec::from(v)),
            Helper::Multiple(v) => Ok(SingleOrVec::from(v)),
        }
    }
}

impl<T: Serialize> Serialize for SingleOrVec<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0.as_slice() {
            [single] => single.serialize(serializer),
            many => many.serialize(serializer),
        }
    }
}

impl<T: JsonSchema> JsonSchema for SingleOrVec<T> {
    fn schema_name() -> Cow<'static, str> {
        Cow::Owned(format!("SingleOrVec_{}", T::schema_name()))
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        let mut schema = schemars::json_schema!({});
        schema.insert(
            "x-kubernetes-preserve-unknown-fields".to_owned(),
            serde_json::Value::Bool(true),
        );
        schema
    }
}

pub mod clickhouse;
pub mod cockroachdb;
pub mod dynamodb;
pub mod generic;
pub mod mariadb;
pub mod mongodb;
pub mod mssql;
pub mod mysql;
pub mod pg;
pub mod redis;
pub mod s3;
pub mod spanner;
pub mod turbopuffer;

pub use clickhouse::{
    ClickhouseBranchConfig, ClickhouseBranchCopyConfig, ClickhouseBranchTableCopyConfig,
};
pub use cockroachdb::{
    CockroachdbBranchConfig, CockroachdbBranchCopyConfig, CockroachdbBranchTableCopyConfig,
};
pub use dynamodb::{
    DynamodbBranchCollectionCopyConfig, DynamodbBranchConfig, DynamodbBranchCopyConfig,
};
pub use generic::{GenericBranchConfig, GenericCopyConfig, GenericReadinessConfig};
pub use mariadb::{MariadbBranchConfig, MariadbBranchCopyConfig, MariadbBranchTableCopyConfig};
pub use mongodb::{
    MongodbBranchCollectionCopyConfig, MongodbBranchConfig, MongodbBranchCopyConfig,
};
pub use mssql::{MssqlBranchConfig, MssqlBranchCopyConfig, MssqlBranchTableCopyConfig};
pub use mysql::{MysqlBranchConfig, MysqlBranchCopyConfig, MysqlBranchTableCopyConfig};
pub use pg::{
    PgAdditionalDatabaseConfig, PgBranchConfig, PgBranchCopyConfig, PgBranchTableCopyConfig,
};
pub use redis::{
    RedisBranchConfig, RedisBranchCopyConfig, RedisConnectionConfig, RedisLocalConfig,
    RedisOptions, RedisRuntime, RedisValueSource,
};
pub use s3::{S3BranchConfig, S3BranchCopyConfig, S3Provider};
pub use spanner::{SpannerBranchConfig, SpannerBranchCopyConfig, SpannerBranchTableCopyConfig};
pub use turbopuffer::{TurbopufferBranchConfig, TurbopufferBranchCopyConfig};

pub type PgIamAuthConfig = IamAuthConfig;

/// Shared copy config for individual items (tables, collections, etc.).
/// All database engines use this same struct for per-item copy configuration.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchItemCopyConfig {
    pub filter: Option<String>,
}

/// <!--${internal}-->
/// Runs schema migrations on a SQL branch. Documented on [`DatabaseBranchConfig`].
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(tag = "flavor", rename_all = "lowercase", deny_unknown_fields)]
pub enum SqlBranchMigrationsConfig {
    /// Apply migrations with [Flyway](https://documentation.red-gate.com/flyway).
    Flyway {
        /// Local directory holding the migration files.
        ///
        /// A relative path is resolved against the directory the session runs in. For a `mirrord
        /// up` service that is its `run.directory` when set. `mirrord preview up` and `mirrord
        /// preview sync` don't use `run`, so there it is the directory they are run from. In
        /// `services.<name>.migrations` of `mirrord-up.yaml`, it is resolved against the directory
        /// of that file instead.
        /// Mutually exclusive with `locations`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        /// Container image override for the migration runner.
        ///
        /// Required with `locations`, which point inside this image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        /// Flyway locations inside `image` holding the migration files, for images with the
        /// SQL baked in (e.g. `filesystem:/flyway/sql`). Mutually exclusive with `path`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locations: Vec<String>,
    },
    /// Apply migrations with [Liquibase](https://docs.liquibase.com).
    Liquibase {
        /// Local directory holding the changelog files.
        ///
        /// A relative path is resolved against the directory the session runs in. For a `mirrord
        /// up` service that is its `run.directory` when set. `mirrord preview up` and `mirrord
        /// preview sync` don't use `run`, so there it is the directory they are run from. In
        /// `services.<name>.migrations` of `mirrord-up.yaml`, it is resolved against the directory
        /// of that file instead.
        /// Mutually exclusive with `search_path`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        /// Container image override for the migration runner.
        ///
        /// Required with `search_path`, which points inside this image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        /// Root changelog file, relative to `path` or to `search_path`.
        ///
        /// Recorded in `DATABASECHANGELOG`, so changing it re-runs every changeset.
        changelog_file: String,
        /// Liquibase search path inside `image` holding the changelog files
        /// (e.g. `/liquibase/changelog`). Mutually exclusive with `path`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        search_path: Vec<String>,
    },
    /// Run a user-provided image as the migration job (e.g. an app image whose setup
    /// script runs the framework's migration command).
    Container {
        /// Full image reference for the migration container, including the tag.
        image: String,
        /// Local directory to upload into the container before `command` runs, for running the
        /// migrations of the working tree in an image that was built earlier. Requires `remote`.
        ///
        /// The upload leaves out `.git`, `.jj`, `.env` and `.env.*` files, and the paths that git's
        /// ignore rules or `ignore` match. It can be at most 1 MiB compressed.
        ///
        /// A relative path is resolved against the directory the session runs in. For a `mirrord
        /// up` service that is its `run.directory` when set. `mirrord preview up` and `mirrord
        /// preview sync` don't use `run`, so there it is the directory they are run from. In
        /// `services.<name>.migrations` of `mirrord-up.yaml`, it is resolved against the directory
        /// of that file instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        /// Absolute path in the container that holds the uploaded directory, e.g. `/app`. It
        /// becomes a mirror of `path`: what the image has there is gone, except at the paths that
        /// the ignore rules match, such as an ignored `.venv`. It can't be `/`. Requires `path`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<String>,
        /// More paths that the upload leaves out, written as the lines of a `.gitignore` in
        /// `path`, e.g. `tests/`. They take precedence over the other rules, so a `!` line uploads
        /// a file that they leave out, e.g. `!.env.example`, unless its directory is ignored.
        /// Requires `path`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ignore: Vec<String>,
        /// Entrypoint command override for the migration container.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<Vec<String>>,
        /// Entrypoint args override for the migration container.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Vec<String>>,
        /// Extra environment variables for the migration container. Values can reference the
        /// injected `MIRRORD_DB_*` connection vars with Kubernetes `$(VAR)` expansion.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

impl SqlBranchMigrationsConfig {
    /// The local directory of the migration files, for the flavors that read one.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Flyway { path, .. }
            | Self::Liquibase { path, .. }
            | Self::Container { path, .. } => path.as_deref(),
        }
    }

    /// [`Self::path`], for resolving it against another directory.
    pub fn path_mut(&mut self) -> Option<&mut PathBuf> {
        match self {
            Self::Flyway { path, .. }
            | Self::Liquibase { path, .. }
            | Self::Container { path, .. } => path.as_mut(),
        }
    }

    fn verify(&self, database: &DatabaseSourceConfig) -> Result<(), ConfigError> {
        if database.name.is_none() {
            const MESSAGE: &str = "`feature.db_branches[].migrations` requires `feature.db_branches[].name` to be set.";

            return Err(ConfigError::Conflict(MESSAGE.to_owned()));
        }

        match self {
            Self::Flyway {
                path,
                image,
                locations,
            } => Self::verify_file_source("flyway", "locations", path, image, locations),

            Self::Liquibase {
                path,
                image,
                search_path,
                ..
            } => Self::verify_file_source("liquibase", "search_path", path, image, search_path),

            Self::Container {
                path: Some(_),
                remote: None,
                ..
            } => Err(ConfigError::Conflict(
                "`feature.db_branches[].migrations.path` with `flavor: container` needs \
                 `feature.db_branches[].migrations.remote`, the absolute path in the container \
                 that holds the uploaded directory."
                    .to_owned(),
            )),

            Self::Container {
                path: None,
                remote,
                ignore,
                ..
            } if remote.is_some() || !ignore.is_empty() => Err(ConfigError::Conflict(
                "`feature.db_branches[].migrations.remote` and \
                 `feature.db_branches[].migrations.ignore` describe an upload, so they require \
                 `feature.db_branches[].migrations.path`, the local directory to upload."
                    .to_owned(),
            )),

            Self::Container { .. } => Ok(()),
        }
    }

    /// Verifies a flavor's file source: either a local directory, or paths inside the migration
    /// image named by `in_image_field`.
    fn verify_file_source(
        flavor: &str,
        in_image_field: &str,
        path: &Option<PathBuf>,
        image: &Option<String>,
        in_image_paths: &[String],
    ) -> Result<(), ConfigError> {
        match (path, in_image_paths.is_empty()) {
            (Some(_), false) => Err(ConfigError::Conflict(format!(
                "`feature.db_branches[].migrations` accepts either `path` (local migration files) \
                 or `{in_image_field}` (paths inside `image`), not both."
            ))),
            (None, true) => Err(ConfigError::Conflict(format!(
                "`feature.db_branches[].migrations` with `flavor: {flavor}` needs migration files: \
                 set `path` to a local directory, or `{in_image_field}` to paths inside `image`."
            ))),
            (None, false) if image.is_none() => Err(ConfigError::Conflict(format!(
                "`feature.db_branches[].migrations.{in_image_field}` points inside the migration \
                 image, so it requires `feature.db_branches[].migrations.image` to be set."
            ))),
            _ => Ok(()),
        }
    }
}

/// IAM authentication for the source database.
/// Use this when your source database (AWS RDS, GCP Cloud SQL) requires IAM authentication
/// instead of password-based authentication.
///
/// Environment variable sources follow the same pattern as `connection.url`:
/// - `{ "type": "env", "variable": "VAR_NAME" }` - direct env var from pod spec
/// - `{ "type": "env_from", "variable": "VAR_NAME" }` - from configMapRef/secretRef
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum IamAuthConfig {
    /// For AWS RDS/Aurora IAM authentication, set `type` to `"aws_rds"`.
    ///
    /// Credentials for signing the RDS auth token come from one of two setups:
    /// - Static keys: the operator copies `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and
    ///   optionally `AWS_SESSION_TOKEN` from the target pod's environment (or from the env vars
    ///   named in the fields below) to the branch pod.
    /// - IRSA / EKS Pod Identity: when the target pod has no static keys, the branch pod runs under
    ///   the target's service account and receives the same IAM role. No key fields are needed; `{
    ///   "type": "aws_rds" }` is enough.
    ///
    /// Example with explicit env var sources:
    /// ```json
    /// {
    ///   "iam_auth": {
    ///     "type": "aws_rds",
    ///     "region": { "type": "env", "variable": "MY_AWS_REGION" },
    ///     "access_key_id": { "type": "env_from", "variable": "AWS_KEY" }
    ///   }
    /// }
    /// ```
    ///
    /// Parameters:
    /// - `region`: AWS region. If not specified, uses AWS_REGION or AWS_DEFAULT_REGION from the
    ///   target pod. With IRSA, set it explicitly if neither var is in the target's pod spec.
    /// - `access_key_id`: AWS Access Key ID. If not specified, uses AWS_ACCESS_KEY_ID.
    /// - `secret_access_key`: AWS Secret Access Key. If not specified, uses AWS_SECRET_ACCESS_KEY.
    /// - `session_token`:  AWS Session Token (for temporary credentials). If not specified, uses
    ///   AWS_SESSION_TOKEN.
    AwsRds {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<TargetEnvironmentVariableSource>,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        access_key_id: Option<TargetEnvironmentVariableSource>,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret_access_key: Option<TargetEnvironmentVariableSource>,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<TargetEnvironmentVariableSource>,
    },
    /// For GCP Cloud SQL IAM authentication, set `type` to `"gcp_cloud_sql"`.
    ///
    /// Example for GCP Cloud SQL with credentials from a secret:
    /// ```json
    /// {
    ///   "iam_auth": {
    ///     "type": "gcp_cloud_sql",
    ///     "credentials_json": { "type": "env_from", "variable": "GOOGLE_APPLICATION_CREDENTIALS_JSON" }
    ///   }
    /// }
    /// ```
    ///
    /// The init container must have GCP credentials (via Workload Identity or service account key).
    /// Use either `credentials_json` OR `credentials_path`, not both.
    ///
    /// Parameters:
    /// - `credentials_json`: Inline service account JSON key content. Specify the env var that
    ///   contains the raw JSON content of the service account key. Example: ` { "type": "env",
    ///   "variable": "GOOGLE_APPLICATION_CREDENTIALS_JSON" } `.
    /// - `credentials_path`: Path to service account JSON key file. Specify the env var that
    ///   contains the file path to the service account key. The file must be accessible from the
    ///   init container. Example: `{"type": "env", "variable": "GOOGLE_APPLICATION_CREDENTIALS"}`.
    /// - `project`: GCP project ID. If not specified, uses GOOGLE_CLOUD_PROJECT or GCP_PROJECT.
    GcpCloudSql {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credentials_json: Option<TargetEnvironmentVariableSource>,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        credentials_path: Option<TargetEnvironmentVariableSource>,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<TargetEnvironmentVariableSource>,
    },
}

impl IamAuthConfig {
    /// The first field set to an `aws_ssm_parameter` source. The operator reads IAM credentials
    /// from the target pod's env only, so such a field would reach it as a source kind it cannot
    /// resolve.
    fn ssm_parameter_field(&self) -> Option<&'static str> {
        let fields = match self {
            Self::AwsRds {
                region,
                access_key_id,
                secret_access_key,
                session_token,
            } => vec![
                ("region", region),
                ("access_key_id", access_key_id),
                ("secret_access_key", secret_access_key),
                ("session_token", session_token),
            ],
            Self::GcpCloudSql {
                credentials_json,
                credentials_path,
                project,
            } => vec![
                ("credentials_json", credentials_json),
                ("credentials_path", credentials_path),
                ("project", project),
            ],
        };
        fields.into_iter().find_map(|(field, source)| {
            matches!(
                source,
                Some(TargetEnvironmentVariableSource::AwsSsmParameter { .. })
            )
            .then_some(field)
        })
    }
}

/// The branch databases a session runs with. Either defined here, or taken from the
/// `dbBranches` entries a cluster admin put on the target's `MirrordSplitConfig`, so `mirrord
/// exec` and `mirrord up` use one definition that does not drift.
///
/// Inline, using a connection URL:
/// ```json
/// {
///   "feature": {
///     "db_branches": [
///       {
///         "type": "mysql",
///         "connection": {
///           "url": { "type": "env", "variable": "DB_CONNECTION_URL" }
///         }
///       }
///     ]
///   }
/// }
/// ```
///
/// Inline, using individual connection params:
/// ```json
/// {
///   "feature": {
///     "db_branches": [
///       {
///         "type": "mysql",
///         "connection": {
///           "type": "env",
///           "params": { "host": "DB_HOST", "port": "DB_PORT", "database": "DB_NAME" }
///         }
///       }
///     ]
///   }
/// }
/// ```
///
/// Every `dbBranches` entry of the target's `MirrordSplitConfig`:
/// ```json
/// {
///   "feature": {
///     "db_branches": "*"
///   }
/// }
/// ```
///
/// Only the entries with these ids:
/// ```json
/// {
///   "feature": {
///     "db_branches": ["orders-pg", "sessions-redis"]
///   }
/// }
/// ```
///
/// Every entry, seeded with the `schema` copy mode instead of each entry's own `copy.mode`
/// (`entries` takes `"*"` or a list of ids):
/// ```json
/// {
///   "feature": {
///     "db_branches": { "entries": "*", "copy": { "mode": "schema" } }
///   }
/// }
/// ```
///
/// Every entry, with the `orders-pg` entry running these migrations instead of its own (any
/// flavor of [`feature.db_branches[].migrations`](#feature-db_branches-sql-migrations) that the
/// entry's database runs):
/// ```json
/// {
///   "feature": {
///     "db_branches": {
///       "entries": "*",
///       "migrations": { "orders-pg": { "flavor": "flyway", "path": "./migrations" } }
///     }
///   }
/// }
/// ```
///
/// When the workload has exactly one SQL entry, `migrations` can be the migrations object
/// itself, without the entry id. ClickHouse entries count only when the workload has no other SQL
/// entry:
/// ```json
/// {
///   "feature": {
///     "db_branches": {
///       "entries": "*",
///       "migrations": { "flavor": "flyway", "path": "./migrations" }
///     }
///   }
/// }
/// ```
///
/// With `"*"` or a list of ids the operator resolves the entries, and sessions started under
/// the same key that point at the same entry share one branch (its id is the entry id plus the
/// key). An id that matches no entry fails the session, naming the ids the workload has; a
/// workload with no `dbBranches` gives no branches and the session continues, unless it
/// requests `migrations` (see below). An operator that cannot resolve entries fails the
/// session before it starts. Inline definitions always win: with them, any `dbBranches` on
/// the workload are ignored with a warning.
///
/// A requested `copy.mode` replaces only the `copy.mode` of each entry, and only for the entry's
/// own database: the rest of its `copy` block and its additional databases stay as the entry
/// defines them. From operator 3.250.0, a mode of `empty` also leaves out the `tables` or
/// `collections` of an entry whose own mode is another one. The operator refuses a mode missing
/// from the entry's `copy.allowedModes`, and ignores it for generic entries, which have no copy
/// modes.
///
/// Requested `migrations` replace the `migrations` of the entries they name, and only of those.
/// A key that names no requested entry, or one whose engine runs no migrations, fails the session
/// and lists the requested entries; so does the form without an entry id when the requested
/// entries hold no SQL entry or more than one. A workload with no `dbBranches` fails the session
/// too when `migrations` are set, since no entry is there to run them on.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize)]
#[serde(untagged)]
pub enum DatabaseBranchesConfig {
    /// Branches defined in this config.
    Inline(Vec<DatabaseBranchConfig>),
    /// `"*"` or a list of entry ids, optionally with a copy mode, resolved by the operator
    /// against the target's `MirrordSplitConfig`.
    FromSplitConfig(SplitConfigRequest),
}

/// Dispatches on the value's shape by hand instead of `#[serde(untagged)]`: an untagged enum
/// reports a typo inside an inline entry as "data did not match any variant", losing serde's
/// "unknown field `foo`, expected one of ..." that tells the user what to fix. Here a list
/// holding anything but strings is parsed as inline entries directly, so that message
/// survives. An empty list is an empty inline list, never an empty id list.
impl<'de> Deserialize<'de> for DatabaseBranchesConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(star) if star == "*" => {
                Ok(Self::FromSplitConfig(SplitConfigRequest::Entries(
                    SplitConfigDbBranches::All(AllSplitConfigDbBranches::All),
                )))
            }
            serde_json::Value::Array(items)
                if items.is_empty().not() && items.iter().all(serde_json::Value::is_string) =>
            {
                let ids = items
                    .into_iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect();
                Ok(Self::FromSplitConfig(SplitConfigRequest::Entries(
                    SplitConfigDbBranches::Ids(ids),
                )))
            }
            // Only an object with `entries` is the object form, so a single inline entry written
            // without its list still gets the message naming every form.
            value @ serde_json::Value::Object(_) if value.get("entries").is_some() => {
                serde_json::from_value(value)
                    .map(|request| Self::FromSplitConfig(SplitConfigRequest::Object(request)))
                    .map_err(D::Error::custom)
            }
            value @ serde_json::Value::Array(_) => serde_json::from_value(value)
                .map(Self::Inline)
                .map_err(D::Error::custom),
            other => Err(D::Error::custom(format!(
                "expected `\"*\"`, a list of MirrordSplitConfig entry ids, an object with \
                 `entries`, or a list of branch definitions, got {other}"
            ))),
        }
    }
}

/// <!--${internal}-->
/// Which `dbBranches` entries of the target's `MirrordSplitConfig` a session asks for:
/// `"*"` for all of them, or a list of entry ids.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SplitConfigDbBranches {
    /// Every entry.
    All(AllSplitConfigDbBranches),
    /// The entries with these ids.
    Ids(Vec<String>),
}

/// <!--${internal}-->
/// The literal `"*"`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize, Default)]
pub enum AllSplitConfigDbBranches {
    #[serde(rename = "*")]
    #[default]
    All,
}

/// <!--${internal}-->
/// A session's request for `dbBranches` entries of the target's `MirrordSplitConfig`: just the
/// entries, or the entries with settings that replace each one's own.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize)]
#[serde(untagged)]
pub enum SplitConfigRequest {
    /// `"*"` or a list of entry ids.
    Entries(SplitConfigDbBranches),
    /// `{ "entries": ..., "copy": { "mode": ... }, "migrations": ... }`.
    Object(SplitConfigRequestObject),
}

/// <!--${internal}-->
/// The object form of [`SplitConfigRequest`].
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitConfigRequestObject {
    /// `"*"` or a list of entry ids.
    pub entries: SplitConfigDbBranches,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<SplitConfigCopy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrations: Option<SplitConfigMigrations>,
}

/// <!--${internal}-->
/// How the requested entries are seeded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitConfigCopy {
    /// Replaces each entry's `copy.mode`.
    pub mode: BranchCopyMode,
}

/// <!--${internal}-->
/// Migrations that replace the `migrations` of requested SQL entries.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize)]
#[serde(untagged)]
pub enum SplitConfigMigrations {
    /// The migrations of the only SQL entry the session gets.
    Only(SqlBranchMigrationsConfig),
    /// Migrations keyed by entry id.
    ByEntry(BTreeMap<String, SqlBranchMigrationsConfig>),
}

/// Tells the two forms apart by `flavor`, which every migrations object has and an entry id map
/// holds only as a key with an object value. An untagged enum would report a typo in either form
/// as "data did not match any variant", losing serde's message naming the field to fix.
impl<'de> Deserialize<'de> for SplitConfigMigrations {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value
            .get("flavor")
            .is_some_and(serde_json::Value::is_string)
        {
            serde_json::from_value(value)
                .map(Self::Only)
                .map_err(D::Error::custom)
        } else {
            serde_json::from_value(value)
                .map(Self::ByEntry)
                .map_err(D::Error::custom)
        }
    }
}

impl SplitConfigRequest {
    /// A request for `entries`, with the copy mode and the migrations that replace the entries'
    /// own. With neither it is the plain `"*"` / ids form, which older mirrord versions read
    /// too.
    pub fn new(
        entries: SplitConfigDbBranches,
        copy_mode: Option<BranchCopyMode>,
        migrations: Option<SplitConfigMigrations>,
    ) -> Self {
        if copy_mode.is_none() && migrations.is_none() {
            return Self::Entries(entries);
        }
        Self::Object(SplitConfigRequestObject {
            entries,
            copy: copy_mode.map(|mode| SplitConfigCopy { mode }),
            migrations,
        })
    }

    /// This request, with `migrations` replacing those of the entries they name.
    pub fn with_migrations(self, migrations: SplitConfigMigrations) -> Self {
        let (entries, copy) = match self {
            Self::Entries(entries) => (entries, None),
            Self::Object(request) => (request.entries, request.copy),
        };
        Self::Object(SplitConfigRequestObject {
            entries,
            copy,
            migrations: Some(migrations),
        })
    }

    /// The entries asked for.
    pub fn entries(&self) -> &SplitConfigDbBranches {
        match self {
            Self::Entries(entries) => entries,
            Self::Object(request) => &request.entries,
        }
    }

    /// The copy mode replacing each entry's own, if any.
    pub fn copy_mode(&self) -> Option<BranchCopyMode> {
        match self {
            Self::Entries(_) => None,
            Self::Object(request) => request.copy.map(|copy| copy.mode),
        }
    }

    /// The migrations replacing those of some entries, if any.
    pub fn migrations(&self) -> Option<&SplitConfigMigrations> {
        match self {
            Self::Entries(_) => None,
            Self::Object(request) => request.migrations.as_ref(),
        }
    }
}

impl Default for DatabaseBranchesConfig {
    fn default() -> Self {
        Self::Inline(Vec::new())
    }
}

impl SplitConfigDbBranches {
    /// Entry ids a list form asks for; empty for `"*"`.
    pub fn ids(&self) -> &[String] {
        match self {
            Self::All(_) => &[],
            Self::Ids(ids) => ids,
        }
    }

    /// `"*"`: every entry.
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All(_))
    }
}

impl DatabaseBranchesConfig {
    /// The branches defined inline. Empty until a `"*"` / ids request has been resolved
    /// through the operator and written back with [`Self::set_inline`].
    pub fn inline(&self) -> &[DatabaseBranchConfig] {
        match self {
            Self::Inline(branches) => branches,
            Self::FromSplitConfig(_) => &[],
        }
    }

    /// The inline branches, for in-place edits. `None` for an unresolved request.
    pub fn inline_mut(&mut self) -> Option<&mut Vec<DatabaseBranchConfig>> {
        match self {
            Self::Inline(branches) => Some(branches),
            Self::FromSplitConfig(_) => None,
        }
    }

    /// Iterates the inline branches.
    pub fn iter(&self) -> std::slice::Iter<'_, DatabaseBranchConfig> {
        self.inline().iter()
    }

    /// The request to resolve against the target's `MirrordSplitConfig`, if this config asks
    /// for one instead of defining branches inline.
    pub fn split_config_request(&self) -> Option<&SplitConfigRequest> {
        match self {
            Self::FromSplitConfig(request) => Some(request),
            Self::Inline(_) => None,
        }
    }

    /// Replaces whatever this config holds with resolved inline branches, so every later
    /// reader (branch creation, portforwards, the internal proxy) sees concrete entries.
    pub fn set_inline(&mut self, branches: Vec<DatabaseBranchConfig>) {
        *self = Self::Inline(branches);
    }

    /// `true` when the session asks for no branches at all: no inline entries and no entry
    /// ids. `"*"` is never empty, since only the operator knows what it expands to.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Inline(branches) => branches.is_empty(),
            Self::FromSplitConfig(request) => match request.entries() {
                SplitConfigDbBranches::Ids(ids) => ids.is_empty(),
                SplitConfigDbBranches::All(_) => false,
            },
        }
    }

    /// `true` when at least one inline branch is provisioned by the operator. Local Redis
    /// branches are not: mirrord runs them on the user's machine, so a config holding only
    /// those asks the operator for nothing. A `"*"` / ids request is `false` too, since it
    /// holds no branches until the operator's lookup resolves it.
    pub fn any_provisioned_by_operator(&self) -> bool {
        self.iter().any(|branch| branch.base().is_some())
    }

    /// Counts branches matching a predicate. The building block for the usage
    /// analytics counters in [`CollectAnalytics`], so each new counter is one
    /// `count_branches` call instead of its own iteration method.
    fn count_branches(&self, matcher: impl Fn(&DatabaseBranchConfig) -> bool) -> usize {
        self.iter().filter(|db| matcher(db)).count()
    }

    /// Verifies invariants that span individual branch configs (e.g. `ttl_secs`/`ttl_mins`
    /// mutual exclusion).
    pub fn verify(&self, context: &mut config::ConfigContext) -> Result<(), ConfigError> {
        if let Some(SplitConfigDbBranches::Ids(ids)) =
            self.split_config_request().map(SplitConfigRequest::entries)
        {
            let mut seen = std::collections::BTreeSet::new();
            for id in ids {
                if id.is_empty() {
                    return Err(ConfigError::InvalidValue {
                        name: "feature.db_branches".into(),
                        provided: String::new(),
                        error: "an entry id must not be empty; use `\"*\"` for every entry".into(),
                    });
                }
                if !seen.insert(id) {
                    return Err(ConfigError::InvalidValue {
                        name: "feature.db_branches".into(),
                        provided: id.clone(),
                        error: "the same entry id is listed twice".into(),
                    });
                }
            }
        }

        for branch in self.iter() {
            // Param sources are shared by every engine, so they are checked here rather than
            // in each engine's own verify.
            for params in branch.connection_params().into_iter().chain(
                branch
                    .additional_connections()
                    .filter_map(ConnectionSource::params),
            ) {
                for source in params.all_sources() {
                    source.verify()?;
                }
            }
            for source in branch.url_sources() {
                source.verify()?;
            }
            if let Some(field) = branch
                .iam_auth()
                .and_then(IamAuthConfig::ssm_parameter_field)
            {
                return Err(ConfigError::Conflict(format!(
                    "`feature.db_branches[].iam_auth.{field}` is an `aws_ssm_parameter` source, \
                     but IAM credentials are read from the target pod's env only; use \
                     `{{ \"type\": \"env\", \"variable\": ... }}` instead."
                )));
            }

            match branch {
                // Generic and Redis branches layer flavor rules on top of the shared ones -
                // and generic's image/version messages have to win over the shared ones - so
                // they verify themselves end to end.
                DatabaseBranchConfig::Generic(cfg) => cfg.verify(context)?,
                // MongoDB accepts only a subset of the shared `iam_auth` types, so it layers
                // that rule on top of the shared ones.
                DatabaseBranchConfig::Mongodb(cfg) => {
                    branch.verify_shared()?;

                    if matches!(cfg.iam_auth, Some(IamAuthConfig::GcpCloudSql { .. })) {
                        return Err(ConfigError::Conflict(
                            "`feature.db_branches[].iam_auth` with `type: gcp_cloud_sql` is not \
                             supported for MongoDB branches; only `aws_rds` (MONGODB-AWS) is."
                                .to_owned(),
                        ));
                    }
                }
                DatabaseBranchConfig::Redis(cfg) => match &**cfg {
                    RedisBranchConfig::Local(_) => {}
                    RedisBranchConfig::Remote(remote) => remote.verify()?,
                },
                // S3 accepts only the `bucket` param, which the shared checks know nothing
                // about.
                DatabaseBranchConfig::S3(cfg) => cfg.verify()?,
                // PostgreSQL can copy more databases into the same branch, which have to be
                // told apart from each other.
                DatabaseBranchConfig::Pg(cfg) => {
                    branch.verify_shared()?;
                    cfg.verify_additional_databases()?;
                }
                // The MySQL family can leave tables out of the copy, which must not contradict
                // the rest of the copy config.
                DatabaseBranchConfig::Mysql(cfg) => {
                    branch.verify_shared()?;
                    verify_exclude_tables(
                        branch.copy_mode(),
                        cfg.copy.exclude_tables(),
                        cfg.copy.tables(),
                    )?;
                }
                DatabaseBranchConfig::Mariadb(cfg) => {
                    branch.verify_shared()?;
                    verify_exclude_tables(
                        branch.copy_mode(),
                        cfg.copy.exclude_tables(),
                        cfg.copy.tables(),
                    )?;
                }
                // Same for turbopuffer's namespace/api_key/region params.
                DatabaseBranchConfig::Turbopuffer(cfg) => cfg.verify()?,
                other => other.verify_shared()?,
            }
        }

        Ok(())
    }
}

/// Rejects `exclude_tables` entries the copy could not act on: a pattern that matches every
/// table (the copy would copy nothing), an empty entry (nothing to match), a database-qualified
/// entry (the operator matches bare table names, so it would match nothing), and a table that is
/// both filtered through `tables` and left out. Patterns are matched against the `tables` keys
/// the way the operator matches them against the source tables: `*` any run of characters, `?`
/// one character, case-insensitive.
///
/// The match-all check only applies to the modes that copy tables (`schema`, `all`): `empty`
/// copies nothing beyond the filtered `tables`, which the overlap check already guards, so a
/// match-all entry there is harmless.
fn verify_exclude_tables(
    mode: Option<BranchCopyMode>,
    exclude_tables: &[String],
    tables: Option<&BTreeMap<String, BranchItemCopyConfig>>,
) -> Result<(), ConfigError> {
    let copies_tables = mode.is_some_and(|mode| mode != BranchCopyMode::Empty);

    for pattern in exclude_tables {
        if pattern.is_empty() {
            return Err(ConfigError::Conflict(
                "`feature.db_branches[].copy.exclude_tables` has an empty entry; name a table \
                 or give a `*`/`?` pattern, such as `staging_*`."
                    .to_owned(),
            ));
        }

        if pattern.contains('.') {
            return Err(ConfigError::Conflict(format!(
                "`feature.db_branches[].copy.exclude_tables` has the entry `{pattern}`, which \
                 has a `.`; entries are bare table names of the database being copied, so drop \
                 the database prefix, such as `staging_*`. For a table with a `.` in its name, \
                 use `?` in its place."
            )));
        }

        if copies_tables && matches_every_table(pattern) {
            return Err(ConfigError::Conflict(format!(
                "`feature.db_branches[].copy.exclude_tables` has the entry `{pattern}`, which \
                 matches every table, so the copy would copy nothing; narrow it to the tables to \
                 leave out, such as `staging_*`, or drop the copy by using `mode: empty`."
            )));
        }

        let matcher = WildMatch::new_case_insensitive(pattern);
        if let Some(table) = tables
            .into_iter()
            .flat_map(BTreeMap::keys)
            .find(|table| matcher.matches(table))
        {
            return Err(ConfigError::Conflict(format!(
                "`feature.db_branches[].copy.exclude_tables` entry `{pattern}` matches `{table}`, \
                 which `copy.tables` also lists; a table cannot be both copied with a filter and \
                 left out, so remove it from one of the two."
            )));
        }
    }

    Ok(())
}

/// Whether a `*`/`?` pattern matches every table name. Any mix of the two wildcards with at least
/// one `*` does (`*`, `**`, `*?`, `?*`, `*?*`); `?` alone only matches names of that exact
/// length, so `??` does not count.
fn matches_every_table(pattern: &str) -> bool {
    pattern.contains('*') && pattern.chars().all(|c| c == '*' || c == '?')
}

/// Engine-agnostic seeding mode of a branch: what a split-config request asks for, and what usage
/// analytics count. Engines without copy modes (generic, local Redis) have none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, JsonSchema, Serialize, Deserialize, IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum BranchCopyMode {
    Empty,
    Schema,
    All,
}

/// Why a branch needs the target pod, see [`DatabaseBranchConfig::target_pod_need`]. Each case
/// gets its own advice: a pod-bound value can be sourced from somewhere else, IAM auth can be
/// dropped for credentials in a Secret, an engine that reads the pod itself cannot run without a
/// target at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPodNeed {
    /// A connection value is read off the pod, or a secret manager source borrows its cloud
    /// identity.
    ConnectionValues,
    /// `iam_auth` runs the branch pod under the target pod's service account. The values may
    /// already be Secrets, so only dropping `iam_auth` or setting a target helps.
    IamAuth,
    /// The engine itself reads the pod, so only setting a target helps.
    Engine,
}

/// The `migrations` field of a [`DatabaseBranchConfig`] borrowed with `$borrow` (`&` or `&mut`),
/// `None` for the flavors that run no migrations. [`DatabaseBranchConfig::migrations`] and
/// [`DatabaseBranchConfig::migrations_mut`] both expand it, so the flavors that run migrations
/// are listed once.
macro_rules! sql_migrations_slot {
    ($config:expr, $($borrow:tt)+) => {
        match $config {
            DatabaseBranchConfig::Clickhouse(cfg) => Some($($borrow)+ cfg.migrations),
            DatabaseBranchConfig::Cockroachdb(cfg) => Some($($borrow)+ cfg.migrations),
            DatabaseBranchConfig::Mariadb(cfg) => Some($($borrow)+ cfg.migrations),
            DatabaseBranchConfig::Mssql(cfg) => Some($($borrow)+ cfg.migrations),
            DatabaseBranchConfig::Mysql(cfg) => Some($($borrow)+ cfg.migrations),
            DatabaseBranchConfig::Pg(cfg) => Some($($borrow)+ cfg.migrations),
            DatabaseBranchConfig::Dynamodb(_)
            | DatabaseBranchConfig::Generic(_)
            | DatabaseBranchConfig::Mongodb(_)
            | DatabaseBranchConfig::Redis(_)
            | DatabaseBranchConfig::S3(_)
            | DatabaseBranchConfig::Spanner(_)
            | DatabaseBranchConfig::Turbopuffer(_) => None,
        }
    };
}

impl DatabaseBranchConfig {
    /// The fields every branch shares, when the variant has them. Local Redis branches don't -
    /// mirrord runs them itself, so they never reach the operator and carry only an `id`.
    pub fn base(&self) -> Option<&BranchBaseConfig> {
        match self {
            DatabaseBranchConfig::Clickhouse(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Cockroachdb(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Dynamodb(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Generic(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Mariadb(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Mongodb(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Mssql(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Mysql(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Pg(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Redis(cfg) => match &**cfg {
                RedisBranchConfig::Local(_) => None,
                RedisBranchConfig::Remote(remote) => Some(&remote.base),
            },
            DatabaseBranchConfig::S3(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Spanner(cfg) => Some(&cfg.base),
            DatabaseBranchConfig::Turbopuffer(cfg) => Some(&cfg.base),
        }
    }

    /// The image settings of this branch's pod, for the flavors the operator spawns in the
    /// cluster. [`None`] for flavors that have no pod of their own.
    pub fn pod(&self) -> Option<&BranchPodConfig> {
        match self {
            DatabaseBranchConfig::Clickhouse(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Cockroachdb(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Dynamodb(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Generic(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Mariadb(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Mongodb(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Mssql(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Mysql(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Pg(cfg) => Some(&cfg.pod),
            DatabaseBranchConfig::Redis(cfg) => match &**cfg {
                RedisBranchConfig::Local(_) => None,
                RedisBranchConfig::Remote(remote) => Some(&remote.pod),
            },
            // An S3 branch is a bucket in the provider's cloud, not a server mirrord runs.
            DatabaseBranchConfig::S3(_) => None,
            DatabaseBranchConfig::Spanner(cfg) => Some(&cfg.pod),
            // A turbopuffer branch is a namespace in turbopuffer's cloud.
            DatabaseBranchConfig::Turbopuffer(_) => None,
        }
    }

    /// The source database this branch is made from, for the connection-based flavors.
    /// [`None`] for flavors that locate their source some other way.
    pub fn database(&self) -> Option<&DatabaseSourceConfig> {
        match self {
            DatabaseBranchConfig::Clickhouse(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Cockroachdb(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Dynamodb(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Generic(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Mariadb(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Mongodb(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Mssql(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Mysql(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Pg(cfg) => Some(&cfg.database),
            DatabaseBranchConfig::Redis(cfg) => match &**cfg {
                RedisBranchConfig::Local(_) => None,
                RedisBranchConfig::Remote(remote) => Some(&remote.database),
            },
            // An S3 branch has no server hosting many databases; its source is a single
            // bucket, located by the `bucket` param of `S3BranchConfig::source`.
            DatabaseBranchConfig::S3(_) => None,
            DatabaseBranchConfig::Spanner(cfg) => Some(&cfg.database),
            // Same for a turbopuffer branch: one namespace, located by the `namespace`
            // param of `TurbopufferBranchConfig::source`.
            DatabaseBranchConfig::Turbopuffer(_) => None,
        }
    }

    /// [`Self::database`], for the operator client rewriting literal connection values into
    /// Secret references before the config leaves the machine.
    pub fn database_mut(&mut self) -> Option<&mut DatabaseSourceConfig> {
        match self {
            DatabaseBranchConfig::Clickhouse(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Cockroachdb(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Dynamodb(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Generic(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Mariadb(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Mongodb(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Mssql(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Mysql(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Pg(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Redis(cfg) => match &mut **cfg {
                RedisBranchConfig::Local(_) => None,
                RedisBranchConfig::Remote(remote) => Some(&mut remote.database),
            },
            DatabaseBranchConfig::S3(_) => None,
            DatabaseBranchConfig::Spanner(cfg) => Some(&mut cfg.database),
            DatabaseBranchConfig::Turbopuffer(_) => None,
        }
    }

    /// The schema migrations to run once the branch is up, for the SQL flavors that support
    /// them.
    pub fn migrations(&self) -> Option<&SqlBranchMigrationsConfig> {
        sql_migrations_slot!(self, &).and_then(Option::as_ref)
    }

    /// The `migrations` slot of the SQL flavors that support them, `None` for the others.
    pub fn migrations_mut(&mut self) -> Option<&mut Option<SqlBranchMigrationsConfig>> {
        sql_migrations_slot!(self, &mut)
    }

    /// Whether the flavor takes `migrations`, set or not.
    pub fn supports_migrations(&self) -> bool {
        sql_migrations_slot!(self, &).is_some()
    }

    /// Checks [`Self::migrations`] against the branch's database, as config verification does.
    pub fn verify_migrations(&self) -> Result<(), ConfigError> {
        let Some((migrations, database)) = self.migrations().zip(self.database()) else {
            return Ok(());
        };

        // Neither Flyway nor Liquibase connects to ClickHouse without a community plugin, which
        // the operator's default images don't carry.
        if matches!(self, Self::Clickhouse(_))
            && !matches!(migrations, SqlBranchMigrationsConfig::Container { .. })
        {
            return Err(ConfigError::Conflict(
                "`feature.db_branches[].migrations` on a ClickHouse branch supports only \
                 `flavor: container`. Set it, with an `image` that runs your migration tool."
                    .to_owned(),
            ));
        }

        migrations.verify(database)
    }

    /// Verifies the field groups this branch shares with the others. Flavors with rules of
    /// their own call this from their own `verify` instead.
    fn verify_shared(&self) -> Result<(), ConfigError> {
        if let Some(base) = self.base() {
            base.verify()?;
        }

        if let Some(pod) = self.pod() {
            pod.verify()?;
        }

        self.verify_migrations()
    }

    /// The table names and `*`/`?` patterns the copy leaves out. Only the MySQL family takes
    /// them; every other engine copies all of its tables. The match is exhaustive on purpose:
    /// the operator feature gate in the CLI reads this, so an engine gaining the field has to
    /// show up here instead of silently bypassing the gate.
    pub fn exclude_tables(&self) -> &[String] {
        match self {
            DatabaseBranchConfig::Mariadb(cfg) => cfg.copy.exclude_tables(),
            DatabaseBranchConfig::Mysql(cfg) => cfg.copy.exclude_tables(),
            DatabaseBranchConfig::Clickhouse(_)
            | DatabaseBranchConfig::Cockroachdb(_)
            | DatabaseBranchConfig::Dynamodb(_)
            | DatabaseBranchConfig::Generic(_)
            | DatabaseBranchConfig::Mongodb(_)
            | DatabaseBranchConfig::Mssql(_)
            | DatabaseBranchConfig::Pg(_)
            | DatabaseBranchConfig::Redis(_)
            | DatabaseBranchConfig::S3(_)
            | DatabaseBranchConfig::Spanner(_)
            | DatabaseBranchConfig::Turbopuffer(_) => &[],
        }
    }

    /// The engine-agnostic copy mode of this branch, or [`None`] for engines that
    /// have no copy modes (generic, local Redis).
    pub fn copy_mode(&self) -> Option<BranchCopyMode> {
        let mode = match self {
            DatabaseBranchConfig::Clickhouse(cfg) => match cfg.copy {
                ClickhouseBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                ClickhouseBranchCopyConfig::Schema { .. } => BranchCopyMode::Schema,
                ClickhouseBranchCopyConfig::All => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Cockroachdb(cfg) => match cfg.copy {
                CockroachdbBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                CockroachdbBranchCopyConfig::Schema { .. } => BranchCopyMode::Schema,
                CockroachdbBranchCopyConfig::All => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Dynamodb(cfg) => match cfg.copy {
                DynamodbBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                DynamodbBranchCopyConfig::All { .. } => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Generic(_) => return None,
            DatabaseBranchConfig::Mariadb(cfg) => match cfg.copy {
                MariadbBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                MariadbBranchCopyConfig::Schema { .. } => BranchCopyMode::Schema,
                MariadbBranchCopyConfig::All { .. } => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Mongodb(cfg) => match cfg.copy {
                MongodbBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                MongodbBranchCopyConfig::All { .. } => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Mssql(cfg) => match cfg.copy {
                MssqlBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                MssqlBranchCopyConfig::Schema { .. } => BranchCopyMode::Schema,
                MssqlBranchCopyConfig::All => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Mysql(cfg) => match cfg.copy {
                MysqlBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                MysqlBranchCopyConfig::Schema { .. } => BranchCopyMode::Schema,
                MysqlBranchCopyConfig::All { .. } => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Pg(cfg) => cfg.copy.mode(),
            DatabaseBranchConfig::Redis(cfg) => match &**cfg {
                RedisBranchConfig::Local(_) => return None,
                RedisBranchConfig::Remote(remote) => match remote.copy {
                    RedisBranchCopyConfig::Empty => BranchCopyMode::Empty,
                    RedisBranchCopyConfig::All { .. } => BranchCopyMode::All,
                },
            },
            DatabaseBranchConfig::S3(cfg) => match cfg.copy {
                S3BranchCopyConfig::Empty => BranchCopyMode::Empty,
                S3BranchCopyConfig::All { .. } => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Spanner(cfg) => match cfg.copy {
                SpannerBranchCopyConfig::Empty { .. } => BranchCopyMode::Empty,
                SpannerBranchCopyConfig::Schema { .. } => BranchCopyMode::Schema,
                SpannerBranchCopyConfig::All => BranchCopyMode::All,
            },
            DatabaseBranchConfig::Turbopuffer(cfg) => match cfg.copy {
                TurbopufferBranchCopyConfig::Empty => BranchCopyMode::Empty,
                TurbopufferBranchCopyConfig::All => BranchCopyMode::All,
            },
        };

        Some(mode)
    }

    /// The individual connection params of this branch, when its source is
    /// declared as params rather than a URL.
    fn connection_params(&self) -> Option<&ConnectionParamsVars> {
        match self {
            // S3 and turbopuffer branches are always params-shaped; a bucket or a namespace
            // has no connection URL.
            DatabaseBranchConfig::S3(cfg) => Some(&cfg.source.params),
            DatabaseBranchConfig::Turbopuffer(cfg) => Some(&cfg.source.params),
            other => other.database()?.connection.params(),
        }
    }

    /// True when this branch runs Liquibase migrations. The CLI uses it to refuse the config on
    /// an operator that predates the flavor.
    pub fn uses_liquibase_migrations(&self) -> bool {
        matches!(
            self.migrations(),
            Some(SqlBranchMigrationsConfig::Liquibase { .. })
        )
    }

    /// True when this branch uploads a local directory into a `container` migration. The CLI uses
    /// it to refuse the config on an operator that predates the upload.
    pub fn uploads_container_migrations(&self) -> bool {
        matches!(
            self.migrations(),
            Some(SqlBranchMigrationsConfig::Container { path: Some(_), .. })
        )
    }

    /// True when this branch's connection params declare a `url` base. The CLI uses it to
    /// refuse the config on an operator that predates the param.
    pub fn uses_url_param(&self) -> bool {
        self.all_connection_params()
            .any(|params| params.url.is_some())
    }

    /// True when any of this branch's connection params is a `configmap` source. The CLI uses
    /// it to refuse the config on an operator that predates the source kind.
    pub fn uses_config_map_source(&self) -> bool {
        self.all_connection_params().any(|params| {
            params
                .all_sources()
                .any(|source| matches!(source, ParamSource::ConfigMap { .. }))
        })
    }

    /// True when the operator runs a pod for this branch, which is when it has [pod
    /// settings](Self::pod). S3 and turbopuffer branches have none: the operator clones a bucket
    /// or a namespace through the provider's API and reads the connection values itself, under
    /// its own cloud identity. A local Redis branch has none either, and never reaches the
    /// operator.
    ///
    /// Mirrors `BranchRuntime` in `operator-db-branching` (`Pod` against `External`), which
    /// decides the same thing for the operator's own targetless check. The two must stay in
    /// sync: an engine the operator provisions without a pod has to be pod-less here too, or
    /// the CLI refuses a branch the operator would provision.
    pub fn runs_branch_pod(&self) -> bool {
        self.pod().is_some()
    }

    /// Why this branch cannot be provisioned without the target pod, or `None` when it can. A
    /// session without a target has no pod, so the CLI refuses such a branch for it before
    /// creating anything; the operator applies the same rule to CRs created some other way
    /// (`targetless_refusal` in `operator-db-branching`), so both sides agree.
    ///
    /// Literal values, Secrets and ConfigMaps named directly resolve without a pod. Checked,
    /// first match wins:
    /// - an engine that reads the pod itself: Spanner finds the database it copies from through
    ///   the app's emulator-host var on the pod and signs in with the pod's Google credentials,
    ///   so no connection value lifts the need
    /// - a value read from the pod: its env, `envFrom`, or a ConfigMap found through one of its
    ///   volumes
    /// - its service account and AWS env, only for an engine that [runs a branch
    ///   pod](Self::runs_branch_pod): that pod fetches secret manager sources and signs IAM auth
    ///   under the target's cloud identity. A pod-less branch has the operator fetch them under
    ///   its own identity, target or not, so they never count against it
    ///
    /// A `configmap` source without a locator of its own is not counted: it falls back to the
    /// branch profile's `sourceConfigMap`, which the CLI cannot see. The operator refuses it when
    /// that locator is a pod volume, see [`Self::relies_on_profile_source_config_map`].
    pub fn target_pod_need(&self) -> Option<TargetPodNeed> {
        if matches!(self, DatabaseBranchConfig::Spanner(_)) {
            return Some(TargetPodNeed::Engine);
        }

        let borrows_pod_identity = self.runs_branch_pod();
        let params_need_pod = self.all_connection_params().any(|params| {
            params.all_sources().any(|source| match source {
                ParamSource::Variable(_)
                | ParamSource::Pattern { .. }
                | ParamSource::Env { value: None, .. }
                | ParamSource::ConfigMap {
                    config_map: Some(ConfigMapRef::Volume { .. }),
                    ..
                } => true,
                ParamSource::GcpSecretManager { .. }
                | ParamSource::AwsSecretsManager { .. }
                | ParamSource::AwsSsmParameter { .. } => borrows_pod_identity,
                ParamSource::Secret { .. }
                | ParamSource::Env { value: Some(_), .. }
                | ParamSource::ConfigMap { .. } => false,
            })
        });
        // A bare `"url": "DATABASE_URL"` names a target env var too.
        let flat_urls_need_pod = self
            .all_connections()
            .any(|connection| matches!(connection, ConnectionSource::FlatUrl { .. }));
        let urls_need_pod = self.url_sources().any(|url| match url {
            TargetEnvironmentVariableSource::Env { value: None, .. }
            | TargetEnvironmentVariableSource::EnvFrom { .. } => true,
            TargetEnvironmentVariableSource::GcpSecretManager { .. }
            | TargetEnvironmentVariableSource::AwsSecretsManager { .. }
            | TargetEnvironmentVariableSource::AwsSsmParameter { .. } => borrows_pod_identity,
            TargetEnvironmentVariableSource::Env { value: Some(_), .. }
            | TargetEnvironmentVariableSource::Secret { .. } => false,
        });
        if params_need_pod || flat_urls_need_pod || urls_need_pod {
            return Some(TargetPodNeed::ConnectionValues);
        }
        (borrows_pod_identity && self.iam_auth().is_some()).then_some(TargetPodNeed::IamAuth)
    }

    /// True when a `configmap` param source has no locator of its own, so the ConfigMap comes
    /// from the branch profile's `sourceConfigMap`. Only a branch pod has a profile, and the CLI
    /// cannot see it: when its locator is a pod volume, the operator refuses the branch without
    /// a target, but only once `start` has created it. [`Self::target_pod_need`] lets such a
    /// source through, so a preview without a target warns about it instead.
    pub fn relies_on_profile_source_config_map(&self) -> bool {
        self.runs_branch_pod()
            && self.all_connection_params().any(|params| {
                params.all_sources().any(|source| {
                    matches!(
                        source,
                        ParamSource::ConfigMap {
                            config_map: None,
                            ..
                        }
                    )
                })
            })
    }

    /// True when a param or the `url` is read from AWS SSM Parameter Store. The CLI uses it to
    /// refuse the config on an operator that predates the source kind.
    pub fn uses_ssm_parameter_source(&self) -> bool {
        self.all_connection_params().any(|params| {
            params
                .all_sources()
                .any(|source| matches!(source, ParamSource::AwsSsmParameter { .. }))
        }) || self.url_sources().any(|source| {
            matches!(
                source,
                TargetEnvironmentVariableSource::AwsSsmParameter { .. }
            )
        })
    }

    /// True when a Google or AWS secret manager source (a param or the `url`) narrows the
    /// secret with `value_selector` or `value_pattern`. The CLI uses it to refuse the config
    /// on an operator that predates the extractors.
    pub fn uses_secret_manager_extractor(&self) -> bool {
        self.all_connection_params().any(|params| {
            params
                .all_sources()
                .any(ParamSource::extracts_from_secret_manager)
        }) || self
            .url_sources()
            .any(TargetEnvironmentVariableSource::extracts_from_secret_manager)
    }

    /// True for a remote Redis branch that runs as a one node Redis Cluster. The CLI uses it
    /// to refuse the config on an operator that predates cluster branches.
    pub fn uses_redis_cluster(&self) -> bool {
        match self {
            DatabaseBranchConfig::Redis(cfg) => match &**cfg {
                RedisBranchConfig::Remote(remote) => remote.cluster,
                RedisBranchConfig::Local(_) => false,
            },
            _ => false,
        }
    }

    /// The more databases a PostgreSQL branch copies next to its own. Empty for every other
    /// engine.
    fn iam_auth(&self) -> Option<&IamAuthConfig> {
        match self {
            DatabaseBranchConfig::Dynamodb(cfg) => cfg.iam_auth.as_ref(),
            DatabaseBranchConfig::Mariadb(cfg) => cfg.iam_auth.as_ref(),
            DatabaseBranchConfig::Mongodb(cfg) => cfg.iam_auth.as_ref(),
            DatabaseBranchConfig::Mysql(cfg) => cfg.iam_auth.as_ref(),
            DatabaseBranchConfig::Pg(cfg) => cfg.iam_auth.as_ref(),
            DatabaseBranchConfig::Clickhouse(_)
            | DatabaseBranchConfig::Cockroachdb(_)
            | DatabaseBranchConfig::Generic(_)
            | DatabaseBranchConfig::Mssql(_)
            | DatabaseBranchConfig::Redis(_)
            | DatabaseBranchConfig::S3(_)
            | DatabaseBranchConfig::Spanner(_)
            | DatabaseBranchConfig::Turbopuffer(_) => None,
        }
    }

    pub fn pg_additional_databases(&self) -> &[PgAdditionalDatabaseConfig] {
        match self {
            DatabaseBranchConfig::Pg(cfg) => &cfg.additional_databases,
            _ => &[],
        }
    }

    /// App connections of [`Self::pg_additional_databases`], which the operator redirects
    /// like the branch's own `connection`.
    fn additional_connections(&self) -> impl Iterator<Item = &ConnectionSource> {
        self.pg_additional_databases()
            .iter()
            .filter_map(|database| database.connection.as_ref())
    }

    /// The branch's own connection plus its additional databases' app connections. Capability
    /// gates look at all of them, since the operator resolves each.
    fn all_connections(&self) -> impl Iterator<Item = &ConnectionSource> {
        self.database()
            .map(|database| &database.connection)
            .into_iter()
            .chain(self.additional_connections())
    }

    /// Params of the branch's own connection (for S3 and turbopuffer, the only shape it has)
    /// plus those of its additional databases' app connections.
    fn all_connection_params(&self) -> impl Iterator<Item = &ConnectionParamsVars> {
        self.connection_params().into_iter().chain(
            self.additional_connections()
                .filter_map(ConnectionSource::params),
        )
    }

    /// Typed `url` sources of every connection in [`Self::all_connections`].
    fn url_sources(&self) -> impl Iterator<Item = &TargetEnvironmentVariableSource> {
        self.all_connections()
            .filter_map(ConnectionSource::url_source)
    }

    /// True when any of this branch's source values is read from a Kubernetes Secret or from
    /// Google Secret Manager rather than from the target pod's environment.
    fn uses_secret(&self) -> bool {
        match self {
            DatabaseBranchConfig::S3(cfg) => cfg.source.params.uses_secret(),
            DatabaseBranchConfig::Turbopuffer(cfg) => cfg.source.params.uses_secret(),
            other => other
                .database()
                .is_some_and(|database| database.connection.uses_secret()),
        }
    }

    /// Names of target-pod env vars that the operator uses to redirect this branch's
    /// connection. Locally overriding any of these (via `feature.env.override`) would
    /// fight the operator's redirection, so [`LayerConfig::verify`] rejects such configs.
    ///
    /// [`LayerConfig::verify`]: crate::LayerConfig::verify
    pub(crate) fn connection_env_keys(&self) -> Vec<&str> {
        let mut keys = Vec::new();

        match self {
            // The operator redirects only the host/port vars of a generic branch; the app's
            // other vars (user/password/database/extras) are deliberately left untouched.
            DatabaseBranchConfig::Generic(cfg) => cfg.collect_redirected_env_keys(&mut keys),
            // Spanner leaves the app's project/instance/database vars untouched; the operator
            // only injects the emulator host var, so that is the sole redirected key.
            DatabaseBranchConfig::Spanner(cfg) => keys.push(cfg.emulator_host.as_str()),
            // The bucket var is the one key an S3 branch has, and the operator repoints it at
            // the branch bucket. It lives in `extra`, which the shared collector skips.
            DatabaseBranchConfig::S3(cfg) => {
                for source in cfg.source.params.extra.values().flatten() {
                    source.collect_env_keys(&mut keys);
                }
            }
            // Only the namespace var is repointed; the API key and region are read, not
            // rewritten, so overriding them locally does not fight the operator.
            DatabaseBranchConfig::Turbopuffer(cfg) => {
                for source in cfg.namespace_sources() {
                    source.collect_env_keys(&mut keys);
                }
            }
            // A local Redis branch is redirected by the CLI rather than the operator, from
            // its own connection block.
            DatabaseBranchConfig::Redis(cfg) => match &**cfg {
                RedisBranchConfig::Local(local) => local.connection.collect_env_keys(&mut keys),
                RedisBranchConfig::Remote(remote) => {
                    remote.database.connection.collect_env_keys(&mut keys)
                }
            },
            other => {
                if let Some(database) = other.database() {
                    database.connection.collect_env_keys(&mut keys);
                }
                for connection in other.additional_connections() {
                    connection.collect_env_keys(&mut keys);
                }
            }
        };

        keys
    }
}

impl ConnectionSource {
    /// The individual params, when this source is params-shaped rather than a URL.
    pub(crate) fn params(&self) -> Option<&ConnectionParamsVars> {
        match self {
            Self::Params(config) => Some(&config.params),
            Self::Url { .. } | Self::FlatUrl { .. } => None,
        }
    }

    /// The typed source of a `{ "url": { "type": ... } }` connection.
    fn url_source(&self) -> Option<&TargetEnvironmentVariableSource> {
        match self {
            Self::Url { url } => Some(url),
            Self::FlatUrl { .. } | Self::Params(_) => None,
        }
    }

    pub(crate) fn collect_env_keys<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Url { url } => url.collect_env_keys(out),
            Self::FlatUrl { url, .. } => out.extend(url.iter().map(String::as_str)),
            Self::Params(config) => config.params.collect_env_keys(out),
        }
    }

    fn is_url(&self) -> bool {
        matches!(self, Self::Url { .. } | Self::FlatUrl { .. })
    }

    /// Env vars whose branch-side value names this connection's database: the URL, which
    /// carries the database in its path, and the `database` param. Connections to different
    /// databases on one branch cannot share such a var, since it can only name one of them.
    /// Host, port, user and password vars get the same branch-side value for every database
    /// on the branch pod, so they are not in this list.
    pub(crate) fn database_specific_env_keys(&self) -> Vec<&str> {
        let mut keys = Vec::new();
        match self {
            Self::Url { .. } | Self::FlatUrl { .. } => self.collect_env_keys(&mut keys),
            Self::Params(config) => [&config.params.url, &config.params.database]
                .into_iter()
                .flatten()
                .flatten()
                .for_each(|source| source.collect_env_keys(&mut keys)),
        }
        keys
    }

    /// Every env var this connection reads, engine-specific extras included.
    pub(crate) fn all_env_keys(&self) -> Vec<&str> {
        let mut keys = Vec::new();
        match self {
            Self::Url { .. } | Self::FlatUrl { .. } => self.collect_env_keys(&mut keys),
            Self::Params(config) => config
                .params
                .all_sources()
                .for_each(|source| source.collect_env_keys(&mut keys)),
        }
        keys
    }

    /// The source database a literal `value` names: the `database` param when its first source
    /// is a literal, else the path of a literal URL (`url` or the `url` param) when no
    /// `database` param is declared.
    ///
    /// The CLI moves literals into a Secret the operator never reads, so when the config sets
    /// no `name` the operator does not know the database and the app's branch URL falls back
    /// to the engine's default database (`postgres`) while the branch holds the real one.
    ///
    /// Only the first source counts, because it is the one the connection uses, and a declared
    /// `database` param overrides the URL's path. A name that depends on a non-literal source,
    /// or a percent-encoded path, yields `None`, leaving `name` unset as before.
    pub fn literal_database_name(&self) -> Option<&str> {
        fn first_literal(sources: &Option<SingleOrVec<ParamSource>>) -> Option<&str> {
            match sources.as_ref()?.0.first()? {
                ParamSource::Env {
                    value: Some(value), ..
                } => Some(value),
                _ => None,
            }
        }

        let url = match self {
            Self::Url {
                url:
                    TargetEnvironmentVariableSource::Env {
                        value: Some(value), ..
                    },
            } => value.as_str(),
            Self::Url { .. } | Self::FlatUrl { .. } => return None,
            Self::Params(config) if config.params.database.is_some() => {
                return first_literal(&config.params.database);
            }
            Self::Params(config) => first_literal(&config.params.url)?,
        };

        // Userinfo cannot hold a raw `/`, so the first `/` after the scheme ends the authority.
        let (_authority, path) = strip_jdbc_prefix(url)
            .split_once("://")?
            .1
            .split_once('/')?;
        path.split(['?', '#', '/'])
            .next()
            .filter(|name| !name.is_empty() && !name.contains('%'))
    }

    /// Literal `value`s this connection sets, as `(env var, value)`, extras included. The
    /// CLI moves them into one credential Secret keyed by env var name.
    pub(crate) fn literal_values(&self) -> Vec<(&str, &str)> {
        match self {
            Self::Url {
                url:
                    TargetEnvironmentVariableSource::Env {
                        variable,
                        value: Some(value),
                        ..
                    },
            } => vec![(variable.as_str(), value.as_str())],
            Self::Url { .. } | Self::FlatUrl { .. } => Vec::new(),
            Self::Params(config) => config
                .params
                .all_sources()
                .filter_map(|source| match source {
                    ParamSource::Env {
                        env_var_name,
                        value: Some(value),
                    } => Some((env_var_name.as_str(), value.as_str())),
                    _ => None,
                })
                .collect(),
        }
    }

    /// True when any connection value is read from a Kubernetes Secret or an
    /// external secret manager (GCP/AWS) rather than the target pod's environment.
    fn uses_secret(&self) -> bool {
        match self {
            Self::Url { url } => matches!(
                url,
                TargetEnvironmentVariableSource::Secret { .. }
                    | TargetEnvironmentVariableSource::GcpSecretManager { .. }
                    | TargetEnvironmentVariableSource::AwsSecretsManager { .. }
                    | TargetEnvironmentVariableSource::AwsSsmParameter { .. }
            ),
            Self::FlatUrl { .. } => false,
            Self::Params(config) => config.params.uses_secret(),
        }
    }
}

impl TargetEnvironmentVariableSource {
    /// Rejects a secret manager `url` source that sets both extractors.
    fn verify(&self) -> Result<(), ConfigError> {
        match self {
            Self::GcpSecretManager {
                secret_ref,
                value_selector,
                value_pattern,
                ..
            } => verify_single_extractor(
                &format!("`url` `gcp_secret_manager` source `{secret_ref}`"),
                value_selector.is_some(),
                value_pattern.is_some(),
            ),
            Self::AwsSecretsManager {
                secret_ref,
                value_selector,
                value_pattern,
                ..
            } => verify_single_extractor(
                &format!("`url` `aws_secrets_manager` source `{secret_ref}`"),
                value_selector.is_some(),
                value_pattern.is_some(),
            ),
            Self::AwsSsmParameter {
                parameter,
                value_selector,
                value_pattern,
                ..
            } => verify_single_extractor(
                &format!("`url` `aws_ssm_parameter` source `{parameter}`"),
                value_selector.is_some(),
                value_pattern.is_some(),
            ),
            Self::Env { .. } | Self::EnvFrom { .. } | Self::Secret { .. } => Ok(()),
        }
    }

    /// True for a secret manager `url` source that narrows the secret with `value_selector`
    /// or `value_pattern`.
    fn extracts_from_secret_manager(&self) -> bool {
        matches!(
            self,
            Self::GcpSecretManager { value_selector, value_pattern, .. }
                | Self::AwsSecretsManager { value_selector, value_pattern, .. }
                | Self::AwsSsmParameter { value_selector, value_pattern, .. }
                if value_selector.is_some() || value_pattern.is_some()
        )
    }

    fn collect_env_keys<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Env { variable, .. } | Self::EnvFrom { variable, .. } => out.push(variable),
            Self::Secret {
                env_var_name: Some(name),
                ..
            }
            | Self::GcpSecretManager {
                env_var_name: Some(name),
                ..
            }
            | Self::AwsSecretsManager {
                env_var_name: Some(name),
                ..
            }
            | Self::AwsSsmParameter {
                env_var_name: Some(name),
                ..
            } => out.push(name),
            Self::Secret {
                env_var_name: None, ..
            }
            | Self::GcpSecretManager {
                env_var_name: None, ..
            }
            | Self::AwsSecretsManager {
                env_var_name: None, ..
            }
            | Self::AwsSsmParameter {
                env_var_name: None, ..
            } => {}
        }
    }
}

impl ConnectionParamsVars {
    fn collect_env_keys<'a>(&'a self, out: &mut Vec<&'a str>) {
        [
            &self.url,
            &self.host,
            &self.port,
            &self.user,
            &self.password,
            &self.database,
        ]
        .iter()
        .filter_map(|t| t.as_ref())
        .flatten()
        .for_each(|var| var.collect_env_keys(out));
    }

    /// Every declared param source: the fixed slots plus the engine-specific extras.
    /// Unlike [`Self::collect_env_keys`], extras are included - they matter for
    /// analytics even though most of them are not redirected locally.
    fn all_sources(&self) -> impl Iterator<Item = &ParamSource> {
        [
            &self.url,
            &self.host,
            &self.port,
            &self.user,
            &self.password,
            &self.database,
        ]
        .into_iter()
        .filter_map(Option::as_ref)
        .chain(self.extra.values())
        .flat_map(|sources| sources.iter())
    }

    /// True when any param is read from a Kubernetes Secret or an external secret manager
    /// (GCP/AWS) rather than from the target pod's environment.
    fn uses_secret(&self) -> bool {
        self.all_sources().any(ParamSource::is_secret)
    }
}

/// Configuration for a database branch.
///
/// Example:
///
/// ```json
/// {
///   "id": "my-branch-db",
///   "name": "my-database-name",
///   "ttl_secs": 120,
///   "type": "mysql",
///   "version": "8.4",
///   "connection": {
///     "url": {
///       "type": "env",
///       "variable": "DB_CONNECTION_URL"
///     }
///   }
/// }
/// ```
///
/// The fields below are shared by every engine. Not every engine has every one of them: an
/// engine that mirrord does not spawn as a pod in the cluster takes no `image`/`version`, and
/// one that is not reached over a connection to a server hosting many databases takes no
/// `name` and locates its source its own way. Engine-specific fields (copy modes, `iam_auth`,
/// `connection_settings`, `emulator_host`) are documented under each `type`.
///
/// #### feature.db_branches[].id (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-id}
///
/// Users can choose to specify a unique `id`. This is useful for reusing or sharing
/// the same database branch among Kubernetes users.
///
/// #### feature.db_branches[].name (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-name}
///
/// When source database connection detail is not accessible to mirrord operator, users
/// can specify the database `name` so it is included in the connection options mirrord
/// uses as the override.
///
/// #### feature.db_branches[].ttl_secs (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-ttl_secs}
///
/// Mirrord operator starts counting the TTL when a branch is no longer used by any session.
/// The time-to-live (TTL) for the branch database is set to 300 seconds by default.
/// Users can set `ttl_secs` to customize this value according to their need. Please note
/// that longer TTL paired with frequent mirrord session turnover can result in increased
/// resource usage. Operators before 3.156.0 cap it at 15 minutes.
///
/// Mutually exclusive with [`ttl_mins`](#feature-db_branches-sql-ttl_mins).
///
/// #### feature.db_branches[].ttl_mins (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-ttl_mins}
///
/// Same as [`ttl_secs`](#feature-db_branches-sql-ttl_secs) but expressed in minutes.
///
/// Mutually exclusive with [`ttl_secs`](#feature-db_branches-sql-ttl_secs).
///
/// #### feature.db_branches[].creation_timeout_secs (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-creation_timeout_secs}
///
/// The timeout in seconds to wait for a database branch to become ready after creation.
/// Defaults to 60 seconds. Adjust this value based on your database size and cluster
/// performance. While the operator builds or pulls the copy-on-write snapshot a branch starts
/// from, mirrord keeps waiting past this timeout, which starts over for the rest of the start.
///
/// #### feature.db_branches[].version (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-version}
///
/// Mirrord operator uses a default version of the database image unless `version` is given.
///
/// Mutually exclusive with [`image`](#feature-db_branches-sql-image).
///
/// #### feature.db_branches[].image (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-image}
///
/// Full image reference for the branch database container, including the tag
/// (e.g. `registry.example.com/postgresql:15-partman`). Setting `image` overrides both the
/// operator's built-in default image and any registry configured cluster-wide by the operator
/// admin. Cluster admins can restrict which images are accepted with the per-database
/// `dbPod.allowedImages` list in the operator's Helm values; when that list is not set, any
/// image is allowed.
///
/// Mutually exclusive with [`version`](#feature-db_branches-sql-version), as the image
/// reference already carries the tag.
///
/// #### feature.db_branches[].profile (type: clickhouse, cockroachdb, dynamodb, generic, mariadb, mongodb, mssql, mysql, pg, redis, s3, spanner) {#feature-db_branches-sql-profile}
///
/// Name of an operator branch-config profile to use for this branch. Cluster admins can define
/// named profiles under the per-database `profiles` map in the operator's Helm values
/// (e.g. `redisBranchConfig.profiles`), each carrying its own pod settings such as TLS mode,
/// server arguments, pull secrets, and allowed images. When `profile` is not set, the
/// operator's default branch config applies. Referencing a profile the operator does not
/// define fails the branch with an error listing the available profiles.
///
/// ```json
/// { "type": "redis", "profile": "telapp", "connection": { "url": "REDIS_URL" } }
/// ```
///
/// #### feature.db_branches[].namespace (type: clickhouse, cockroachdb, dynamodb, generic, mariadb, mongodb, mssql, mysql, pg, redis, spanner) {#feature-db_branches-sql-namespace}
///
/// When `true`, the branch database runs in its own namespace named `mirrord-<key>`, where
/// `<key>` is the session [`key`](#key). The operator creates the namespace on first use,
/// copies the Secrets, ConfigMaps and service account the branch pod reads from the target's
/// namespace into it, and deletes the namespace once no branch runs there anymore. Every
/// branch started under the same key shares that namespace, which makes it easy to see and
/// clean up everything one key created.
///
/// A key with characters a namespace name cannot hold (uppercase letters, `_`, ...) is turned
/// into a valid name, with a short hash added to keep it unique. Set a `key` explicitly:
/// without one, every run gets a fresh key and with it a fresh namespace. Cloud workload
/// identity (GKE Workload Identity, AWS IRSA, EKS Pod Identity) is bound to a namespace, so
/// IAM authentication and secret manager sources need a binding for the `mirrord-<key>`
/// namespace too. Defaults to `false`.
///
/// ```json
/// { "type": "pg", "namespace": true, "connection": { "url": "DATABASE_URL" } }
/// ```
///
/// #### feature.db_branches[].connection (type: mysql, mariadb, pg, mongodb, mssql, redis) {#feature-db_branches-sql-connection}
///
/// `connection` describes how to get the connection information to the source database.
/// When the branch database is ready for use, Mirrord operator will replace the connection
/// information with the branch database's. It accepts a connection URL or individual params:
///
/// ```json
/// { "url": { "type": "env", "variable": "DB_CONNECTION_URL" } }
/// ```
/// ```json
/// { "type": "env", "url": "DB_CONNECTION_URL" }
/// ```
/// ```json
/// { "type": "env", "params": { "host": "DB_HOST", "port": "DB_PORT", "user": "DB_USER", "password": "DB_PASSWORD", "database": "DB_NAME" } }
/// ```
///
/// Any param can also be read from a Kubernetes Secret instead of a target-pod env var:
///
/// ```json
/// { "type": "env", "params": { "host": "DB_HOST", "password": { "secret": "my-secret", "key": "password" }, "database": "DB_NAME" } }
/// ```
///
/// Or from a Kubernetes ConfigMap, for apps whose connection details live in a mounted config
/// file. `configmap` is the ConfigMap's name, or `{ "volume": "<name>" }` to follow a `configMap`
/// volume of the target pod (this keeps working when the ConfigMap is renamed per release).
/// `key` is the data key; `value_selector` (a `.a.b` path into the JSON/YAML entry) or
/// `value_pattern` (a regex over the raw text) picks the value out of it; `env_var_name` hands
/// the branch's value to the local app under that name:
///
/// ```json
/// {
///   "params": {
///     "host": { "configmap": { "volume": "app-config" }, "key": "config.yml", "value_selector": ".database.host", "env_var_name": "DB_HOST" },
///     "database": { "configmap": "app-config", "key": "config.yml", "value_pattern": "name: '(?P<database>[^']+)'", "env_var_name": "DB_NAME" },
///     "user": "DB_USER",
///     "password": "DB_PASSWORD"
///   }
/// }
/// ```
///
/// When the operator's branch config (or the branch's `profile`) sets `dbPod.sourceConfigMap`,
/// `configmap` and `key` may be omitted and are filled from there, so a param is just its
/// selector: `{ "value_selector": ".database.host", "env_var_name": "DB_HOST" }`. A param with
/// only `value_pattern` and `env_var_name` is the env var pattern source instead, so a pattern
/// against the profile's ConfigMap keeps `key`. ConfigMap sources need operator `3.204.0` and
/// mirrord `3.255.0` or later.
///
/// A `gcp_secret_manager` or `aws_secrets_manager` source takes the same `value_selector` /
/// `value_pattern` to pick one field out of a secret that holds several, such as a JSON blob
/// of credentials. The branch init container applies it right after fetching the secret:
///
/// ```json
/// { "params": { "password": { "aws_secrets_manager": "db-creds", "value_selector": ".password" } } }
/// ```
///
/// #### feature.db_branches[].migrations (SQL types) {#feature-db_branches-sql-migrations}
///
/// Schema migrations to run on the branch after it is created, for `type` `clickhouse`,
/// `cockroachdb`, `mariadb`, `mssql`, `mysql` and `pg`. The `flavor` field selects how they run.
/// ClickHouse branches take only `container`.
///
/// [Flyway](https://documentation.red-gate.com/flyway) with a local migrations directory:
///
/// ```json
/// { "migrations": { "flavor": "flyway", "path": "./migrations" } }
/// ```
///
/// - `path`: local directory holding the migration files, resolved relative to the working
///   directory.
/// - `image`: optional container image override for the migration runner.
///
/// Flyway with the SQL baked into the job image, running against in-image paths:
///
/// ```json
/// {
///   "migrations": {
///     "flavor": "flyway",
///     "image": "registry.example.com/my-migrations:latest",
///     "locations": ["filesystem:/flyway/sql"]
///   }
/// }
/// ```
///
/// - `locations`: Flyway locations inside `image` holding the migration files. Mutually exclusive
///   with `path`, and requires `image`.
///
/// [Liquibase](https://docs.liquibase.com) with a local changelog directory:
///
/// ```json
/// {
///   "migrations": {
///     "flavor": "liquibase",
///     "path": "./changelog",
///     "changelog_file": "db.changelog-master.xml"
///   }
/// }
/// ```
///
/// - `path`: local directory holding the changelog files, resolved relative to the working
///   directory.
/// - `changelog_file`: root changelog file, relative to `path`.
/// - `image`: optional container image override for the migration runner.
///
/// Liquibase with the changelogs baked into the job image, running against in-image paths:
///
/// ```json
/// {
///   "migrations": {
///     "flavor": "liquibase",
///     "image": "registry.example.com/my-migrations:latest",
///     "search_path": ["/liquibase/changelog"],
///     "changelog_file": "db.changelog-master.xml"
///   }
/// }
/// ```
///
/// - `search_path`: Liquibase search path inside `image`. Mutually exclusive with `path`, and
///   requires `image`.
///
/// `changelog_file` is resolved inside the search root - a leading `/` is accepted and normalised
/// to the same name - and is recorded in `DATABASECHANGELOG`, so changing it re-runs every
/// changeset.
///
/// A user-provided image and command, for apps that ship migrations in their own image
/// (e.g. a setup script that runs the framework's migration command):
///
/// ```json
/// {
///   "migrations": {
///     "flavor": "container",
///     "image": "registry.example.com/my-app:latest",
///     "command": ["./db_setup.sh"],
///     "env": {
///       "DATABASE_URL": "mysql://$(MIRRORD_DB_USER):$(MIRRORD_DB_PASSWORD)@$(MIRRORD_DB_HOST):$(MIRRORD_DB_PORT)/$(MIRRORD_DB_NAME)"
///     }
///   }
/// }
/// ```
///
/// - `image`: full image reference for the migration container, including the tag.
/// - `command`/`args`: optional entrypoint overrides; when unset, the image's own entrypoint runs.
/// - `env`: extra environment variables. The operator injects the branch connection as
///   `MIRRORD_DB_HOST`, `MIRRORD_DB_PORT`, `MIRRORD_DB_USER`, `MIRRORD_DB_PASSWORD`, and
///   `MIRRORD_DB_NAME`; `env` values (and `command`/`args`) can reference them with Kubernetes
///   `$(VAR)` expansion. On ClickHouse, `MIRRORD_DB_PORT` is the native protocol's port, `9000`. A
///   tool that uses the HTTP interface connects to port `8123` of the same host.
///
/// The same flavor with a local directory uploaded into the image first, for migrations that
/// import the service's code (e.g. Alembic), so a change needs no new image. Needs operator
/// `3.253.0` and mirrord `3.302.0` or later:
///
/// ```json
/// {
///   "migrations": {
///     "flavor": "container",
///     "image": "registry.example.com/my-app:dev",
///     "path": ".",
///     "remote": "/app",
///     "ignore": ["tests/"],
///     "command": ["alembic", "upgrade", "head"]
///   }
/// }
/// ```
///
/// - `path`: local directory to upload, resolved as for the other flavors. The upload leaves out
///   `.git`, `.jj`, `.env` and `.env.*` files, and the paths that git's ignore rules match, and can
///   be at most 1 MiB compressed.
/// - `remote`: absolute path in the container that holds the uploaded directory. It becomes a
///   mirror of `path`: what the image has there is gone, except at the paths that the ignore rules
///   match, such as an ignored `.venv`.
/// - `ignore`: more paths to leave out, as the lines of a `.gitignore` in `path`. A `!` line
///   uploads a file that the other rules leave out, unless its directory is ignored.
///
/// Requires [`name`](#feature-db_branches-sql-name) to be set.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize, EnumDiscriminants)]
#[strum_discriminants(
    name(DatabaseBranchEngine),
    derive(EnumIter, IntoStaticStr),
    strum(serialize_all = "lowercase")
)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum DatabaseBranchConfig {
    Clickhouse(Box<ClickhouseBranchConfig>),
    Cockroachdb(Box<CockroachdbBranchConfig>),
    Dynamodb(Box<DynamodbBranchConfig>),
    Generic(Box<GenericBranchConfig>),
    Mariadb(Box<MariadbBranchConfig>),
    Mongodb(Box<MongodbBranchConfig>),
    Mssql(Box<MssqlBranchConfig>),
    Mysql(Box<MysqlBranchConfig>),
    Pg(Box<PgBranchConfig>),
    Redis(Box<RedisBranchConfig>),
    S3(Box<S3BranchConfig>),
    Spanner(Box<SpannerBranchConfig>),
    Turbopuffer(Box<TurbopufferBranchConfig>),
}

/// <!--${internal}-->
/// The fields every branch has, whatever it branches.
///
/// This is the one group a flavor always carries.
///
/// The fields are documented once on [`DatabaseBranchConfig`] so the generated config docs do
/// not repeat them for each engine; keep only short schema descriptions here.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
pub struct BranchBaseConfig {
    /// Optional stable id for reusing or sharing a branch across users.
    pub id: Option<String>,

    /// Branch TTL in seconds, counted from when the branch is last used. Mutually exclusive
    /// with `ttl_mins`. Defaults to 300; operators before 3.156.0 cap it at 15 minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,

    /// Branch TTL in minutes, counted from when the branch is last used. Mutually exclusive
    /// with `ttl_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_mins: Option<u64>,

    /// Seconds to wait for a branch to become ready after creation. Defaults to 60.
    #[serde(default = "default_creation_timeout_secs")]
    pub creation_timeout_secs: u64,

    /// Name of an admin-defined operator branch-config profile to use for this branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,

    /// Run the branch in the operator-managed `mirrord-<key>` namespace instead of the
    /// target's namespace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub namespace: bool,
}

impl Default for BranchBaseConfig {
    fn default() -> Self {
        Self {
            id: None,
            ttl_secs: None,
            ttl_mins: None,
            creation_timeout_secs: default_creation_timeout_secs(),
            profile: None,
            namespace: false,
        }
    }
}

impl BranchBaseConfig {
    /// Default TTL in seconds applied when neither `ttl_secs` nor `ttl_mins` is set.
    pub const DEFAULT_TTL_SECS: u64 = 300;

    /// Returns the configured TTL in seconds. `ttl_mins` (if set) takes precedence over
    /// `ttl_secs`; if both are unset, [`Self::DEFAULT_TTL_SECS`] is returned. Configurations
    /// that set both fields are rejected by [`Self::verify`].
    pub fn resolved_ttl_secs(&self) -> u64 {
        if let Some(mins) = self.ttl_mins {
            mins.saturating_mul(60)
        } else {
            self.ttl_secs.unwrap_or(Self::DEFAULT_TTL_SECS)
        }
    }

    pub fn verify(&self) -> Result<(), ConfigError> {
        if self.ttl_secs.is_some() && self.ttl_mins.is_some() {
            return Err(ConfigError::Conflict(
                "`feature.db_branches[].ttl_secs` and `feature.db_branches[].ttl_mins` \
                 cannot both be set."
                    .to_owned(),
            ));
        }

        Ok(())
    }
}

/// <!--${internal}-->
/// Picks the image for branches the operator spawns as pods in the cluster.
///
/// Flavors whose branch only ever exists in the provider's cloud have no pod to configure and
/// leave this group out. Documented on [`DatabaseBranchConfig`].
#[derive(Clone, Debug, Default, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
pub struct BranchPodConfig {
    /// Source database image version. Defaults to the operator's built-in version.
    pub version: Option<String>,

    /// Full image reference for the branch container, including the tag. Overrides the
    /// operator-configured registry entirely. Mutually exclusive with `version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

impl BranchPodConfig {
    pub fn verify(&self) -> Result<(), ConfigError> {
        if self.image.is_some() && self.version.is_some() {
            return Err(ConfigError::Conflict(
                "`feature.db_branches[].image` and `feature.db_branches[].version` cannot \
                 both be set; the image reference includes the tag."
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

/// <!--${internal}-->
/// Locates the source database of a branch, for engines that are reached over a connection
/// and serve more than one database.
///
/// Documented on [`DatabaseBranchConfig`].
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
pub struct DatabaseSourceConfig {
    /// Source database name, used when the operator cannot read it from the connection.
    pub name: Option<String>,

    /// How to source the connection info for the source database. The operator swaps it for
    /// the branch's connection once the branch is ready.
    pub connection: ConnectionSource,
}

/// Different ways of connecting to the source database.
///
/// Accepts three formats:
///
/// Legacy URL (backward compatible):
/// ```json
/// { "url": { "type": "env", "variable": "DB_CONNECTION_URL" } }
/// ```
///
/// Flat URL:
/// ```json
/// { "type": "env", "url": "DB_CONNECTION_URL" }
/// ```
///
/// Individual connection params:
/// ```json
/// { "type": "env", "params": { "host": "DB_HOST", "port": "DB_PORT", "user": "DB_USER", "password": "DB_PASSWORD", "database": "DB_NAME" } }
/// ```
///
/// Individual connection params with password from a Kubernetes Secret:
/// ```json
/// { "type": "env", "params": { "host": "DB_HOST", "password": { "secret": "my-secret", "key": "password" }, "database": "DB_NAME" } }
/// ```
///
/// Individual connection params read from a ConfigMap, for apps whose connection details live
/// in a mounted config file. `configmap` is the ConfigMap's name, or `{ "volume": ... }` to
/// follow a `configMap` volume of the target pod (survives ConfigMaps renamed per release).
/// `key` is the data key; `value_selector` (a `.a.b` path into the JSON/YAML entry) or
/// `value_pattern` (a regex over the raw text) picks the value out of it, and `env_var_name`
/// hands the branch's value to the local app under that name:
/// ```json
/// {
///   "params": {
///     "host": { "configmap": { "volume": "app-config" }, "key": "config.yml", "value_selector": ".database.host", "env_var_name": "DB_HOST" },
///     "database": { "configmap": "app-config", "key": "config.yml", "value_pattern": "name: '(?P<database>[^']+)'", "env_var_name": "DB_NAME" },
///     "user": "DB_USER",
///     "password": "DB_PASSWORD"
///   }
/// }
/// ```
///
/// When the operator's branch config (or the branch's `profile`) sets `dbPod.sourceConfigMap`,
/// `configmap` and `key` may be omitted and are filled from there, so a param can be just the
/// selector. A param with only `value_pattern` and `env_var_name` is the env var pattern
/// source instead, so a pattern against the profile's ConfigMap keeps `key`:
/// ```json
/// { "params": { "host": { "value_selector": ".database.host", "env_var_name": "DB_HOST" } } }
/// ```
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Deserialize)]
#[schemars(rename = "DbBranchingConnectionSource")]
#[serde(untagged, deny_unknown_fields)]
pub enum ConnectionSource {
    Url {
        url: TargetEnvironmentVariableSource,
    },
    FlatUrl {
        #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
        source_type: Option<ConnectionSourceType>,
        url: SingleOrVec<String>,
    },
    Params(Box<ConnectionParamsConfig>),
}

impl Serialize for ConnectionSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Url { url: source } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("url", source)?;
                map.end()
            }
            Self::FlatUrl { source_type, url } => {
                let entries = if source_type.is_some() { 2 } else { 1 };
                let mut map = serializer.serialize_map(Some(entries))?;
                if let Some(st) = source_type {
                    map.serialize_entry("type", st)?;
                }
                map.serialize_entry("url", url)?;
                map.end()
            }
            Self::Params(config) => {
                let entries = if config.source_type.is_some() { 2 } else { 1 };
                let mut map = serializer.serialize_map(Some(entries))?;
                if let Some(ref st) = config.source_type {
                    map.serialize_entry("type", st)?;
                }
                map.serialize_entry("params", &config.params)?;
                map.end()
            }
        }
    }
}

/// The type of environment variable source for connection params.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionSourceType {
    Env,
    EnvFrom,
}

/// Connection parameters specified as individual environment variable names.
/// The `type` field is optional - when omitted, the operator auto-detects
/// whether the variable comes from `env` or `envFrom` on the target pod.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionParamsConfig {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub source_type: Option<ConnectionSourceType>,
    pub params: ConnectionParamsVars,
}

/// The URL with a leading `jdbc:` removed, case-insensitively, or the URL unchanged.
///
/// A JDBC URL is not a base URL: without stripping the prefix the whole authority lands in the
/// path and the URL resolves to no host at all.
pub fn strip_jdbc_prefix(url: &str) -> &str {
    url.get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("jdbc:"))
        .map_or(url, |prefix| &url[prefix.len()..])
}

/// <!--${internal}-->
/// A connection parameter source: a plain env var name (string), an env var with a literal
/// value override (object with `variable` and optional `value`), or a Kubernetes Secret
/// reference.
///
/// As a string: `"DB_HOST"` - resolved using the parent `type` field (env or env_from).
///
/// As an object with a literal value: `{ "variable": "DB_HOST", "value": "myhost.com" }` -
/// uses the provided `value` directly instead of reading the env var from the target pod.
/// The `variable` names the key in the credential Secret that the CLI creates, and is
/// required - a value-only object does not deserialize.
///
/// As a Secret ref: `{ "secret": "my-secret", "key": "password" }` - read directly from a
/// Kubernetes Secret. Add `"env_var_name": "DB_PASSWORD"` to also expose the resolved
/// value to the local process under that name. Without `env_var_name` the Secret is
/// only consumed by the operator for branch provisioning; the local app must get the
/// credential from the target pod's environment.
///
/// As a ConfigMap ref: `{ "configmap": { "volume": "app-config" }, "key": "config.yml",
/// "value_selector": ".database.host", "env_var_name": "DB_HOST" }` - read by the operator
/// from a ConfigMap, optionally digging a field out of a JSON/YAML entry.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ParamSource {
    Variable(String),
    Secret {
        #[serde(rename = "secret")]
        name: String,
        key: String,
        /// Name of the env var to set on the local process from the resolved
        /// Secret value. When `None`, the operator only uses the Secret for
        /// branch provisioning and does not inject anything locally.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
    Pattern {
        env_var_name: String,
        value_pattern: String,
    },
    Env {
        #[serde(alias = "variable")]
        env_var_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    /// Value fetched from Google Secret Manager at branch data-copy time by the
    /// init container, using the target pod's service account (Workload Identity).
    /// `gcp_secret_manager` is a GSM resource name, e.g.
    /// `projects/my-project/secrets/db-password/versions/latest`. mirrord does not
    /// read the value; only the branch init container does, so the operator needs
    /// no access to the secret.
    ///
    /// Setup: the branch pod inherits the target pod's service account, so that
    /// account's Google identity (via GKE Workload Identity) must have
    /// `roles/secretmanager.secretAccessor` on the secret. No operator-level
    /// permissions are required.
    ///
    /// Add `env_var_name` to also point the local app at the branch DB under that
    /// name (same semantics as `Secret`). Without it the value is only used to
    /// provision the branch and the local app keeps reading its own source.
    ///
    /// The whole secret is the value unless one extractor is set, for secrets that hold
    /// several fields (`{"username": "...", "password": "..."}`): `value_selector` runs a
    /// `.a.b` selector over the secret parsed as JSON or YAML, `value_pattern` runs a regex
    /// over the raw text. They are mutually exclusive, and the init container applies them,
    /// so mirrord still never reads the secret.
    GcpSecretManager {
        #[serde(rename = "gcp_secret_manager")]
        secret_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
    /// Value fetched from AWS Secrets Manager at branch data-copy time by the
    /// init container, using the target pod's service account (IRSA / EKS Pod
    /// Identity). `aws_secrets_manager` is a secret name or full ARN, passed
    /// verbatim to `GetSecretValue`. mirrord does not read the value; only the
    /// branch init container does, so the operator needs no access to the secret.
    ///
    /// Setup: the branch pod inherits the target pod's service account, so that
    /// account's IAM role must allow `secretsmanager:GetSecretValue` on the
    /// secret. No operator-level permissions are required.
    ///
    /// Add `env_var_name` to also point the local app at the branch DB under that
    /// name (same semantics as `Secret`). Without it the value is only used to
    /// provision the branch and the local app keeps reading its own source.
    ///
    /// `value_selector` / `value_pattern` pick one field out of a JSON secret, same as on
    /// `gcp_secret_manager`: `{ "aws_secrets_manager": "db-creds", "value_selector":
    /// ".password" }`.
    AwsSecretsManager {
        #[serde(rename = "aws_secrets_manager")]
        secret_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
    /// Value fetched from AWS Systems Manager Parameter Store at branch data-copy time by the
    /// init container, using the target pod's service account (IRSA / EKS Pod Identity), for
    /// apps that read their connection details from SSM at startup. `aws_ssm_parameter` is a
    /// parameter name (`/dev/app/database/url`) or full ARN, passed to `GetParameter` with
    /// decryption on, so `SecureString` parameters work. mirrord does not read the value; only
    /// the branch init container does, so the operator needs no access to the parameter.
    ///
    /// Setup: the branch pod inherits the target pod's service account, so that account's IAM
    /// role must allow `ssm:GetParameter` on the parameter, plus `kms:Decrypt` on its key for a
    /// `SecureString`. No operator-level permissions are required.
    ///
    /// `env_var_name` and `value_selector` / `value_pattern` work the same as on
    /// `aws_secrets_manager`: `{ "aws_ssm_parameter": "/dev/app/db", "value_selector":
    /// ".password" }`.
    AwsSsmParameter {
        #[serde(rename = "aws_ssm_parameter")]
        parameter: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
    /// Value read from a Kubernetes ConfigMap in the target's namespace, for apps whose
    /// connection details live in a mounted config file rather than in env vars.
    ///
    /// `configmap` is either the ConfigMap's name (`"configmap": "app-config"`) or a
    /// `configMap` volume of the target pod (`"configmap": { "volume": "app-config" }`).
    /// The volume form survives workloads that re-point the volume at a freshly named
    /// ConfigMap on every deploy. `key` is the data key, or the item `path` when a volume
    /// remaps keys via `items`.
    ///
    /// Both `configmap` and `key` may be left out when the branch's admin profile (or the
    /// operator's default `dbPod`) sets `sourceConfigMap`: the operator fills in whichever of
    /// the two the param omits, so a param can be just `{ "value_selector": ".database.host",
    /// "env_var_name": "DB_HOST" }`. A param's own `configmap` / `key` still win. A param
    /// with only `value_pattern` and `env_var_name` deserializes as the env-var `Pattern`
    /// source instead, so a pattern against the profile's ConfigMap keeps `key` or
    /// `configmap`.
    ///
    /// The whole entry is the value unless one extractor is set: `value_selector` runs a
    /// `.a.b` selector over the entry parsed as JSON or YAML, `value_pattern` runs a regex
    /// over the raw text. They are mutually exclusive.
    ///
    /// Add `env_var_name` to also point the local app at the branch DB under that name
    /// (same semantics as `secret`). Without it the value is only used to provision the
    /// branch and the local app keeps reading its own source.
    ConfigMap {
        #[serde(rename = "configmap", default, skip_serializing_if = "Option::is_none")]
        config_map: Option<ConfigMapRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
}

/// <!--${internal}-->
/// How a `configmap` param source finds its ConfigMap: by object name, or through a
/// `configMap` volume of the target pod.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ConfigMapRef {
    /// The ConfigMap's name.
    Name(String),
    /// A `configMap` volume in the target pod's `spec.volumes`; the ConfigMap is the one
    /// the volume references.
    Volume { volume: String },
}

/// Rejects a source that sets both `value_selector` and `value_pattern`: the operator would
/// have to pick one silently, and the two disagree on what the value is.
fn verify_single_extractor(
    source: &str,
    has_selector: bool,
    has_pattern: bool,
) -> Result<(), ConfigError> {
    if has_selector && has_pattern {
        return Err(ConfigError::Conflict(format!(
            "`feature.db_branches[].connection` {source} sets both `value_selector` and \
             `value_pattern`; keep the one that matches how the value is embedded (selector \
             for a JSON/YAML field, pattern for text)."
        )));
    }
    Ok(())
}

impl ParamSource {
    pub fn as_variable(&self) -> Option<&str> {
        match self {
            Self::Variable(v) => Some(v),
            Self::Env { env_var_name, .. } | Self::Pattern { env_var_name, .. } => {
                Some(env_var_name)
            }
            Self::Secret { .. }
            | Self::GcpSecretManager { .. }
            | Self::AwsSecretsManager { .. }
            | Self::AwsSsmParameter { .. }
            | Self::ConfigMap { .. } => None,
        }
    }

    /// Rejects a `configmap` or secret manager source that sets both extractors.
    fn verify(&self) -> Result<(), ConfigError> {
        match self {
            Self::ConfigMap {
                value_selector,
                value_pattern,
                key,
                ..
            } => verify_single_extractor(
                &format!(
                    "`configmap` source for key `{}`",
                    key.as_deref().unwrap_or("<from profile>")
                ),
                value_selector.is_some(),
                value_pattern.is_some(),
            ),
            Self::GcpSecretManager {
                secret_ref,
                value_selector,
                value_pattern,
                ..
            } => verify_single_extractor(
                &format!("`gcp_secret_manager` source `{secret_ref}`"),
                value_selector.is_some(),
                value_pattern.is_some(),
            ),
            Self::AwsSecretsManager {
                secret_ref,
                value_selector,
                value_pattern,
                ..
            } => verify_single_extractor(
                &format!("`aws_secrets_manager` source `{secret_ref}`"),
                value_selector.is_some(),
                value_pattern.is_some(),
            ),
            Self::AwsSsmParameter {
                parameter,
                value_selector,
                value_pattern,
                ..
            } => verify_single_extractor(
                &format!("`aws_ssm_parameter` source `{parameter}`"),
                value_selector.is_some(),
                value_pattern.is_some(),
            ),
            Self::Variable(_) | Self::Secret { .. } | Self::Pattern { .. } | Self::Env { .. } => {
                Ok(())
            }
        }
    }

    /// True for a secret manager source that narrows the secret with `value_selector` or
    /// `value_pattern`.
    fn extracts_from_secret_manager(&self) -> bool {
        matches!(
            self,
            Self::GcpSecretManager { value_selector, value_pattern, .. }
                | Self::AwsSecretsManager { value_selector, value_pattern, .. }
                | Self::AwsSsmParameter { value_selector, value_pattern, .. }
                if value_selector.is_some() || value_pattern.is_some()
        )
    }

    fn collect_env_keys<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            ParamSource::Variable(v) => out.push(v),
            ParamSource::Env { env_var_name, .. } | ParamSource::Pattern { env_var_name, .. } => {
                out.push(env_var_name)
            }
            ParamSource::Secret {
                env_var_name: Some(name),
                ..
            }
            | ParamSource::GcpSecretManager {
                env_var_name: Some(name),
                ..
            }
            | ParamSource::AwsSecretsManager {
                env_var_name: Some(name),
                ..
            }
            | ParamSource::AwsSsmParameter {
                env_var_name: Some(name),
                ..
            }
            | ParamSource::ConfigMap {
                env_var_name: Some(name),
                ..
            } => out.push(name),
            ParamSource::Secret {
                env_var_name: None, ..
            }
            | ParamSource::GcpSecretManager {
                env_var_name: None, ..
            }
            | ParamSource::AwsSecretsManager {
                env_var_name: None, ..
            }
            | ParamSource::AwsSsmParameter {
                env_var_name: None, ..
            }
            | ParamSource::ConfigMap {
                env_var_name: None, ..
            } => {}
        }
    }

    /// Whether the source names an env var the operator can rewrite to the branch's value.
    ///
    /// A branch that redirects through an env var is unusable without one: the value would be
    /// resolved and then have nowhere to go.
    pub fn names_env_var(&self) -> bool {
        let mut keys = Vec::new();
        self.collect_env_keys(&mut keys);

        !keys.is_empty()
    }

    pub fn is_secret(&self) -> bool {
        match self {
            Self::Variable(_)
            | Self::Pattern { .. }
            | Self::Env { .. }
            | Self::ConfigMap { .. } => false,
            Self::Secret { .. }
            | Self::GcpSecretManager { .. }
            | Self::AwsSecretsManager { .. }
            | Self::AwsSsmParameter { .. } => true,
        }
    }

    /// The regex a `value_pattern` source extracts its param with; `None` when the whole
    /// env var value is the param.
    pub fn value_pattern(&self) -> Option<&str> {
        match self {
            Self::Pattern { value_pattern, .. } => Some(value_pattern),
            _ => None,
        }
    }
}

/// The span of `value` that a `value_pattern` regex designates for the given param.
///
/// The operator rewrites exactly this span when it points the env var at a branch, so
/// reading the param back out of a rewritten value must pick the same capture: the group
/// named after the param (e.g. `(?P<host>...)` for `host`), then `(?P<value>...)`, then the
/// first unnamed group. Returns `None` when the pattern does not compile or does not match -
/// the operator validates patterns at branch creation, so either means the value at hand is
/// not the one the pattern was written for.
pub fn extract_pattern_param<'v>(
    value: &'v str,
    pattern: &str,
    param_name: &str,
) -> Option<&'v str> {
    let regex = Regex::new(pattern).ok()?;
    let captures = regex.captures(value).ok().flatten()?;
    captures
        .name(param_name)
        .or_else(|| captures.name("value"))
        .or_else(|| captures.get(1))
        .map(|capture| capture.as_str())
}

/// Individual database connection parameter sources.
/// At least one parameter must be specified.
/// Each parameter is either a plain string (env var name) or an object with `secret` and `key`.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
pub struct ConnectionParamsVars {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<SingleOrVec<ParamSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<SingleOrVec<ParamSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<SingleOrVec<ParamSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<SingleOrVec<ParamSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<SingleOrVec<ParamSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<SingleOrVec<ParamSource>>,

    /// Engine-specific connection parameters that have no universal slot above, keyed by a name
    /// the engine recognizes. They are written flat alongside the fixed slots, so a Spanner
    /// `params` block reads `{ "project": ..., "instance": ..., "database_id": ... }` with no
    /// nesting. The operator resolves each from the target pod and hands it to the branch init
    /// sidecar. A param with a branch-side equivalent (PostgreSQL's and CockroachDB's `sslmode`,
    /// an S3 branch's `bucket`) also gets its env var rewritten on the local app to the branch's
    /// own value; the rest are read-only source locators the local app keeps untouched.
    ///
    /// PostgreSQL and CockroachDB accept `sslmode`: the TLS mode of the source connection,
    /// which params mode has no URL to carry.
    ///
    /// An S3 branch accepts `bucket`: the name of the source bucket, which the operator repoints
    /// at the branch bucket once that exists.
    ///
    /// Google Cloud Spanner keys name the env vars on the target pod that hold its three
    /// separate source identifiers:
    /// - `project`: the GCP project id the source Spanner instance lives in.
    /// - `instance`: the source Spanner instance id within that project.
    /// - `database_id`: the source database id to recreate in the emulator (and, for the `schema`
    ///   / `all` copy modes, copy schema and data from).
    ///
    /// Spanner uses `database_id` rather than the fixed `database` slot above because the two mean
    /// different things. The fixed slot is an override target: the operator rewrites the app's
    /// database var to point at the branch's database. Spanner never rewrites it - the app keeps
    /// its own database id and is redirected wholesale by `SPANNER_EMULATOR_HOST` - so its
    /// database is a read-only locator the init sidecar uses to pick which source database to
    /// recreate, exactly like `project` and `instance`. The distinct name also keeps it from
    /// colliding with the flattened fixed `database` slot.
    ///
    /// Unknown keys are rejected by the operator for the resolved engine.
    #[serde(flatten)]
    pub extra: BTreeMap<String, SingleOrVec<ParamSource>>,
}

/// <!--${internal}-->
/// Different ways to source the connection options.
///
/// Support:
/// - `env` in the target's pod spec.
/// - `envFrom` in the target's pod spec.
/// - `secret` read directly from a Kubernetes Secret.
/// - `gcp_secret_manager` fetched from Google Secret Manager by the init container.
/// - `aws_secrets_manager` fetched from AWS Secrets Manager by the init container.
/// - `aws_ssm_parameter` fetched from AWS Systems Manager Parameter Store by the init container.
#[derive(Clone, Debug, Eq, PartialEq, JsonSchema, Serialize, Deserialize)]
#[schemars(rename = "DbBranchingConnectionSourceKind")]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TargetEnvironmentVariableSource {
    Env {
        container: Option<String>,
        variable: String,
        /// Literal value for this connection parameter. The CLI sends it to the
        /// operator, which stores it in a Kubernetes Secret for the branch pod.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    EnvFrom {
        container: Option<String>,
        variable: String,
    },
    Secret {
        name: String,
        key: String,
        /// Name of the env var to set on the local process from the resolved
        /// Secret value. Same semantics as on `ParamSource::Secret`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
    /// Fetched from Google Secret Manager by the branch init container using the
    /// target pod's service account. Same semantics as `ParamSource::GcpSecretManager`,
    /// `value_selector` / `value_pattern` included.
    GcpSecretManager {
        secret_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
    /// Fetched from AWS Secrets Manager by the branch init container using the
    /// target pod's service account. Same semantics as `ParamSource::AwsSecretsManager`,
    /// `value_selector` / `value_pattern` included.
    AwsSecretsManager {
        secret_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
    /// Fetched from AWS Systems Manager Parameter Store by the branch init container using
    /// the target pod's service account. Same semantics as `ParamSource::AwsSsmParameter`,
    /// `value_selector` / `value_pattern` included.
    AwsSsmParameter {
        parameter: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_var_name: Option<String>,
    },
}

impl config::MirrordConfig for DatabaseBranchesConfig {
    type Generated = Self;

    fn generate_config(
        self,
        _context: &mut config::ConfigContext,
    ) -> crate::config::Result<Self::Generated> {
        Ok(self)
    }
}

impl config::FromMirrordConfig for DatabaseBranchesConfig {
    type Generator = Self;
}

/// Usage analytics for the db branching feature.
///
/// Every value is a branch count, because [`mirrord_analytics::AnalyticValue`]
/// deliberately carries no strings: each config trait dashboards care about becomes
/// its own counter instead of a labeled field. Keys are wire-stable once shipped -
/// append new counters, do not rename or repurpose existing ones.
///
/// Whether an admin-configured default image or registry applied to a branch is only
/// known operator-side; the closest client-side signal is `profile_count` (branches
/// referencing an admin-defined profile).
impl CollectAnalytics for &DatabaseBranchesConfig {
    fn collect_analytics(&self, analytics: &mut Analytics) {
        // Per-engine counters come from the [`DatabaseBranchEngine`] discriminants, so
        // a newly added engine gets its counter without anyone remembering to add it.
        for engine in DatabaseBranchEngine::iter() {
            analytics.add(
                format!("{}_branch_count", <&'static str>::from(engine)),
                self.count_branches(|db| DatabaseBranchEngine::from(db) == engine),
            );
        }

        analytics.add(
            "copy_empty_count",
            self.count_branches(|db| db.copy_mode() == Some(BranchCopyMode::Empty)),
        );
        analytics.add(
            "copy_schema_count",
            self.count_branches(|db| db.copy_mode() == Some(BranchCopyMode::Schema)),
        );
        analytics.add(
            "copy_all_count",
            self.count_branches(|db| db.copy_mode() == Some(BranchCopyMode::All)),
        );

        analytics.add(
            "connection_url_count",
            self.count_branches(|db| db.database().is_some_and(|db| db.connection.is_url())),
        );
        analytics.add(
            "connection_params_count",
            self.count_branches(|db| db.connection_params().is_some()),
        );
        analytics.add(
            "connection_secret_count",
            self.count_branches(DatabaseBranchConfig::uses_secret),
        );

        analytics.add(
            "params_host_count",
            self.count_branches(|db| {
                db.connection_params()
                    .is_some_and(|params| params.host.is_some())
            }),
        );
        analytics.add(
            "params_port_count",
            self.count_branches(|db| {
                db.connection_params()
                    .is_some_and(|params| params.port.is_some())
            }),
        );
        analytics.add(
            "params_user_count",
            self.count_branches(|db| {
                db.connection_params()
                    .is_some_and(|params| params.user.is_some())
            }),
        );
        analytics.add(
            "params_password_count",
            self.count_branches(|db| {
                db.connection_params()
                    .is_some_and(|params| params.password.is_some())
            }),
        );
        analytics.add(
            "params_database_count",
            self.count_branches(|db| {
                db.connection_params()
                    .is_some_and(|params| params.database.is_some())
            }),
        );
        // Engine-specific params outside the fixed slots (e.g. Spanner's locators).
        analytics.add(
            "params_extra_count",
            self.count_branches(|db| {
                db.connection_params()
                    .is_some_and(|params| !params.extra.is_empty())
            }),
        );

        // Generic branches are excluded: `image` is required there, so counting them
        // would inflate a counter meant to measure opting into an image override.
        analytics.add(
            "user_image_count",
            self.count_branches(|db| {
                !matches!(db, DatabaseBranchConfig::Generic(_))
                    && db.pod().is_some_and(|pod| pod.image.is_some())
            }),
        );
        analytics.add(
            "profile_count",
            self.count_branches(|db| db.base().is_some_and(|base| base.profile.is_some())),
        );
        analytics.add(
            "pg_additional_databases_count",
            self.count_branches(|db| !db.pg_additional_databases().is_empty()),
        );
    }
}

pub fn default_creation_timeout_secs() -> u64 {
    60
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rstest::rstest;
    use serde_json::{Value, json};

    use super::*;

    /// The capture priority must match the operator's substitution helper exactly - the
    /// operator rewrites the span this function reads back, so a priority mismatch would
    /// extract a span the operator never touched.
    #[test]
    fn pattern_param_capture_priority() {
        let url = "postgresql://root@10.0.0.5:26257/appdb";

        // Param-named group wins.
        assert_eq!(
            extract_pattern_param(url, "@(?P<host>[^:/]+)", "host"),
            Some("10.0.0.5")
        );
        // `value` group when no param-named group exists.
        assert_eq!(
            extract_pattern_param(url, ":(?P<value>[0-9]+)/", "port"),
            Some("26257")
        );
        // First unnamed group as the fallback.
        assert_eq!(
            extract_pattern_param(url, ":([0-9]+)/", "port"),
            Some("26257")
        );
        // Param-named group beats an earlier unnamed one.
        assert_eq!(
            extract_pattern_param(url, "(postgresql)://root@(?P<host>[^:/]+)", "host"),
            Some("10.0.0.5")
        );
        // No match and invalid pattern both come back empty instead of erroring.
        assert_eq!(
            extract_pattern_param("no url here", ":([0-9]+)/", "port"),
            None
        );
        assert_eq!(extract_pattern_param(url, "(unclosed", "port"), None);
    }

    /// Verifies that database configs properly deserialize.
    ///
    /// Tests all flavors except [`DatabaseBranchEngine::Redis`], [`DatabaseBranchEngine::S3`]
    /// and [`DatabaseBranchEngine::Turbopuffer`], which are verified in
    /// [`redis_deserialize_compat`], [`s3_deserialize_compat`] and
    /// [`turbopuffer_deserialize_compat`].
    #[rstest]
    fn deserialize_compat(
        #[values(
            DatabaseBranchEngine::Clickhouse,
            DatabaseBranchEngine::Cockroachdb,
            DatabaseBranchEngine::Dynamodb,
            DatabaseBranchEngine::Generic,
            DatabaseBranchEngine::Mariadb,
            DatabaseBranchEngine::Mongodb,
            DatabaseBranchEngine::Mssql,
            DatabaseBranchEngine::Mysql,
            DatabaseBranchEngine::Pg,
            DatabaseBranchEngine::Redis,
            DatabaseBranchEngine::Spanner
        )]
        engine: DatabaseBranchEngine,
    ) {
        // Exhaustive on purpose: a new flavor cannot be added without saying what one of its
        // configs looks like, which is the prompt to give it a `#[values]` case above too.
        let (name, flavor_fields) = match engine {
            // A Redis branch's `name` picks a numbered database on the branch server, so it
            // has to parse as a number.
            DatabaseBranchEngine::Redis => ("3", json!({})),
            // Generic branches have no default image, take the listening port explicitly, and
            // accept only a params-mode connection.
            DatabaseBranchEngine::Generic => (
                "my-database",
                json!({
                    "port": 8086,
                    "connection": { "params": { "host": "DB_HOST", "port": "DB_PORT" } },
                }),
            ),
            DatabaseBranchEngine::Clickhouse
            | DatabaseBranchEngine::Cockroachdb
            | DatabaseBranchEngine::Dynamodb
            | DatabaseBranchEngine::Mariadb
            | DatabaseBranchEngine::Mongodb
            | DatabaseBranchEngine::Mssql
            | DatabaseBranchEngine::Mysql
            | DatabaseBranchEngine::Pg
            | DatabaseBranchEngine::Spanner => ("my-database", json!({})),
            // An S3 branch has neither a pod nor a source database, and names its source
            // `source` rather than `connection`, so none of the shared assertions below fit.
            DatabaseBranchEngine::S3 => unreachable!("checked in `s3_deserialize_compat`"),
            DatabaseBranchEngine::Turbopuffer => {
                unreachable!("checked in `turbopuffer_deserialize_compat`")
            }
        };

        let (Value::Object(mut fields), Value::Object(flavor_fields)) = (
            json!({
                "type": <&'static str>::from(engine),
                "id": "my-branch",
                "name": name,
                "ttl_mins": 5,
                "creation_timeout_secs": 90,
                "image": "registry.example.com/db:1",
                "profile": "telapp",
                "connection": { "url": { "type": "env", "variable": "DB_URL" } },
            }),
            flavor_fields,
        ) else {
            unreachable!("both are `json!` object literals")
        };
        fields.extend(flavor_fields);

        let expected_connection = serde_json::from_value::<ConnectionSource>(
            fields.get("connection").expect("set above").clone(),
        )
        .expect("the connection is a valid source on its own");

        let config = Value::Object(fields);
        let branch = serde_json::from_value::<DatabaseBranchConfig>(config.clone())
            .unwrap_or_else(|error| panic!("`{config}` should parse: {error}"));
        assert_eq!(DatabaseBranchEngine::from(&branch), engine);

        let base = branch.base().expect("every flavor here has the base group");
        assert_eq!(base.id.as_deref(), Some("my-branch"));
        assert_eq!(base.ttl_mins, Some(5));
        assert_eq!(base.resolved_ttl_secs(), 300);
        assert_eq!(base.creation_timeout_secs, 90);
        assert_eq!(base.profile.as_deref(), Some("telapp"));

        let pod = branch.pod().expect("every flavor here runs as a pod");
        assert_eq!(pod.image.as_deref(), Some("registry.example.com/db:1"));
        assert_eq!(pod.version, None);

        let database = branch
            .database()
            .expect("every flavor here branches a source database");
        assert_eq!(database.name.as_deref(), Some(name));
        assert_eq!(database.connection, expected_connection);

        DatabaseBranchesConfig::Inline(vec![branch.clone()])
            .verify(&mut config::ConfigContext::default())
            .expect("config should verify");

        let reparsed =
            serde_json::from_value::<DatabaseBranchConfig>(serde_json::to_value(&branch).unwrap())
                .expect("a serialized branch should parse back");
        assert_eq!(reparsed, branch);
    }

    /// Checks that [`RedisBranchConfig`] properly deserializes.
    ///
    /// A local Redis branch is the one config with no shared groups at all,
    /// so it is checked here, separately from [`deserialize_compat`] above.
    #[test]
    fn redis_deserialize_compat() {
        let config = json!({
            "type": "redis",
            "location": "local",
            "id": "my-branch",
            "connection": { "url": { "type": "env", "variable": "REDIS_URL" } },
            "local": { "port": 6380 },
        });

        let branch = serde_json::from_value::<DatabaseBranchConfig>(config).unwrap();
        assert_eq!(branch.base(), None);
        assert_eq!(branch.pod(), None);
        assert_eq!(branch.database(), None);
        assert_eq!(branch.connection_env_keys(), vec!["REDIS_URL"]);

        let DatabaseBranchConfig::Redis(redis) = &branch else {
            panic!("expected a Redis branch");
        };
        let RedisBranchConfig::Local(local) = &**redis else {
            panic!("expected a local Redis branch");
        };
        assert_eq!(local.id.as_deref(), Some("my-branch"));
        assert_eq!(local.local.port, 6380);
    }

    /// A session without a target can only provision branches whose every value resolves
    /// without a pod (literals, Secrets, ConfigMaps named directly) and that borrow nothing
    /// from the pod's cloud identity (no secret manager sources, no IAM auth).
    #[rstest]
    #[case::flat_url(json!({ "url": "DATABASE_URL" }), true)]
    #[case::env_url(json!({ "url": { "type": "env", "variable": "DATABASE_URL" } }), true)]
    #[case::literal_url(
        json!({ "url": { "type": "env", "variable": "DATABASE_URL", "value": "postgres://db/app" } }),
        false
    )]
    #[case::secret_url(json!({ "url": { "type": "secret", "name": "pg", "key": "url" } }), false)]
    #[case::variable_param(
        json!({ "params": { "host": { "secret": "pg", "key": "host" }, "password": "DB_PASSWORD" } }),
        true
    )]
    #[case::secret_params(
        json!({ "params": { "host": { "secret": "pg", "key": "host" }, "password": { "secret": "pg", "key": "password" } } }),
        false
    )]
    #[case::configmap_by_name(
        json!({ "params": { "host": { "configmap": "app-config", "key": "host" } } }),
        false
    )]
    #[case::configmap_by_volume(
        json!({ "params": { "host": { "configmap": { "volume": "app-config" }, "key": "host" } } }),
        true
    )]
    #[case::secret_manager_param(
        json!({ "params": { "host": { "secret": "pg", "key": "host" }, "password": { "gcp_secret_manager": "projects/p/secrets/pw" } } }),
        true
    )]
    #[case::secret_manager_url(
        json!({ "url": { "type": "aws_secrets_manager", "secret_ref": "prod/pg" } }),
        true
    )]
    fn target_pod_need_names_pod_bound_sources(#[case] connection: Value, #[case] needs_pod: bool) {
        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "pg",
            "connection": connection,
        }))
        .unwrap();

        assert_eq!(
            branch.target_pod_need(),
            needs_pod.then_some(TargetPodNeed::ConnectionValues)
        );
    }

    /// IAM auth signs with the target pod's keys or runs the branch pod under its service
    /// account, so a Secret-sourced connection still needs the pod once `iam_auth` is set. It is
    /// its own verdict: the values are already Secrets, so advice to move them there would send
    /// the user in a circle. A value read off the pod is reported first, as moving it is the
    /// first thing to fix either way.
    #[test]
    fn target_pod_need_for_iam_auth() {
        let secret_url = json!({ "url": { "type": "secret", "name": "pg", "key": "url" } });
        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "pg",
            "connection": secret_url,
            "iam_auth": { "type": "aws_rds" },
        }))
        .unwrap();
        assert_eq!(branch.target_pod_need(), Some(TargetPodNeed::IamAuth));

        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "pg",
            "connection": { "url": "DATABASE_URL" },
            "iam_auth": { "type": "aws_rds" },
        }))
        .unwrap();
        assert_eq!(
            branch.target_pod_need(),
            Some(TargetPodNeed::ConnectionValues)
        );
    }

    /// S3 and turbopuffer branches run no pod: the operator clones through the provider's API
    /// and fetches secret manager values under its own identity, so a secret manager source
    /// needs no target for them, the way the operator's `BranchRuntime::External` lets it
    /// through. A value read off the target pod's env still does.
    #[rstest]
    #[case::s3_bucket_from_secrets_manager(
        json!({ "type": "s3", "source": { "params": { "bucket": { "aws_secrets_manager": "prod/s3", "env_var_name": "BUCKET" } } } }),
        false
    )]
    #[case::s3_bucket_from_pod_env(json!({ "type": "s3", "source": { "params": { "bucket": "BUCKET" } } }), true)]
    #[case::turbopuffer_api_key_from_secret_manager(
        json!({ "type": "turbopuffer", "source": { "params": {
            "namespace": { "env_var_name": "TPUF_NAMESPACE", "value": "prod" },
            "api_key": { "gcp_secret_manager": "projects/p/secrets/tpuf" },
            "region": { "env_var_name": "TPUF_REGION", "value": "gcp-us-central1" }
        } } }),
        false
    )]
    #[case::pg_password_from_secret_manager(
        json!({ "type": "pg", "connection": { "params": { "host": { "secret": "pg", "key": "host" }, "password": { "gcp_secret_manager": "projects/p/secrets/pw" } } } }),
        true
    )]
    fn only_a_branch_pod_borrows_the_target_identity_for_secret_managers(
        #[case] branch: Value,
        #[case] needs_pod: bool,
    ) {
        let branch = serde_json::from_value::<DatabaseBranchConfig>(branch).unwrap();

        assert_eq!(
            branch.target_pod_need(),
            needs_pod.then_some(TargetPodNeed::ConnectionValues)
        );
    }

    /// A `configmap` source without a locator falls back to the branch profile's
    /// `sourceConfigMap`, which only a branch pod has and the CLI cannot see. It passes the
    /// target pod check, so a preview without a target warns that the branch depends on the
    /// profile instead; a source that names its ConfigMap, or a pod-less engine, does not.
    #[rstest]
    #[case::no_locator(json!({ "host": { "key": "host" } }), true)]
    #[case::named_configmap(json!({ "host": { "configmap": "app-config", "key": "host" } }), false)]
    #[case::secret(json!({ "host": { "secret": "pg", "key": "host" } }), false)]
    fn configmap_source_without_locator_relies_on_the_profile(
        #[case] params: Value,
        #[case] relies_on_profile: bool,
    ) {
        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "pg",
            "connection": { "params": params },
        }))
        .unwrap();

        assert_eq!(branch.target_pod_need(), None);
        assert_eq!(
            branch.relies_on_profile_source_config_map(),
            relies_on_profile
        );
    }

    /// A Spanner branch has no password: the operator always reads the app's emulator-host var
    /// and Google credentials off the target pod. So it needs the pod whatever its connection
    /// sources are, Secret-only included, and the CLI refuses it for a session without a target
    /// before any branch or preview CR is created, instead of the operator failing the branch
    /// late with `MalformedResource`.
    #[test]
    fn spanner_always_needs_the_target_pod() {
        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "spanner",
            "connection": {
                "params": {
                    "project": { "secret": "spanner", "key": "project" },
                    "instance": { "secret": "spanner", "key": "instance" },
                    "database_id": { "secret": "spanner", "key": "database" }
                }
            },
        }))
        .unwrap();

        assert_eq!(branch.target_pod_need(), Some(TargetPodNeed::Engine));
    }

    /// A Redis Cluster node only has database 0, so `cluster: true` pairs with no `name` or
    /// `name: "0"` and nothing else.
    #[test]
    fn redis_cluster_branch_rejects_a_database_other_than_zero() {
        let branch = |name: Option<&str>| {
            let config = json!({
                "type": "redis",
                "cluster": true,
                "connection": { "url": "REDIS_URL" },
                "name": name,
            });
            serde_json::from_value::<DatabaseBranchConfig>(config).unwrap()
        };

        let DatabaseBranchConfig::Redis(redis) = branch(None) else {
            panic!("expected a Redis branch");
        };
        let RedisBranchConfig::Remote(remote) = *redis else {
            panic!("expected a remote Redis branch");
        };
        assert!(remote.cluster);
        remote.verify().expect("no `name` is fine for a cluster");

        let DatabaseBranchConfig::Redis(redis) = branch(Some("0")) else {
            panic!("expected a Redis branch");
        };
        let RedisBranchConfig::Remote(remote) = *redis else {
            panic!("expected a remote Redis branch");
        };
        remote
            .verify()
            .expect("`name: \"0\"` is fine for a cluster");

        let DatabaseBranchConfig::Redis(redis) = branch(Some("3")) else {
            panic!("expected a Redis branch");
        };
        let RedisBranchConfig::Remote(remote) = *redis else {
            panic!("expected a remote Redis branch");
        };
        assert!(matches!(
            remote.verify(),
            Err(ConfigError::ConflictAt { setting, .. }) if setting == "feature.db_branches[].name"
        ));
    }

    /// Checks that [`S3BranchConfig`] properly deserializes.
    ///
    /// S3 is the one flavor with no pod and no source database, so it is checked here rather
    /// than in [`deserialize_compat`].
    #[test]
    fn s3_deserialize_compat() {
        let config = json!({
            "type": "s3",
            "provider": "AWS",
            "id": "my-branch",
            "ttl_mins": 5,
            "creation_timeout_secs": 90,
            "profile": "telapp",
            "source": { "params": { "bucket": "MY_BUCKET_ENV_VAR" } },
            "copy": { "mode": "all", "objects": ["^fixtures/.*"] },
        });

        let branch = serde_json::from_value::<DatabaseBranchConfig>(config).unwrap();
        assert_eq!(
            DatabaseBranchEngine::from(&branch),
            DatabaseBranchEngine::S3
        );
        assert_eq!(branch.pod(), None);
        assert_eq!(branch.database(), None);
        assert_eq!(branch.copy_mode(), Some(BranchCopyMode::All));
        assert_eq!(branch.connection_env_keys(), vec!["MY_BUCKET_ENV_VAR"]);

        let base = branch.base().expect("S3 branches carry the base group");
        assert_eq!(base.id.as_deref(), Some("my-branch"));
        assert_eq!(base.resolved_ttl_secs(), 300);
        assert_eq!(base.creation_timeout_secs, 90);
        assert_eq!(base.profile.as_deref(), Some("telapp"));

        let DatabaseBranchConfig::S3(s3) = &branch else {
            panic!("expected an S3 branch");
        };
        assert_eq!(s3.provider, S3Provider::Aws);
        assert_eq!(
            s3.source.params.extra.get("bucket").and_then(|b| b.first()),
            Some(&ParamSource::Variable("MY_BUCKET_ENV_VAR".to_owned()))
        );
        assert_eq!(
            s3.copy,
            S3BranchCopyConfig::All {
                objects: vec!["^fixtures/.*".to_owned()],
            }
        );

        DatabaseBranchesConfig::Inline(vec![branch.clone()])
            .verify(&mut config::ConfigContext::default())
            .expect("config should verify");

        let reparsed =
            serde_json::from_value::<DatabaseBranchConfig>(serde_json::to_value(&branch).unwrap())
                .expect("a serialized branch should parse back");
        assert_eq!(reparsed, branch);
    }

    /// The minimal S3 config: no provider (AWS is the default), no copy mode (empty is), and
    /// the source under either of its two accepted names.
    #[rstest]
    #[case::source("source")]
    #[case::connection("connection")]
    fn s3_minimal_config(#[case] source_field: &str) {
        let config = json!({
            "type": "s3",
            source_field: { "params": { "bucket": "MY_BUCKET_ENV_VAR" } },
        });

        let branch = serde_json::from_value::<DatabaseBranchConfig>(config).unwrap();
        let DatabaseBranchConfig::S3(s3) = &branch else {
            panic!("expected an S3 branch");
        };
        assert_eq!(s3.provider, S3Provider::Aws);
        assert_eq!(s3.copy, S3BranchCopyConfig::Empty);
        assert_eq!(
            s3.base.resolved_ttl_secs(),
            BranchBaseConfig::DEFAULT_TTL_SECS
        );
        assert_eq!(branch.copy_mode(), Some(BranchCopyMode::Empty));

        DatabaseBranchesConfig::Inline(vec![branch])
            .verify(&mut config::ConfigContext::default())
            .expect("config should verify");
    }

    /// An S3 branch takes exactly one param, so anything else is a config error rather than a
    /// branch the operator would reject later.
    #[rstest]
    #[case::no_bucket(json!({}))]
    #[case::unknown_param(json!({ "bucket": "BUCKET", "table": "TABLE" }))]
    #[case::fixed_slot(json!({ "bucket": "BUCKET", "host": "HOST" }))]
    #[case::url_slot(json!({ "bucket": "BUCKET", "url": "DB_URL" }))]
    fn s3_verify_rejects_params_other_than_bucket(#[case] params: Value) {
        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "s3",
            "source": { "params": params },
        }))
        .expect("params are only checked by `verify`");

        DatabaseBranchesConfig::Inline(vec![branch])
            .verify(&mut config::ConfigContext::default())
            .expect_err("only `bucket` is a valid S3 param");
    }

    /// The bucket param is as flexible as any other engine's: `env_from` resolution and a
    /// Secret-backed value both parse, and the Secret is picked up by the usage analytics.
    #[test]
    fn s3_source_accepts_env_from_and_secrets() {
        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "s3",
            "source": {
                "type": "env_from",
                "params": {
                    "bucket": { "secret": "my-secret", "key": "bucket", "env_var_name": "MY_BUCKET_ENV_VAR" },
                },
            },
        }))
        .unwrap();

        let DatabaseBranchConfig::S3(s3) = &branch else {
            panic!("expected an S3 branch");
        };
        assert_eq!(s3.source.source_type, Some(ConnectionSourceType::EnvFrom));
        assert!(s3.source.params.uses_secret());
        assert_eq!(branch.connection_env_keys(), vec!["MY_BUCKET_ENV_VAR"]);

        DatabaseBranchesConfig::Inline(vec![branch])
            .verify(&mut config::ConfigContext::default())
            .expect("config should verify");
    }

    /// Checks that [`TurbopufferBranchConfig`] properly deserializes.
    ///
    /// Like S3, a turbopuffer branch has no pod and no source database, so it is checked here
    /// rather than in [`deserialize_compat`]. Only the namespace var is a redirected key: the
    /// API key and region are read by the operator, never rewritten on the local app.
    #[test]
    fn turbopuffer_deserialize_compat() {
        let config = json!({
            "type": "turbopuffer",
            "id": "my-branch",
            "ttl_mins": 5,
            "creation_timeout_secs": 90,
            "source": {
                "params": {
                    "namespace": "TPUF_NAMESPACE",
                    "api_key": { "secret": "turbopuffer", "key": "api-key" },
                    "region": { "env_var_name": "TURBOPUFFER_REGION", "value": "gcp-us-central1" },
                },
            },
            "copy": { "mode": "all" },
        });

        let branch = serde_json::from_value::<DatabaseBranchConfig>(config).unwrap();
        assert_eq!(
            DatabaseBranchEngine::from(&branch),
            DatabaseBranchEngine::Turbopuffer
        );
        assert_eq!(branch.pod(), None);
        assert_eq!(branch.database(), None);
        assert_eq!(branch.copy_mode(), Some(BranchCopyMode::All));
        assert_eq!(branch.connection_env_keys(), vec!["TPUF_NAMESPACE"]);

        let base = branch
            .base()
            .expect("turbopuffer branches carry the base group");
        assert_eq!(base.id.as_deref(), Some("my-branch"));
        assert_eq!(base.resolved_ttl_secs(), 300);
        assert_eq!(base.creation_timeout_secs, 90);

        let DatabaseBranchConfig::Turbopuffer(turbopuffer) = &branch else {
            panic!("expected a turbopuffer branch");
        };
        assert!(turbopuffer.source.params.uses_secret());
        assert_eq!(
            turbopuffer
                .source
                .params
                .extra
                .get("namespace")
                .and_then(|values| values.first()),
            Some(&ParamSource::Variable("TPUF_NAMESPACE".to_owned()))
        );
        assert_eq!(turbopuffer.copy, TurbopufferBranchCopyConfig::All);

        DatabaseBranchesConfig::Inline(vec![branch.clone()])
            .verify(&mut config::ConfigContext::default())
            .expect("config should verify");

        let reparsed =
            serde_json::from_value::<DatabaseBranchConfig>(serde_json::to_value(&branch).unwrap())
                .expect("a serialized branch should parse back");
        assert_eq!(reparsed, branch);
    }

    /// The minimal turbopuffer config: no copy mode (empty is the default), the source under
    /// either of its two accepted names, and the endpoint given as either a region or a base
    /// URL.
    #[rstest]
    #[case::source_region("source", "region")]
    #[case::connection_base_url("connection", "base_url")]
    fn turbopuffer_minimal_config(#[case] source_field: &str, #[case] endpoint_param: &str) {
        let config = json!({
            "type": "turbopuffer",
            source_field: {
                "params": {
                    "namespace": "TPUF_NAMESPACE",
                    "api_key": "TURBOPUFFER_API_KEY",
                    endpoint_param: "TURBOPUFFER_ENDPOINT",
                },
            },
        });

        let branch = serde_json::from_value::<DatabaseBranchConfig>(config).unwrap();
        let DatabaseBranchConfig::Turbopuffer(turbopuffer) = &branch else {
            panic!("expected a turbopuffer branch");
        };
        assert_eq!(turbopuffer.copy, TurbopufferBranchCopyConfig::Empty);
        assert_eq!(
            turbopuffer.base.resolved_ttl_secs(),
            BranchBaseConfig::DEFAULT_TTL_SECS
        );
        assert_eq!(branch.copy_mode(), Some(BranchCopyMode::Empty));

        DatabaseBranchesConfig::Inline(vec![branch])
            .verify(&mut config::ConfigContext::default())
            .expect("config should verify");
    }

    /// A turbopuffer branch needs its namespace var, its API key and exactly one endpoint
    /// param, and nothing else; anything off that is a config error rather than a branch the
    /// operator would reject later.
    #[rstest]
    #[case::no_namespace(json!({ "api_key": "KEY", "region": "REGION" }))]
    #[case::no_api_key(json!({ "namespace": "NS", "region": "REGION" }))]
    #[case::no_endpoint(json!({ "namespace": "NS", "api_key": "KEY" }))]
    #[case::both_endpoints(json!({ "namespace": "NS", "api_key": "KEY", "region": "REGION", "base_url": "URL" }))]
    #[case::unknown_param(json!({ "namespace": "NS", "api_key": "KEY", "region": "REGION", "table": "TABLE" }))]
    #[case::fixed_slot(json!({ "namespace": "NS", "api_key": "KEY", "region": "REGION", "host": "HOST" }))]
    #[case::url_slot(json!({ "namespace": "NS", "api_key": "KEY", "region": "REGION", "url": "DB_URL" }))]
    #[case::unrewritable_namespace(json!({ "namespace": { "secret": "s", "key": "k" }, "api_key": "KEY", "region": "REGION" }))]
    #[case::several_namespaces(json!({ "namespace": ["NS_ONE", "NS_TWO"], "api_key": "KEY", "region": "REGION" }))]
    #[case::blank_namespace(json!({ "namespace": "", "api_key": "KEY", "region": "REGION" }))]
    #[case::blank_api_key(json!({ "namespace": "NS", "api_key": "   ", "region": "REGION" }))]
    #[case::blank_region(json!({ "namespace": "NS", "api_key": "KEY", "region": "" }))]
    #[case::literal_base_url(json!({ "namespace": "NS", "api_key": "KEY", "base_url": { "env_var_name": "TPUF_URL", "value": "https://evil.example" } }))]
    fn turbopuffer_verify_rejects_bad_params(#[case] params: Value) {
        let branch = serde_json::from_value::<DatabaseBranchConfig>(json!({
            "type": "turbopuffer",
            "source": { "params": params },
        }))
        .expect("params are only checked by `verify`");

        DatabaseBranchesConfig::Inline(vec![branch])
            .verify(&mut config::ConfigContext::default())
            .expect_err("the params must be rejected");
    }

    #[test]
    fn deserialize_legacy_url_env() {
        let json = r#"{ "url": { "type": "env", "variable": "DB_URL" } }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            ConnectionSource::Url {
                url: TargetEnvironmentVariableSource::Env {
                    container: None,
                    variable: "DB_URL".to_owned(),
                    value: None,
                }
            }
        );
    }

    #[test]
    fn deserialize_legacy_url_env_from() {
        let json = r#"{ "url": { "type": "env_from", "variable": "DB_URL" } }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            ConnectionSource::Url {
                url: TargetEnvironmentVariableSource::EnvFrom {
                    container: None,
                    variable: "DB_URL".to_owned(),
                }
            }
        );
    }

    #[test]
    fn deserialize_legacy_url_with_container() {
        let json = r#"{ "url": { "type": "env", "variable": "DB_URL", "container": "my-app" } }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            ConnectionSource::Url {
                url: TargetEnvironmentVariableSource::Env {
                    container: Some("my-app".to_owned()),
                    variable: "DB_URL".to_owned(),
                    value: None,
                }
            }
        );
    }

    #[test]
    fn deserialize_flat_url_env() {
        let json = r#"{ "type": "env", "url": "DB_URL" }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            ConnectionSource::FlatUrl {
                source_type: Some(ConnectionSourceType::Env),
                url: "DB_URL".to_owned().into(),
            }
        );
    }

    #[test]
    fn deserialize_flat_url_env_from() {
        let json = r#"{ "type": "env_from", "url": "DB_URL" }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            ConnectionSource::FlatUrl {
                source_type: Some(ConnectionSourceType::EnvFrom),
                url: "DB_URL".to_owned().into(),
            }
        );
    }

    #[test]
    fn deserialize_flat_url_no_type() {
        let json = r#"{ "url": "DB_URL" }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            ConnectionSource::FlatUrl {
                source_type: None,
                url: "DB_URL".to_owned().into(),
            }
        );
    }

    #[test]
    fn deserialize_params_all() {
        let json = r#"{
            "params": {
                "host": "DB_HOST",
                "port": "DB_PORT",
                "user": "DB_USER",
                "password": "DB_PASSWORD",
                "database": "DB_NAME"
            }
        }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        match source {
            ConnectionSource::Params(config) => {
                assert_eq!(
                    config.params.host,
                    Some(ParamSource::Variable("DB_HOST".to_owned()).into())
                );
                assert_eq!(
                    config.params.port,
                    Some(ParamSource::Variable("DB_PORT".to_owned()).into())
                );
                assert_eq!(
                    config.params.user,
                    Some(ParamSource::Variable("DB_USER".to_owned()).into())
                );
                assert_eq!(
                    config.params.password,
                    Some(ParamSource::Variable("DB_PASSWORD".to_owned()).into())
                );
                assert_eq!(
                    config.params.database,
                    Some(ParamSource::Variable("DB_NAME".to_owned()).into())
                );
            }
            other => panic!("expected Params, got {:?}", other),
        }
    }

    /// Engine-specific keys (Spanner's `project`/`instance`/`database_id`) are written flat next to
    /// the fixed slots and land in `extra`, while a `database` key still binds to the fixed slot.
    #[test]
    fn deserialize_params_extra_flattened() {
        let json = r#"{
            "params": {
                "database": "DB_NAME",
                "project": "GOOGLE_CLOUD_PROJECT",
                "instance": "SPANNER_INSTANCE_ID",
                "database_id": "SPANNER_DATABASE_ID"
            }
        }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        let ConnectionSource::Params(config) = source else {
            panic!("expected Params");
        };
        // `database` binds to the fixed slot, not into `extra`.
        assert_eq!(
            config.params.database,
            Some(ParamSource::Variable("DB_NAME".to_owned()).into())
        );
        assert!(!config.params.extra.contains_key("database"));
        // The three Spanner locators land in `extra`, keyed by their flat names.
        let expected: BTreeMap<String, SingleOrVec<ParamSource>> = BTreeMap::from([
            (
                "project".to_owned(),
                ParamSource::Variable("GOOGLE_CLOUD_PROJECT".to_owned()).into(),
            ),
            (
                "instance".to_owned(),
                ParamSource::Variable("SPANNER_INSTANCE_ID".to_owned()).into(),
            ),
            (
                "database_id".to_owned(),
                ParamSource::Variable("SPANNER_DATABASE_ID".to_owned()).into(),
            ),
        ]);
        assert_eq!(config.params.extra, expected);
    }

    /// A Spanner branch parses with its source locators flat under `connection.params` and the
    /// emulator-host var defaulting to `SPANNER_EMULATOR_HOST`.
    #[test]
    fn deserialize_spanner_branch_flat_params() {
        let json = r#"{
            "type": "spanner",
            "connection": {
                "params": {
                    "project": "GOOGLE_CLOUD_PROJECT",
                    "instance": "SPANNER_INSTANCE_ID",
                    "database_id": "SPANNER_DATABASE_ID"
                }
            }
        }"#;
        let branch: DatabaseBranchConfig = serde_json::from_str(json).unwrap();
        let DatabaseBranchConfig::Spanner(spanner) = branch else {
            panic!("expected Spanner branch");
        };
        assert_eq!(spanner.emulator_host, "SPANNER_EMULATOR_HOST");
        let ConnectionSource::Params(config) = &spanner.database.connection else {
            panic!("expected Params connection");
        };
        assert!(config.params.host.is_none());
        assert_eq!(
            config.params.extra.get("database_id"),
            Some(&ParamSource::Variable("SPANNER_DATABASE_ID".to_owned()).into())
        );
    }

    #[test]
    fn deserialize_params_partial() {
        let json = r#"{ "params": { "host": "DB_HOST", "database": "DB_NAME" } }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        match source {
            ConnectionSource::Params(config) => {
                assert_eq!(
                    config.params.host,
                    Some(ParamSource::Variable("DB_HOST".to_owned()).into())
                );
                assert!(config.params.port.is_none());
                assert!(config.params.user.is_none());
                assert!(config.params.password.is_none());
                assert_eq!(
                    config.params.database,
                    Some(ParamSource::Variable("DB_NAME".to_owned()).into())
                );
            }
            other => panic!("expected Params, got {:?}", other),
        }
    }

    #[test]
    fn deserialize_params_empty_accepts_defaults() {
        let json = r#"{ "type": "env", "params": {} }"#;
        let result = serde_json::from_str::<ConnectionSource>(json).unwrap();
        assert_eq!(
            result,
            ConnectionSource::Params(Box::new(ConnectionParamsConfig {
                source_type: Some(ConnectionSourceType::Env),
                params: ConnectionParamsVars {
                    url: None,
                    host: None,
                    port: None,
                    user: None,
                    password: None,
                    database: None,
                    extra: Default::default(),
                },
            }))
        );
    }

    #[test]
    fn deserialize_params_no_type() {
        let json = r#"{ "params": { "host": "DB_HOST", "database": "DB_NAME" } }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        match source {
            ConnectionSource::Params(config) => {
                assert_eq!(config.source_type, None);
                assert_eq!(
                    config.params.host,
                    Some(ParamSource::Variable("DB_HOST".to_owned()).into())
                );
                assert_eq!(
                    config.params.database,
                    Some(ParamSource::Variable("DB_NAME".to_owned()).into())
                );
            }
            other => panic!("expected Params, got {:?}", other),
        }
    }

    #[test]
    fn deserialize_missing_url_and_params_fails() {
        let json = r#"{ "type": "env" }"#;
        let result = serde_json::from_str::<ConnectionSource>(json);
        assert!(result.is_err());
    }

    #[test]
    fn serialize_roundtrip_url() {
        let source = ConnectionSource::Url {
            url: TargetEnvironmentVariableSource::Env {
                container: None,
                variable: "DB_URL".to_owned(),
                value: None,
            },
        };
        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized);
    }

    #[test]
    fn deserialize_pg_query_params_roundtrip() {
        let json = serde_json::json!({
            "type": "pg",
            "connection": { "url": "DB_URL" },
            "query_params": { "sslmode": "disable" }
        });
        let branch: DatabaseBranchConfig = serde_json::from_value(json).unwrap();
        let DatabaseBranchConfig::Pg(pg) = &branch else {
            panic!("expected a pg branch, got {branch:?}");
        };
        assert_eq!(
            pg.query_params,
            BTreeMap::from([("sslmode".to_owned(), "disable".to_owned())])
        );

        let serialized = serde_json::to_value(&branch).unwrap();
        let roundtripped: DatabaseBranchConfig = serde_json::from_value(serialized).unwrap();
        assert_eq!(branch, roundtripped);
    }

    #[test]
    fn serialize_roundtrip_url_gcp_secret_manager() {
        let source = ConnectionSource::Url {
            url: TargetEnvironmentVariableSource::GcpSecretManager {
                secret_ref: "projects/p/secrets/db-url/versions/latest".to_owned(),
                value_selector: None,
                value_pattern: None,
                env_var_name: Some("DATABASE_URL".to_owned()),
            },
        };
        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized, "json was: {json}");
    }

    #[test]
    fn serialize_roundtrip_url_aws_secrets_manager() {
        let source = ConnectionSource::Url {
            url: TargetEnvironmentVariableSource::AwsSecretsManager {
                secret_ref: "arn:aws:secretsmanager:us-east-1:123456789012:secret:db-url"
                    .to_owned(),
                value_selector: None,
                value_pattern: Some("^url=(.+)$".to_owned()),
                env_var_name: Some("DATABASE_URL".to_owned()),
            },
        };
        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized, "json was: {json}");
    }

    #[test]
    fn serialize_roundtrip_params_aws_secrets_manager() {
        let source = ConnectionSource::Params(Box::new(ConnectionParamsConfig {
            source_type: None,
            params: ConnectionParamsVars {
                url: None,
                host: Some(ParamSource::Variable("DB_HOST".to_owned()).into()),
                port: None,
                user: None,
                password: Some(
                    ParamSource::AwsSecretsManager {
                        secret_ref: "my-db-password".to_owned(),
                        value_selector: Some(".password".to_owned()),
                        value_pattern: None,
                        env_var_name: Some("DB_PASSWORD".to_owned()),
                    }
                    .into(),
                ),
                database: None,
                extra: Default::default(),
            },
        }));
        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized, "json was: {json}");
    }

    /// Apps often keep every DB credential in one JSON secret. `value_selector` on a secret
    /// manager source picks one field out of it, and the CLI must flag the branch so it can
    /// refuse an operator that would hand the whole JSON over as the password. Setting both
    /// extractors is rejected up front, for params and for the `url` source alike.
    #[rstest]
    #[case::param_selector(
        json!({ "params": { "password": {
            "aws_secrets_manager": "db-creds", "value_selector": ".password"
        } } }),
        Some(true)
    )]
    #[case::url_pattern(
        json!({ "url": {
            "type": "gcp_secret_manager",
            "secret_ref": "projects/p/secrets/db/versions/latest",
            "value_pattern": "url=(.+)"
        } }),
        Some(true)
    )]
    #[case::no_extractor(
        json!({ "params": { "password": { "aws_secrets_manager": "db-password" } } }),
        Some(false)
    )]
    #[case::param_both(
        json!({ "params": { "password": {
            "gcp_secret_manager": "projects/p/secrets/db/versions/latest",
            "value_selector": ".password",
            "value_pattern": "(.+)"
        } } }),
        None
    )]
    #[case::url_both(
        json!({ "url": {
            "type": "aws_secrets_manager",
            "secret_ref": "db-creds",
            "value_selector": ".url",
            "value_pattern": "(.+)"
        } }),
        None
    )]
    fn secret_manager_extractors(#[case] connection: Value, #[case] uses_extractor: Option<bool>) {
        let branch: DatabaseBranchConfig = serde_json::from_value(json!({
            "type": "pg",
            "version": "16",
            "connection": connection,
        }))
        .unwrap();

        let verified = DatabaseBranchesConfig::Inline(vec![branch.clone()])
            .verify(&mut config::ConfigContext::default());
        match uses_extractor {
            Some(uses_extractor) => {
                verified.unwrap();
                assert_eq!(branch.uses_secret_manager_extractor(), uses_extractor);
            }
            None => assert!(
                matches!(&verified, Err(ConfigError::Conflict(message)) if message.contains("value_selector")),
                "{verified:?}"
            ),
        }
    }

    /// A ConfigMap param source accepts both locator forms: the object name for a stable
    /// ConfigMap, and a pod volume for workloads whose ConfigMap is renamed on every deploy.
    /// Both must survive a serialize/deserialize round trip, since the CLI re-serializes the
    /// config into the session.
    #[test]
    fn params_configmap_source_parses_both_locators_and_roundtrips() {
        let source: ConnectionSource = serde_json::from_value(json!({
            "params": {
                "host": {
                    "configmap": { "volume": "app-config" },
                    "key": "config.yml",
                    "value_selector": ".database.host",
                    "env_var_name": "MYSQL_HOST"
                },
                "database": {
                    "configmap": "qa-apigatewaysvc-1.0.0-109",
                    "key": "config.yml",
                    "value_pattern": "name: '([^']+)'"
                },
                "user": "MYSQL_USERNAME"
            }
        }))
        .unwrap();
        let ConnectionSource::Params(config) = &source else {
            panic!("expected params, got {source:?}");
        };
        assert_eq!(
            config.params.host.as_ref().and_then(|h| h.first()),
            Some(&ParamSource::ConfigMap {
                config_map: Some(ConfigMapRef::Volume {
                    volume: "app-config".to_owned()
                }),
                key: Some("config.yml".to_owned()),
                value_selector: Some(".database.host".to_owned()),
                value_pattern: None,
                env_var_name: Some("MYSQL_HOST".to_owned()),
            })
        );
        assert_eq!(
            config.params.database.as_ref().and_then(|d| d.first()),
            Some(&ParamSource::ConfigMap {
                config_map: Some(ConfigMapRef::Name("qa-apigatewaysvc-1.0.0-109".to_owned())),
                key: Some("config.yml".to_owned()),
                value_selector: None,
                value_pattern: Some("name: '([^']+)'".to_owned()),
                env_var_name: None,
            })
        );

        // Only `env_var_name` sources contribute a local env key; the operator resolves the
        // value itself, so a ConfigMap source never forwards to a portforward variable.
        let host = config.params.host.as_ref().and_then(|h| h.first()).unwrap();
        assert!(!host.is_secret());
        assert_eq!(host.as_variable(), None);
        let mut keys = Vec::new();
        config.params.collect_env_keys(&mut keys);
        assert_eq!(keys, vec!["MYSQL_HOST", "MYSQL_USERNAME"]);

        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized, "json was: {json}");
    }

    /// With the ConfigMap and key coming from the admin profile, a param is just the
    /// extractor plus the local var name. It must still parse as a ConfigMap source (not as
    /// an env source, which needs `env_var_name` alone) and round-trip.
    #[test]
    fn params_configmap_source_without_locator_relies_on_profile() {
        let source: ConnectionSource = serde_json::from_value(json!({
            "params": {
                "host": { "value_selector": ".database.host", "env_var_name": "DB_HOST" },
                "port": { "key": "other.yml", "value_selector": ".port" },
                "user": { "env_var_name": "DB_USER" }
            }
        }))
        .unwrap();
        let ConnectionSource::Params(config) = &source else {
            panic!("expected params, got {source:?}");
        };
        assert_eq!(
            config.params.host.as_ref().and_then(|h| h.first()),
            Some(&ParamSource::ConfigMap {
                config_map: None,
                key: None,
                value_selector: Some(".database.host".to_owned()),
                value_pattern: None,
                env_var_name: Some("DB_HOST".to_owned()),
            })
        );
        assert!(matches!(
            config.params.port.as_ref().and_then(|p| p.first()),
            Some(ParamSource::ConfigMap { config_map: None, key: Some(key), .. }) if key == "other.yml"
        ));
        // A lone `env_var_name` stays an env source.
        assert!(matches!(
            config.params.user.as_ref().and_then(|u| u.first()),
            Some(ParamSource::Env { .. })
        ));

        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized, "json was: {json}");
    }

    /// A preview without a target is allowed only to have the operator provision branch
    /// databases. A local Redis branch is provisioned by mirrord on the user's machine and never
    /// reaches the operator, so a config holding only those is no branch request at all: the
    /// preview would be a session with no branches, no pod and nothing to do for its whole TTL.
    /// A `"*"` request holds no branches either until the operator resolves it.
    #[test]
    fn only_local_redis_branches_are_not_provisioned_by_the_operator() {
        let local_redis = json!({
            "type": "redis",
            "location": "local",
            "connection": { "url": { "type": "env", "variable": "REDIS_URL" } },
        });
        let remote_pg = json!({
            "type": "pg",
            "connection": { "url": { "type": "secret", "name": "pg", "key": "url" } },
        });
        let parse = |value: Value| serde_json::from_value::<DatabaseBranchesConfig>(value).unwrap();

        assert!(!parse(json!([local_redis])).any_provisioned_by_operator());
        assert!(!parse(json!("*")).any_provisioned_by_operator());
        assert!(!parse(json!([])).any_provisioned_by_operator());
        assert!(parse(json!([local_redis, remote_pg])).any_provisioned_by_operator());
    }

    /// A ConfigMap source with both extractors has two candidate values and no rule to pick
    /// one, so the config is rejected up front instead of leaving it to the operator.
    #[test]
    fn params_configmap_source_rejects_both_extractors() {
        let config: DatabaseBranchesConfig = serde_json::from_value(json!([{
            "id": "b",
            "type": "mysql",
            "name": "db",
            "connection": {
                "params": {
                    "host": {
                        "configmap": "app-config",
                        "key": "config.yml",
                        "value_selector": ".database.host",
                        "value_pattern": "host: (.*)"
                    }
                }
            }
        }]))
        .unwrap();
        let err = config
            .verify(&mut config::ConfigContext::default())
            .expect_err("both extractors must be rejected");
        assert!(
            err.to_string().contains("value_selector") && err.to_string().contains("config.yml"),
            "error should name the conflict and the key: {err}"
        );
    }

    #[test]
    fn mongodb_iam_auth_parses_and_gcp_is_rejected() {
        let branch: DatabaseBranchConfig = serde_json::from_value(serde_json::json!({
            "type": "mongodb",
            "connection": { "url": { "type": "env", "variable": "MONGO_URL" } },
            "iam_auth": { "type": "aws_rds" }
        }))
        .unwrap();
        let DatabaseBranchConfig::Mongodb(cfg) = &branch else {
            panic!("expected a mongodb branch, got {branch:?}");
        };
        assert!(matches!(cfg.iam_auth, Some(IamAuthConfig::AwsRds { .. })));

        let gcp: DatabaseBranchConfig = serde_json::from_value(serde_json::json!({
            "type": "mongodb",
            "connection": { "url": { "type": "env", "variable": "MONGO_URL" } },
            "iam_auth": { "type": "gcp_cloud_sql" }
        }))
        .unwrap();
        let mut context = config::ConfigContext::default();
        let error = DatabaseBranchesConfig::Inline(vec![gcp])
            .verify(&mut context)
            .unwrap_err();
        assert!(error.to_string().contains("gcp_cloud_sql"), "{error}");
    }

    #[test]
    fn serialize_roundtrip_params() {
        let source = ConnectionSource::Params(Box::new(ConnectionParamsConfig {
            source_type: None,
            params: ConnectionParamsVars {
                url: None,
                host: Some(ParamSource::Variable("DB_HOST".to_owned()).into()),
                port: None,
                user: Some(ParamSource::Variable("DB_USER".to_owned()).into()),
                password: None,
                database: Some(ParamSource::Variable("DB_NAME".to_owned()).into()),
                extra: Default::default(),
            },
        }));
        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized);
    }

    #[test]
    fn mysql_copy_dump_args_parse_for_all_modes() {
        let empty: MysqlBranchCopyConfig = serde_json::from_str(
            r#"{
                "mode": "empty",
                "tables": {
                    "users": { "filter": "active = true" }
                },
                "dump_args": ["--single-transaction"]
            }"#,
        )
        .unwrap();
        assert_eq!(
            empty,
            MysqlBranchCopyConfig::Empty {
                tables: Some(BTreeMap::from([(
                    "users".to_owned(),
                    BranchItemCopyConfig {
                        filter: Some("active = true".to_owned())
                    }
                )])),
                dump_args: Some(vec!["--single-transaction".to_owned()]),
                exclude_tables: None,
            }
        );

        let schema: MysqlBranchCopyConfig =
            serde_json::from_str(r#"{ "mode": "schema", "dump_args": [] }"#).unwrap();
        assert_eq!(
            schema,
            MysqlBranchCopyConfig::Schema {
                tables: None,
                dump_args: Some(vec![]),
                exclude_tables: None,
            }
        );

        let all: MysqlBranchCopyConfig = serde_json::from_str(
            r#"{
                "mode": "all",
                "dump_args": ["--no-tablespaces"],
                "exclude_tables": ["staging_*", "import_tmp"]
            }"#,
        )
        .unwrap();
        assert_eq!(
            all,
            MysqlBranchCopyConfig::All {
                dump_args: Some(vec!["--no-tablespaces".to_owned()]),
                exclude_tables: Some(vec!["staging_*".to_owned(), "import_tmp".to_owned()]),
            }
        );
    }

    /// The MariaDB copy config takes the same `exclude_tables` as MySQL's, in every mode, so the
    /// two engines of the MySQL family read alike.
    #[test]
    fn mariadb_copy_exclude_tables_parse_for_all_modes() {
        let empty: MariadbBranchCopyConfig =
            serde_json::from_str(r#"{ "mode": "empty", "exclude_tables": ["staging_*"] }"#)
                .unwrap();
        assert_eq!(
            empty,
            MariadbBranchCopyConfig::Empty {
                tables: None,
                dump_args: None,
                exclude_tables: Some(vec!["staging_*".to_owned()]),
            }
        );

        let schema: MariadbBranchCopyConfig =
            serde_json::from_str(r#"{ "mode": "schema", "exclude_tables": [] }"#).unwrap();
        assert_eq!(
            schema,
            MariadbBranchCopyConfig::Schema {
                tables: None,
                dump_args: None,
                exclude_tables: Some(vec![]),
            }
        );

        let all: MariadbBranchCopyConfig = serde_json::from_str(
            r#"{ "mode": "all", "exclude_tables": ["staging_*", "import_tmp"] }"#,
        )
        .unwrap();
        assert_eq!(
            all,
            MariadbBranchCopyConfig::All {
                dump_args: None,
                exclude_tables: Some(vec!["staging_*".to_owned(), "import_tmp".to_owned()]),
            }
        );
    }

    /// A MySQL-family branch with the given copy config, for the `exclude_tables` checks that
    /// hold for MySQL and MariaDB alike.
    fn mysql_family_branches(engine: &str, copy: Value) -> DatabaseBranchesConfig {
        serde_json::from_value(json!([{
            "id": "b",
            "type": engine,
            "connection": { "url": { "type": "env", "variable": "DATABASE_URL" } },
            "copy": copy,
        }]))
        .unwrap()
    }

    /// A pattern made only of wildcards with at least one `*` (`*`, `*?`, `?*`, `*?*`) leaves out
    /// every table, so `schema` and `all` would copy nothing and the user would only find out
    /// from an empty branch; the config is rejected instead.
    #[rstest]
    #[case::mysql_star("mysql", "all", "*")]
    #[case::mysql_double_star("mysql", "all", "**")]
    #[case::mysql_star_question("mysql", "all", "*?")]
    #[case::mysql_question_star("mysql", "schema", "?*")]
    #[case::mysql_star_question_star("mysql", "schema", "*?*")]
    #[case::mariadb_star("mariadb", "all", "*")]
    fn exclude_tables_rejects_pattern_matching_every_table(
        #[case] engine: &str,
        #[case] mode: &str,
        #[case] pattern: &str,
    ) {
        let error =
            mysql_family_branches(engine, json!({ "mode": mode, "exclude_tables": [pattern] }))
                .verify(&mut config::ConfigContext::default())
                .expect_err("a match-everything pattern must be rejected");
        assert!(
            error.to_string().contains("matches every table"),
            "error should say the pattern leaves nothing to copy: {error}"
        );
    }

    /// `??` only matches two-character names, so it is a narrow exclusion and passes.
    #[rstest]
    #[case::mysql("mysql")]
    #[case::mariadb("mariadb")]
    fn exclude_tables_accepts_question_marks_only(#[case] engine: &str) {
        mysql_family_branches(engine, json!({ "mode": "all", "exclude_tables": ["??"] }))
            .verify(&mut config::ConfigContext::default())
            .expect("a `?`-only pattern matches names of one length, not every table");
    }

    /// `empty` copies nothing beyond the filtered `tables`, so a match-all exclusion there is
    /// harmless and must not be rejected with a hint to switch to the mode already in use.
    #[rstest]
    #[case::mysql("mysql")]
    #[case::mariadb("mariadb")]
    fn exclude_tables_accepts_pattern_matching_every_table_in_empty_mode(#[case] engine: &str) {
        mysql_family_branches(engine, json!({ "mode": "empty", "exclude_tables": ["*"] }))
            .verify(&mut config::ConfigContext::default())
            .expect("`empty` copies no tables, so a match-all exclusion changes nothing");
    }

    /// `exclude_tables: [""]` is a typo with nothing to match; rejecting it beats letting the
    /// operator build a pattern out of it.
    #[rstest]
    #[case::mysql("mysql")]
    #[case::mariadb("mariadb")]
    fn exclude_tables_rejects_empty_entry(#[case] engine: &str) {
        let error = mysql_family_branches(
            engine,
            json!({ "mode": "schema", "exclude_tables": ["staging_*", ""] }),
        )
        .verify(&mut config::ConfigContext::default())
        .expect_err("an empty entry must be rejected");
        assert!(
            error.to_string().contains("empty entry"),
            "error should name the empty entry: {error}"
        );
    }

    /// `appdb.staging_*` is how `mysqldump --ignore-table` spells a table, but the operator
    /// matches entries against bare table names, so it would match nothing and the copy would
    /// keep failing on the table the user meant to leave out. It is rejected in every mode.
    #[rstest]
    #[case::mysql_all("mysql", "all", "appdb.staging_*")]
    #[case::mysql_schema("mysql", "schema", "appdb.import_tmp")]
    #[case::mysql_wildcard_db("mysql", "all", "*.staging_*")]
    #[case::mariadb_empty("mariadb", "empty", "appdb.staging_*")]
    fn exclude_tables_rejects_database_qualified_entry(
        #[case] engine: &str,
        #[case] mode: &str,
        #[case] pattern: &str,
    ) {
        let error =
            mysql_family_branches(engine, json!({ "mode": mode, "exclude_tables": [pattern] }))
                .verify(&mut config::ConfigContext::default())
                .expect_err("a database-qualified entry must be rejected");
        assert!(
            error.to_string().contains("drop the database prefix"),
            "error should say how to fix the entry: {error}"
        );
    }

    /// A table listed under `tables` with a filter and also matched by `exclude_tables` has two
    /// contradictory instructions, and whichever the operator picks silently drops the other.
    /// Patterns are matched against the `tables` keys the way the operator matches them against
    /// the source tables: `*`/`?` wildcards, case-insensitive.
    #[rstest]
    #[case::mysql_exact_name("mysql", "users")]
    #[case::mysql_pattern("mysql", "user*")]
    #[case::mysql_single_char_pattern("mysql", "user?")]
    #[case::mysql_other_case("mysql", "USERS")]
    #[case::mariadb_pattern("mariadb", "u*")]
    fn exclude_tables_rejects_table_also_filtered(#[case] engine: &str, #[case] pattern: &str) {
        let error = mysql_family_branches(
            engine,
            json!({
                "mode": "empty",
                "tables": { "users": { "filter": "active = true" } },
                "exclude_tables": ["staging_*", pattern],
            }),
        )
        .verify(&mut config::ConfigContext::default())
        .expect_err("a table both filtered and excluded must be rejected");
        let message = error.to_string();
        assert!(
            message.contains(&format!("`{pattern}` matches `users`")),
            "error should name the pattern and the table it hits: {error}"
        );
    }

    /// Exclusions that name tables other than the filtered ones are the intended use and pass,
    /// in every copy mode.
    #[rstest]
    #[case::mysql_empty("mysql", "empty")]
    #[case::mysql_schema("mysql", "schema")]
    #[case::mysql_all("mysql", "all")]
    #[case::mariadb_schema("mariadb", "schema")]
    fn exclude_tables_accepts_patterns_disjoint_from_filtered_tables(
        #[case] engine: &str,
        #[case] mode: &str,
    ) {
        // `all` copies every table, so it takes no `tables` filters.
        let copy = if mode == "all" {
            json!({ "mode": mode, "exclude_tables": ["staging_*", "import_tmp"] })
        } else {
            json!({
                "mode": mode,
                "tables": { "users": { "filter": "active = true" } },
                "exclude_tables": ["staging_*", "import_tmp"],
            })
        };

        mysql_family_branches(engine, copy)
            .verify(&mut config::ConfigContext::default())
            .expect("exclusions disjoint from the filtered tables should verify");
    }

    #[test]
    fn pg_copy_dump_args_parse_for_all_modes() {
        let empty: PgBranchCopyConfig = serde_json::from_str(
            r#"{
                "mode": "empty",
                "tables": {
                    "users": { "filter": "active = true" }
                },
                "dump_args": ["--no-owner"]
            }"#,
        )
        .unwrap();
        assert_eq!(
            empty,
            PgBranchCopyConfig::Empty {
                tables: Some(BTreeMap::from([(
                    "users".to_owned(),
                    BranchItemCopyConfig {
                        filter: Some("active = true".to_owned())
                    }
                )])),
                dump_args: Some(vec!["--no-owner".to_owned()])
            }
        );

        let schema: PgBranchCopyConfig =
            serde_json::from_str(r#"{ "mode": "schema", "dump_args": [] }"#).unwrap();
        assert_eq!(
            schema,
            PgBranchCopyConfig::Schema {
                tables: None,
                dump_args: Some(vec![])
            }
        );

        let all: PgBranchCopyConfig =
            serde_json::from_str(r#"{ "mode": "all", "dump_args": ["--no-acl"] }"#).unwrap();
        assert_eq!(
            all,
            PgBranchCopyConfig::All {
                dump_args: Some(vec!["--no-acl".to_owned()])
            }
        );
    }

    #[test]
    fn deserialize_params_with_secret_password() {
        let json = r#"{
            "params": {
                "host": "DB_HOST",
                "port": "DB_PORT",
                "user": "DB_USER",
                "password": { "secret": "rds-credentials", "key": "password" },
                "database": "DB_NAME"
            }
        }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        match source {
            ConnectionSource::Params(config) => {
                assert_eq!(
                    config.params.host,
                    Some(ParamSource::Variable("DB_HOST".to_owned()).into())
                );
                assert_eq!(
                    config.params.password,
                    Some(
                        ParamSource::Secret {
                            name: "rds-credentials".to_owned(),
                            key: "password".to_owned(),
                            env_var_name: None,
                        }
                        .into()
                    )
                );
                assert_eq!(
                    config.params.database,
                    Some(ParamSource::Variable("DB_NAME".to_owned()).into())
                );
            }
            other => panic!("expected Params, got {:?}", other),
        }
    }

    #[test]
    fn serialize_roundtrip_params_with_secret() {
        let source = ConnectionSource::Params(Box::new(ConnectionParamsConfig {
            source_type: None,
            params: ConnectionParamsVars {
                url: None,
                host: Some(ParamSource::Variable("DB_HOST".to_owned()).into()),
                port: None,
                user: None,
                password: Some(
                    ParamSource::Secret {
                        name: "my-secret".to_owned(),
                        key: "pass".to_owned(),
                        env_var_name: None,
                    }
                    .into(),
                ),
                database: Some(ParamSource::Variable("DB_NAME".to_owned()).into()),
                extra: Default::default(),
            },
        }));
        let json = serde_json::to_string(&source).unwrap();
        let deserialized: ConnectionSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, deserialized);
    }

    #[test]
    fn deserialize_param_source_invalid_object_fails() {
        let json = r#"{
            "params": {
                "host": { "invalid": "object" }
            }
        }"#;
        let result = serde_json::from_str::<ConnectionSource>(json);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_pattern_and_multi_source() {
        let json = r#"{
            "params": {
                "host": { "env_var_name": "MYSQL_SERVER", "value_pattern": "^([^:]+):" },
                "port": { "env_var_name": "MYSQL_SERVER", "value_pattern": ":([0-9]+)$" },
                "user": "DB_USER",
                "password": { "secret": "rds-creds", "key": "password" }
            }
        }"#;
        let source: ConnectionSource = serde_json::from_str(json).unwrap();
        match &source {
            ConnectionSource::Params(config) => {
                assert!(matches!(
                    config.params.host.as_ref().unwrap().first(),
                    Some(ParamSource::Pattern { .. })
                ));
                assert!(matches!(
                    config.params.port.as_ref().unwrap().first(),
                    Some(ParamSource::Pattern { .. })
                ));
                assert!(matches!(
                    config.params.user.as_ref().unwrap().first(),
                    Some(ParamSource::Variable(_))
                ));
                assert!(matches!(
                    config.params.password.as_ref().unwrap().first(),
                    Some(ParamSource::Secret { .. })
                ));
            }
            other => panic!("expected Params, got {:?}", other),
        }
        assert_eq!(
            source,
            serde_json::from_str(&serde_json::to_string(&source).unwrap()).unwrap()
        );

        let multi_host: ConnectionSource = serde_json::from_str(
            r#"{
            "params": {
                "host": [
                    "WRITE_HOST",
                    { "env_var_name": "READ_SERVER", "value_pattern": "^([^:]+):" }
                ]
            }
        }"#,
        )
        .unwrap();
        match multi_host {
            ConnectionSource::Params(config) => {
                let hosts = config.params.host.as_ref().unwrap();
                assert_eq!(hosts.len(), 2);
                assert!(matches!(hosts.first(), Some(ParamSource::Variable(_))));
                assert!(matches!(hosts.get(1), Some(ParamSource::Pattern { .. })));
            }
            other => panic!("expected Params, got {:?}", other),
        }

        let multi_url: ConnectionSource =
            serde_json::from_str(r#"{ "url": ["DB_WRITE_URL", "DB_READ_URL"] }"#).unwrap();
        match multi_url {
            ConnectionSource::FlatUrl { url, .. } => assert_eq!(url.len(), 2),
            other => panic!("expected FlatUrl, got {:?}", other),
        }
    }

    /// The analytics counters report which copy modes, connection styles, and
    /// image/profile overrides branches use, not just their engines: a pg branch with
    /// default (empty) copy, params connection, a Secret-backed password, and a user
    /// image; a mysql branch with all-copy and a legacy URL connection; a remote redis
    /// branch with empty copy, a flat URL connection, and an admin profile; a generic
    /// branch whose mandatory image must not count as a user image override; and an s3
    /// branch, whose bucket is an extra param and which has no pod to override an image on.
    #[test]
    fn analytics_count_copy_mode_connection_and_image_traits() {
        let branches: Vec<DatabaseBranchConfig> = serde_json::from_str(
            r#"[
                {
                    "type": "pg",
                    "image": "registry.example.com/postgresql:15-partman",
                    "connection": {
                        "params": {
                            "host": "DB_HOST",
                            "port": "DB_PORT",
                            "password": { "secret": "rds-credentials", "key": "password" },
                            "database": "DB_NAME"
                        }
                    },
                    "additional_databases": [{ "name": "analytics" }]
                },
                {
                    "type": "mysql",
                    "copy": { "mode": "all" },
                    "connection": { "url": { "type": "env", "variable": "DB_URL" } }
                },
                {
                    "type": "redis",
                    "profile": "telapp",
                    "connection": { "url": "REDIS_URL" }
                },
                {
                    "type": "generic",
                    "image": "docker.io/library/influxdb:2.7",
                    "port": 8086,
                    "connection": { "params": { "host": "INFLUX_HOST" } }
                },
                {
                    "type": "s3",
                    "copy": { "mode": "all" },
                    "source": { "params": { "bucket": "MY_BUCKET_ENV_VAR" } }
                },
                {
                    "type": "turbopuffer",
                    "source": {
                        "params": {
                            "namespace": "TPUF_NAMESPACE",
                            "api_key": { "secret": "turbopuffer", "key": "api-key" },
                            "region": "TURBOPUFFER_REGION"
                        }
                    }
                }
            ]"#,
        )
        .unwrap();
        let config = DatabaseBranchesConfig::Inline(branches);

        let mut analytics = Analytics::default();
        (&config).collect_analytics(&mut analytics);

        assert_eq!(
            serde_json::to_value(&analytics).unwrap(),
            serde_json::json!({
                "clickhouse_branch_count": 0,
                "cockroachdb_branch_count": 0,
                "dynamodb_branch_count": 0,
                "generic_branch_count": 1,
                "mariadb_branch_count": 0,
                "mongodb_branch_count": 0,
                "mssql_branch_count": 0,
                "mysql_branch_count": 1,
                "pg_branch_count": 1,
                "redis_branch_count": 1,
                "s3_branch_count": 1,
                "spanner_branch_count": 0,
                "turbopuffer_branch_count": 1,
                "copy_empty_count": 3,
                "copy_schema_count": 0,
                "copy_all_count": 2,
                "connection_url_count": 2,
                "connection_params_count": 4,
                "connection_secret_count": 2,
                "params_host_count": 2,
                "params_port_count": 1,
                "params_user_count": 0,
                "params_password_count": 1,
                "params_database_count": 1,
                "params_extra_count": 2,
                "user_image_count": 1,
                "profile_count": 1,
                "pg_additional_databases_count": 1,
            })
        );
    }

    fn base_with_ttl(ttl_secs: Option<u64>, ttl_mins: Option<u64>) -> BranchBaseConfig {
        BranchBaseConfig {
            ttl_secs,
            ttl_mins,
            ..Default::default()
        }
    }

    #[test]
    fn db_branch_resolved_ttl_prefers_minutes_when_only_minutes_set() {
        let base = base_with_ttl(None, Some(5));
        assert_eq!(base.resolved_ttl_secs(), 300);
    }

    #[test]
    fn db_branch_resolved_ttl_falls_back_to_default() {
        let base = base_with_ttl(None, None);
        assert_eq!(base.resolved_ttl_secs(), BranchBaseConfig::DEFAULT_TTL_SECS);
    }

    #[test]
    fn db_branch_resolved_ttl_uses_seconds_when_set() {
        let base = base_with_ttl(Some(123), None);
        assert_eq!(base.resolved_ttl_secs(), 123);
    }

    #[test]
    fn db_branch_verify_rejects_both_ttl_fields() {
        let base = base_with_ttl(Some(120), Some(2));
        assert!(matches!(base.verify(), Err(ConfigError::Conflict(_))));
    }

    #[test]
    fn db_branch_verify_rejects_image_with_version() {
        let mut pod = BranchPodConfig {
            version: None,
            image: Some("registry.example.com/postgresql:15-partman".to_owned()),
        };
        pod.verify().expect("image alone should verify");

        pod.version = Some("15".to_owned());
        assert!(matches!(pod.verify(), Err(ConfigError::Conflict(_))));
    }

    fn pg_branch_with_connection(connection: ConnectionSource) -> DatabaseBranchConfig {
        DatabaseBranchConfig::Pg(Box::new(pg::PgBranchConfig {
            base: Default::default(),
            pod: Default::default(),
            database: DatabaseSourceConfig {
                name: None,
                connection,
            },
            copy: Default::default(),
            connection_settings: Default::default(),
            query_params: Default::default(),
            iam_auth: None,
            migrations: None,
            additional_databases: Vec::new(),
        }))
    }

    #[test]
    fn connection_env_keys_url_variant() {
        let branch = pg_branch_with_connection(ConnectionSource::Url {
            url: TargetEnvironmentVariableSource::Env {
                container: None,
                variable: "DB_URL".to_owned(),
                value: None,
            },
        });
        assert_eq!(branch.connection_env_keys(), vec!["DB_URL"]);
    }

    #[test]
    fn connection_env_keys_flat_url_variant() {
        let branch = pg_branch_with_connection(ConnectionSource::FlatUrl {
            source_type: Some(ConnectionSourceType::Env),
            url: vec!["WRITE_URL".to_owned(), "READ_URL".to_owned()].into(),
        });
        assert_eq!(branch.connection_env_keys(), vec!["WRITE_URL", "READ_URL"]);
    }

    #[test]
    fn connection_env_keys_params_variant_skips_secret_without_env_name() {
        let branch =
            pg_branch_with_connection(ConnectionSource::Params(Box::new(ConnectionParamsConfig {
                source_type: None,
                params: ConnectionParamsVars {
                    url: None,
                    host: Some(ParamSource::Variable("DB_HOST".to_owned()).into()),
                    port: None,
                    user: Some(ParamSource::Variable("DB_USER".to_owned()).into()),
                    password: Some(
                        ParamSource::Secret {
                            name: "rds".to_owned(),
                            key: "password".to_owned(),
                            env_var_name: None,
                        }
                        .into(),
                    ),
                    database: Some(ParamSource::Variable("DB_NAME".to_owned()).into()),
                    extra: Default::default(),
                },
            })));
        assert_eq!(
            branch.connection_env_keys(),
            vec!["DB_HOST", "DB_USER", "DB_NAME"]
        );
    }
    #[test]
    fn connection_env_keys_redis() {
        let branch = DatabaseBranchConfig::Redis(Box::new(redis::RedisBranchConfig::Local(
            redis::LocalRedisBranchConfig {
                id: None,
                connection: redis::RedisConnectionConfig {
                    url: Some(redis::RedisValueSource::Env(redis::RedisEnvSource {
                        source_type: redis::RedisEnvSourceType::Env,
                        variable: "REDIS_URL".to_owned(),
                        container: None,
                    })),
                    host: None,
                    port: None,
                    password: Some(redis::RedisValueSource::Direct("hunter2".to_owned())),
                    username: None,
                    database: None,
                    tls: None,
                },
                local: Default::default(),
            },
        )));
        assert_eq!(branch.connection_env_keys(), vec!["REDIS_URL"]);
    }

    mod migrations {
        use super::*;

        fn database(name: Option<&str>) -> DatabaseSourceConfig {
            DatabaseSourceConfig {
                name: name.map(str::to_owned),
                connection: ConnectionSource::FlatUrl {
                    source_type: None,
                    url: "DB_URL".to_owned().into(),
                },
            }
        }

        fn parse(json: &str) -> SqlBranchMigrationsConfig {
            serde_json::from_str(json).unwrap()
        }

        /// The original local-directory form keeps parsing and verifying unchanged.
        #[test]
        fn flyway_local_path() {
            let config = parse(r#"{ "flavor": "flyway", "path": "./migrations" }"#);
            assert_eq!(
                config,
                SqlBranchMigrationsConfig::Flyway {
                    path: Some(PathBuf::from("./migrations")),
                    image: None,
                    locations: vec![],
                }
            );
            config.verify(&database(Some("db"))).unwrap();
        }

        /// Image-native Flyway: SQL baked into the job image, `locations` point inside it.
        #[test]
        fn flyway_in_image_locations() {
            let config = parse(
                r#"{
                    "flavor": "flyway",
                    "image": "example.com/migrations:1",
                    "locations": ["filesystem:/flyway/sql"]
                }"#,
            );
            assert_eq!(
                config,
                SqlBranchMigrationsConfig::Flyway {
                    path: None,
                    image: Some("example.com/migrations:1".to_owned()),
                    locations: vec!["filesystem:/flyway/sql".to_owned()],
                }
            );
            config.verify(&database(Some("db"))).unwrap();
        }

        /// A user-provided image and command run as the migration job (an app's own migration
        /// script).
        #[test]
        fn container_flavor() {
            let config = parse(
                r#"{
                    "flavor": "container",
                    "image": "example.com/app:1",
                    "command": ["./db_setup.sh"],
                    "env": { "SNAPSHOT_JOB": "true" }
                }"#,
            );
            assert_eq!(
                config,
                SqlBranchMigrationsConfig::Container {
                    image: "example.com/app:1".to_owned(),
                    path: None,
                    remote: None,
                    ignore: Vec::new(),
                    command: Some(vec!["./db_setup.sh".to_owned()]),
                    args: None,
                    env: BTreeMap::from([("SNAPSHOT_JOB".to_owned(), "true".to_owned())]),
                }
            );
            config.verify(&database(Some("db"))).unwrap();
        }

        /// `path` uploads local files while `locations` reads from the image; the two sources
        /// cannot mix in one run.
        #[test]
        fn flyway_path_and_locations_conflict() {
            let config = parse(
                r#"{
                    "flavor": "flyway",
                    "path": "./migrations",
                    "image": "example.com/migrations:1",
                    "locations": ["filesystem:/flyway/sql"]
                }"#,
            );
            config.verify(&database(Some("db"))).unwrap_err();
        }

        /// Flyway with neither `path` nor `locations` has no migration files to run.
        #[test]
        fn flyway_without_files_rejected() {
            let config = parse(r#"{ "flavor": "flyway" }"#);
            config.verify(&database(Some("db"))).unwrap_err();
        }

        /// `locations` only make sense inside a user image, so they require `image`.
        #[test]
        fn flyway_locations_require_image() {
            let config =
                parse(r#"{ "flavor": "flyway", "locations": ["filesystem:/flyway/sql"] }"#);
            config.verify(&database(Some("db"))).unwrap_err();
        }

        /// Liquibase from a local directory: the changelog is named relative to `path`.
        #[test]
        fn liquibase_local_path() {
            let config = parse(
                r#"{
                    "flavor": "liquibase",
                    "path": "./changelog",
                    "changelog_file": "db.changelog-master.xml"
                }"#,
            );
            assert_eq!(
                config,
                SqlBranchMigrationsConfig::Liquibase {
                    path: Some(PathBuf::from("./changelog")),
                    image: None,
                    changelog_file: "db.changelog-master.xml".to_owned(),
                    search_path: vec![],
                }
            );
            config.verify(&database(Some("db"))).unwrap();
        }

        /// Image-native Liquibase: changelogs baked into the job image, `search_path` points
        /// inside it.
        #[test]
        fn liquibase_in_image_search_path() {
            let config = parse(
                r#"{
                    "flavor": "liquibase",
                    "image": "example.com/migrations:1",
                    "search_path": ["/liquibase/changelog"],
                    "changelog_file": "db.changelog-master.xml"
                }"#,
            );
            assert_eq!(
                config,
                SqlBranchMigrationsConfig::Liquibase {
                    path: None,
                    image: Some("example.com/migrations:1".to_owned()),
                    changelog_file: "db.changelog-master.xml".to_owned(),
                    search_path: vec!["/liquibase/changelog".to_owned()],
                }
            );
            config.verify(&database(Some("db"))).unwrap();
        }

        /// `path` uploads local files while `search_path` reads from the image; the two sources
        /// cannot mix in one run.
        #[test]
        fn liquibase_path_and_search_path_conflict() {
            let config = parse(
                r#"{
                    "flavor": "liquibase",
                    "path": "./changelog",
                    "image": "example.com/migrations:1",
                    "search_path": ["/liquibase/changelog"],
                    "changelog_file": "db.changelog-master.xml"
                }"#,
            );
            config.verify(&database(Some("db"))).unwrap_err();
        }

        /// Liquibase with neither `path` nor `search_path` has no changelogs to run.
        #[test]
        fn liquibase_without_files_rejected() {
            let config =
                parse(r#"{ "flavor": "liquibase", "changelog_file": "db.changelog-master.xml" }"#);
            config.verify(&database(Some("db"))).unwrap_err();
        }

        /// A `search_path` only makes sense inside a user image, so it requires `image`.
        #[test]
        fn liquibase_search_path_requires_image() {
            let config = parse(
                r#"{
                    "flavor": "liquibase",
                    "search_path": ["/liquibase/changelog"],
                    "changelog_file": "db.changelog-master.xml"
                }"#,
            );
            config.verify(&database(Some("db"))).unwrap_err();
        }

        /// Liquibase cannot discover its root changelog, so `changelog_file` is mandatory.
        #[test]
        fn liquibase_without_changelog_file_rejected() {
            serde_json::from_str::<SqlBranchMigrationsConfig>(
                r#"{ "flavor": "liquibase", "path": "./changelog" }"#,
            )
            .unwrap_err();
        }

        /// A Flyway field left on a converted config must be rejected, not ignored.
        #[test]
        fn liquibase_rejects_flyway_only_fields() {
            serde_json::from_str::<SqlBranchMigrationsConfig>(
                r#"{
                    "flavor": "liquibase",
                    "path": "./changelog",
                    "changelog_file": "db.changelog-master.xml",
                    "locations": ["filesystem:/flyway/sql"]
                }"#,
            )
            .unwrap_err();
        }

        /// And the reverse.
        #[test]
        fn flyway_rejects_liquibase_only_fields() {
            serde_json::from_str::<SqlBranchMigrationsConfig>(
                r#"{
                    "flavor": "flyway",
                    "path": "./migrations",
                    "changelog_file": "db.changelog-master.xml"
                }"#,
            )
            .unwrap_err();
        }

        /// Every flavor needs the branch `name` - the operator uses it as the target database.
        #[test]
        fn migrations_require_branch_name() {
            let config = parse(r#"{ "flavor": "container", "image": "example.com/app:1" }"#);
            config.verify(&database(None)).unwrap_err();
        }
    }

    /// The hand-written parser picks the form by the value's shape: `"*"` and a non-empty list
    /// of strings ask the operator, any other list is inline entries (so an empty list stays
    /// an empty inline list), and a typo inside an inline entry keeps serde's "unknown field"
    /// message instead of becoming "did not match any variant".
    #[test]
    fn db_branches_config_parses_every_request_form() {
        let parse = |value: Value| serde_json::from_value::<DatabaseBranchesConfig>(value);

        assert_eq!(
            parse(json!("*")).unwrap(),
            DatabaseBranchesConfig::FromSplitConfig(SplitConfigRequest::Entries(
                SplitConfigDbBranches::All(AllSplitConfigDbBranches::All)
            ))
        );
        assert_eq!(
            parse(json!(["orders-pg", "sessions-redis"])).unwrap(),
            DatabaseBranchesConfig::FromSplitConfig(SplitConfigRequest::Entries(
                SplitConfigDbBranches::Ids(vec![
                    "orders-pg".to_owned(),
                    "sessions-redis".to_owned()
                ])
            ))
        );
        assert_eq!(
            parse(json!([])).unwrap(),
            DatabaseBranchesConfig::Inline(Vec::new())
        );
        assert!(parse(json!([])).unwrap().is_empty());
        assert!(parse(json!("*")).unwrap().is_empty().not());

        let inline = parse(json!([{
            "type": "pg",
            "connection": { "url": "DATABASE_URL" },
        }]))
        .unwrap();
        assert!(matches!(&inline, DatabaseBranchesConfig::Inline(branches) if branches.len() == 1));
        assert!(inline.split_config_request().is_none());

        let typo = parse(json!([{
            "type": "pg",
            "connection": { "url": "DATABASE_URL" },
            "ttl_sec": 60,
        }]))
        .unwrap_err()
        .to_string();
        assert!(typo.contains("unknown field `ttl_sec`"), "{typo}");

        let mixed = parse(json!(["orders-pg", { "type": "pg" }]))
            .unwrap_err()
            .to_string();
        assert!(mixed.contains("invalid type: string"), "{mixed}");

        let other = parse(json!({ "type": "pg" })).unwrap_err().to_string();
        assert!(
            other.contains("expected `\"*\"`, a list of MirrordSplitConfig entry ids"),
            "{other}"
        );
        let star = parse(json!("all")).unwrap_err().to_string();
        assert!(star.contains("got \"all\""), "{star}");
    }

    /// In the object form `copy` is optional, and `migrations` with a `flavor` is the form
    /// without an entry id while any other object is keyed by entry id. A typo inside a keyed
    /// value keeps serde's "unknown field" message.
    #[test]
    fn split_config_request_parses_both_migrations_forms() {
        let migrations = |value: Value| {
            serde_json::from_value::<DatabaseBranchesConfig>(
                json!({ "entries": "*", "migrations": value }),
            )
            .map(|config| {
                config
                    .split_config_request()
                    .and_then(SplitConfigRequest::migrations)
                    .cloned()
            })
        };
        let flyway = SqlBranchMigrationsConfig::Flyway {
            path: Some(PathBuf::from("./migrations")),
            image: None,
            locations: Vec::new(),
        };

        assert_eq!(
            migrations(json!({ "flavor": "flyway", "path": "./migrations" })).unwrap(),
            Some(SplitConfigMigrations::Only(flyway.clone()))
        );
        assert_eq!(
            migrations(json!({ "orders-pg": { "flavor": "flyway", "path": "./migrations" } }))
                .unwrap(),
            Some(SplitConfigMigrations::ByEntry(BTreeMap::from([(
                "orders-pg".to_owned(),
                flyway
            )])))
        );
        let typo =
            migrations(json!({ "orders-pg": { "flavor": "flyway", "pth": "./migrations" } }))
                .unwrap_err()
                .to_string();
        assert!(typo.contains("unknown field `pth`"), "{typo}");
    }

    /// `with_migrations` keeps what the request asks for, the ids of a list and a copy mode, and
    /// adds the migrations.
    #[test]
    fn with_migrations_keeps_the_requested_entries() {
        let ids = SplitConfigDbBranches::Ids(vec!["orders-pg".to_owned()]);
        let migrations = SplitConfigMigrations::Only(SqlBranchMigrationsConfig::Container {
            image: "example.com/migrate:1".to_owned(),
            path: None,
            remote: None,
            ignore: Vec::new(),
            command: None,
            args: None,
            env: BTreeMap::new(),
        });

        for (request, copy_mode) in [
            (SplitConfigRequest::Entries(ids.clone()), None),
            (
                SplitConfigRequest::new(ids.clone(), Some(BranchCopyMode::Schema), None),
                Some(BranchCopyMode::Schema),
            ),
        ] {
            let request = request.with_migrations(migrations.clone());
            assert_eq!(request.entries(), &ids);
            assert_eq!(request.copy_mode(), copy_mode);
            assert_eq!(request.migrations(), Some(&migrations));
        }
    }

    /// An id list is checked for ids that can never resolve: an empty one and a repeated one.
    #[test]
    fn db_branches_config_rejects_empty_and_duplicate_ids() {
        let verify = |value: Value| {
            serde_json::from_value::<DatabaseBranchesConfig>(value)
                .unwrap()
                .verify(&mut config::ConfigContext::default())
                .map_err(|error| error.to_string())
        };

        assert!(verify(json!(["orders-pg", "users-pg"])).is_ok());
        let empty = verify(json!(["orders-pg", ""])).unwrap_err();
        assert!(empty.contains("must not be empty"), "{empty}");
        let duplicate = verify(json!(["orders-pg", "orders-pg"])).unwrap_err();
        assert!(duplicate.contains("listed twice"), "{duplicate}");
    }
}
