use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    iter,
};

use k8s_openapi::ByteString;
use kube::{CustomResource, Resource};
use mirrord_config::feature::database_branches::{
    BranchItemCopyConfig, ClickhouseBranchCopyConfig, CockroachdbBranchCopyConfig,
    DynamodbBranchCopyConfig, MariadbBranchCopyConfig, MongodbBranchCopyConfig,
    MssqlBranchCopyConfig, MysqlBranchCopyConfig, PgBranchCopyConfig, PgIamAuthConfig,
    RedisBranchCopyConfig, S3BranchCopyConfig, S3Provider as ConfigS3Provider, SingleOrVec,
    SpannerBranchCopyConfig, TurbopufferBranchCopyConfig,
};
use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use strum::{IntoDiscriminant, VariantArray, VariantNames};
use strum_macros::{EnumDiscriminants, EnumIter};

pub use super::core::{
    BranchDatabasePhase, BranchDatabaseStatus, ConnectionSource, ConnectionSourceKind, SessionInfo,
};
use super::core::{ExtraParamSet, IamAuthConfig};
use crate::crd::{
    MirrordOperatorCrd,
    session::{KubeResourceTarget, SessionOwner},
};

#[derive(CustomResource, Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "dbs.mirrord.metalbear.co",
    group_resolver = "crate::types::keyed_group",
    version = "v1alpha1",
    kind = "BranchDatabase",
    category = "mirrord",
    status = "BranchDatabaseStatus",
    namespaced,
    printcolumn = r#"{"name":"Phase", "type":"string", "description":"Lifecycle phase of the branch database.", "jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Ready", "type":"string", "description":"Whether the resource is ready to use.", "jsonPath":".status.conditions[?(@.type==\"Ready\")].status"}"#,
    printcolumn = r#"{"name":"Pod", "type":"string", "description":"Pod backing the branch database.", "jsonPath":".status.podName"}"#,
    printcolumn = r#"{"name":"Expires", "type":"string", "description":"When the branch database is scheduled to be deleted.", "jsonPath":".status.expireTime"}"#,
    printcolumn = r#"{"name":"Migrations", "type":"string", "description":"Outcome of the branch's schema migrations.", "jsonPath":".status.migrations.phase", "priority":1}"#,
    printcolumn = r#"{"name":"Copy", "type":"string", "description":"Outcome of a generic branch's copy Job.", "jsonPath":".status.copy.phase", "priority":1}"#,
    printcolumn = r#"{"name":"Error", "type":"string", "description":"Why the branch database failed.", "jsonPath":".status.error", "priority":1}"#,
    printcolumn = r#"{"name":"Age", "type":"date", "description":"Time since the resource was created.", "jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
#[schemars(transform = immutable_except_migrations)]
pub struct BranchDatabaseSpec {
    /// ID derived by mirrord CLI.
    pub id: String,
    /// Database connection info from the workload.
    pub connection_source: ConnectionSource,
    /// Database name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_name: Option<String>,
    /// Target k8s resource to extract connection source info from.
    pub target: KubeResourceTarget,
    /// The duration in seconds this branch database will live idling.
    pub ttl_secs: u64,
    /// Database server image version (e.g. "16" for PostgreSQL, "8.4" for MySQL).
    /// Mutually exclusive with `image`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Full image reference for the branch database container, including the tag.
    /// Overrides the operator-configured registry and the built-in default entirely; the
    /// operator validates it against the admin's per-database `allowedImages` list. Mutually
    /// exclusive with `version`. Generic branches carry their image in `genericOptions`
    /// instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Name of an admin-defined branch-config profile from the operator's per-database
    /// config (e.g. `redisBranchConfig.profiles` in the Helm values). Selects the pod
    /// settings baseline (TLS, server args, pull secrets, allowed images) for this branch.
    /// When unset, the operator's default branch config applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// PostgreSQL-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postgres_options: Option<PostgresOptions>,
    /// MySQL-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mysql_options: Option<MysqlOptions>,
    /// MariaDB-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mariadb_options: Option<MariadbOptions>,
    /// MongoDB-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mongodb_options: Option<MongodbOptions>,
    /// MSSQL-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mssql_options: Option<MssqlOptions>,
    /// Redis-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redis_options: Option<RedisOptions>,
    /// DynamoDB-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamodb_options: Option<DynamodbOptions>,
    /// Google Cloud Spanner-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spanner_options: Option<SpannerOptions>,
    /// ClickHouse-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clickhouse_options: Option<ClickhouseOptions>,
    /// CockroachDB-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cockroachdb_options: Option<CockroachdbOptions>,
    /// S3-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3_options: Option<S3Options>,
    /// turbopuffer-specific options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turbopuffer_options: Option<TurbopufferOptions>,
    /// Generic (user-supplied image) branch options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generic_options: Option<GenericOptions>,
    /// Schema migrations to run on the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrations: Option<MigrationsSpec>,
    /// Session key whose operator-managed namespace (`mirrord-<key>`) runs the branch's pods,
    /// Services, claims and Jobs. The branch resource itself stays in the target's namespace.
    /// When unset, everything runs in the branch resource's namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_namespace_key: Option<String>,
    /// Who created the branch, as the operator authenticated them, which the operator's audit
    /// log names on the branch's entries. An operator that advertises the `DbBranchOwner`
    /// feature records it when a branch is created through its `branchdatabases` route in the
    /// `operator.metalbear.co` group, replacing whatever owner the request carried, and refuses
    /// an owner set any other way, on a create straight through the Kubernetes API or on an
    /// update, except from a caller that may create `mirrordclustersessions` cluster-wide, and
    /// except while its webhook is not registered. An older CLI logged in through SSO creates its
    /// branches through that route too, so they get an owner without a session key. Unset on
    /// branches created otherwise, such as by an older operator, by an older CLI with a
    /// kubeconfig, or by the operator itself for a preview environment or a queue split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<BranchOwner>,
}

/// Who created a [`BranchDatabase`], as the operator's `branchdatabases` route saw the create:
/// the identity the operator records as the owner of the user's sessions, with the machine ID
/// and the session key the request named.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BranchOwner {
    /// The user, as the operator names the owner of their sessions: the Kubernetes username the
    /// request was authenticated as, the user ID the license counts them by, and the username
    /// and hostname of their machine that the CLI sends with every request.
    #[serde(flatten)]
    pub user: SessionOwner,
    /// The ID the CLI keeps for the user's machine, from the request's
    /// [`crate::types::MIRRORD_MACHINE_ID_HEADER`]. Unset when the request carried none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// The key of the session that created the branch, from the branch's
    /// [`BRANCH_SESSION_KEY_ANNOTATION`]. Unset when the branch carried none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// Annotation carrying the key of the session whose CLI created a branch, which the operator's
/// `branchdatabases` route records in [`BranchOwner::key`]. A key is any string the user typed,
/// so it travels in an annotation, whose value may be anything, rather than in a label.
pub const BRANCH_SESSION_KEY_ANNOTATION: &str = "mirrord.metalbear.co/session-key";

/// Prefix of every namespace the operator creates for a session key.
pub const DEDICATED_NAMESPACE_PREFIX: &str = "mirrord-";

/// Longest name a Namespace may have: a DNS-1123 label.
const NAMESPACE_NAME_LIMIT: usize = 63;

/// Name of the namespace the branches started under `key` run in: `mirrord-<key>`.
///
/// A key is any string the user typed, so characters a namespace name cannot hold become `-`.
/// When that changes the key, or the name would run past the 63 characters a namespace name
/// allows, the name ends in a hash of the whole key instead, so two keys that clean up to the
/// same text still get namespaces of their own.
pub fn dedicated_namespace_name(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '-' => c,
            _ => '-',
        })
        .collect();
    let cleaned = cleaned.trim_matches('-');

    let name = format!("{DEDICATED_NAMESPACE_PREFIX}{cleaned}");
    if !cleaned.is_empty() && cleaned == key && name.len() <= NAMESPACE_NAME_LIMIT {
        return name;
    }

    let suffix: String = Sha256::digest(key.as_bytes())
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let keep = NAMESPACE_NAME_LIMIT - suffix.len() - 1;
    let head = name[..name.len().min(keep)].trim_end_matches('-');
    format!("{head}-{suffix}")
}

/// Keeps every [`BranchDatabaseSpec`] field but `migrations` as the branch was created, so the
/// checks the operator runs before creating a branch hold for its whole life.
fn immutable_except_migrations(schema: &mut Schema) {
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<BTreeSet<_>>();
    let rule = schema
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|properties| properties.keys())
        .filter(|field| *field != "migrations")
        .map(|field| match required.contains(field.as_str()) {
            true => format!("self.{field} == oldSelf.{field}"),
            false => format!(
                "(has(self.{field}) ? has(oldSelf.{field}) && self.{field} == oldSelf.{field} \
                 : !has(oldSelf.{field}))"
            ),
        })
        .collect::<Vec<_>>()
        .join(" && ");

    schema.insert(
        "x-kubernetes-validations".to_owned(),
        json!([{
            "rule": rule,
            "message": "only `migrations` can change after a branch is created",
        }]),
    );
}

/// Migrations to apply to a branch.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, EnumDiscriminants)]
#[strum_discriminants(derive(Deserialize, Serialize, JsonSchema))]
#[strum_discriminants(serde(rename_all = "camelCase"))]
#[serde(tag = "flavor", rename_all = "camelCase")]
pub enum MigrationsSpec {
    Flyway {
        /// Overrides the container image used to run the migrations. Required with
        /// `locations`, which point inside this image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        /// A gzipped tar of the migration files. Absent for image-native migrations, which
        /// carry their files inside `image` and select them with `locations`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archive: Option<ByteString>,
        /// Flyway locations inside `image` holding the migration files
        /// (e.g. `filesystem:/flyway/sql`). Mutually exclusive with `archive`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locations: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Liquibase {
        /// Overrides the container image used to run the migrations. Required with
        /// `searchPath`, which points inside this image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        /// A gzipped tar of the changelog files. Absent for image-native migrations, which
        /// carry their files inside `image` and select them with `searchPath`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archive: Option<ByteString>,
        /// Root changelog file, relative to the search root.
        changelog_file: String,
        /// Liquibase search path inside `image` holding the changelog files
        /// (e.g. `/liquibase/changelog`). Mutually exclusive with `archive`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        search_path: Vec<String>,
    },
    /// A user-provided image run as the migration job. The operator injects the branch
    /// connection as `MIRRORD_DB_HOST`/`PORT`/`USER`/`PASSWORD`/`NAME` env vars;
    /// `command`/`args`/`env` values can reference them with Kubernetes `$(VAR)` expansion.
    Container {
        /// Full image reference for the migration container, including the tag.
        image: String,
        /// Entrypoint command override for the migration container.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<Vec<String>>,
        /// Entrypoint args override for the migration container.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Vec<String>>,
        /// Extra environment variables for the migration container.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// A flavor introduced after this build. Kept so an operator reading a newer branch still
    /// deserializes it and can report the gap, rather than failing to reconcile at all.
    #[strum_discriminants(schemars(skip))]
    #[serde(other)]
    Unknown,
}

impl JsonSchema for MigrationsSpec {
    fn schema_name() -> Cow<'static, str> {
        "MigrationsSpec".into()
    }

    /// [`MigrationsSpec`] is internally tagged, and kube's structural-schema hoisting requires
    /// the tag property's schema to be identical across subschemas - which a multi-variant
    /// tagged enum can't satisfy.
    ///
    /// Like [`IamAuthConfig`], the schema validates only the `flavor` tag
    /// and leaves the per-variant fields open with `x-kubernetes-preserve-unknown-fields`
    /// directive. The operator validates them on reconcile.
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        #[derive(Serialize, Deserialize, JsonSchema)]
        struct Proxy {
            #[serde(rename = "flavor")]
            tag: MigrationsSpecDiscriminants,
            #[serde(flatten)]
            rest: HashMap<String, serde_json::Value>,
        }

        Proxy::json_schema(generator)
    }
}

/// Validated dialect configuration extracted from a [`BranchDatabaseSpec`].
///
/// Exactly one of the available option fields must be set.
/// This enum represents the result after that validation.
#[derive(Clone, Debug, EnumDiscriminants)]
#[strum_discriminants(derive(
    Hash,
    EnumIter,
    strum_macros::Display,
    strum_macros::IntoStaticStr,
    strum_macros::VariantArray,
))]
#[strum_discriminants(name(DatabaseDialect))]
pub enum DialectConfig<'a> {
    #[strum_discriminants(strum(to_string = "PostgreSQL"))]
    Postgres(&'a PostgresOptions),
    #[strum_discriminants(strum(to_string = "MySQL"))]
    Mysql(&'a MysqlOptions),
    #[strum_discriminants(strum(to_string = "MariaDB"))]
    Mariadb(&'a MariadbOptions),
    #[strum_discriminants(strum(to_string = "DynamoDB"))]
    Dynamodb(&'a DynamodbOptions),
    #[strum_discriminants(strum(to_string = "MongoDB"))]
    Mongodb(&'a MongodbOptions),
    #[strum_discriminants(strum(to_string = "MSSQL"))]
    Mssql(&'a MssqlOptions),
    #[strum_discriminants(strum(to_string = "Redis"))]
    Redis(&'a RedisOptions),
    #[strum_discriminants(strum(to_string = "Spanner"))]
    Spanner(&'a SpannerOptions),
    #[strum_discriminants(strum(to_string = "ClickHouse"))]
    Clickhouse(&'a ClickhouseOptions),
    #[strum_discriminants(strum(to_string = "CockroachDB"))]
    Cockroachdb(&'a CockroachdbOptions),
    #[strum_discriminants(strum(to_string = "S3"))]
    S3(&'a S3Options),
    #[strum_discriminants(strum(to_string = "turbopuffer"))]
    Turbopuffer(&'a TurbopufferOptions),
    #[strum_discriminants(strum(to_string = "Generic"))]
    Generic(&'a GenericOptions),
}

impl DatabaseDialect {
    /// Returns the name of the [`BranchDatabaseSpec`] field where
    /// the specific options for this dialect are stored.
    ///
    /// Used in error messages.
    fn spec_field_name(self) -> &'static str {
        match self {
            DatabaseDialect::Postgres => "postgresOptions",
            DatabaseDialect::Mysql => "mysqlOptions",
            DatabaseDialect::Mariadb => "mariadbOptions",
            DatabaseDialect::Dynamodb => "dynamodbOptions",
            DatabaseDialect::Mongodb => "mongodbOptions",
            DatabaseDialect::Mssql => "mssqlOptions",
            DatabaseDialect::Redis => "redisOptions",
            DatabaseDialect::Spanner => "spannerOptions",
            DatabaseDialect::Clickhouse => "clickhouseOptions",
            DatabaseDialect::Cockroachdb => "cockroachdbOptions",
            DatabaseDialect::S3 => "s3Options",
            DatabaseDialect::Turbopuffer => "turbopufferOptions",
            DatabaseDialect::Generic => "genericOptions",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DialectValidationError {
    #[error(
        "exactly one of {:?} must be set, but none were",
        DatabaseDialect::VARIANTS
            .iter()
            .copied()
            .map(DatabaseDialect::spec_field_name)
            .collect::<Vec<_>>(),
    )]
    NoneSet,
    #[error(
        "exactly one of {:?} must be set, but mulitple were",
        DatabaseDialect::VARIANTS
            .iter()
            .copied()
            .map(DatabaseDialect::spec_field_name)
            .collect::<Vec<_>>(),
    )]
    MultipleSet,
    #[error("unknown connection param `{key}` for {dialect}; valid params: {valid}")]
    UnknownConnectionParam {
        dialect: DatabaseDialect,
        key: String,
        valid: String,
    },
}

/// PostgreSQL-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PostgresOptions {
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
    /// IAM auth config for cloud-managed databases (RDS, Cloud SQL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam_auth: Option<IamAuthConfig>,
    /// Postgres settings (GUCs) applied to every source connection during the branch copy,
    /// sent via `PGOPTIONS`. Used for things an RLS policy reads (a tenant variable) or `role`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub connection_settings: BTreeMap<String, String>,
    /// Query params for the branch-side connection the operator hands to the app (URL query
    /// string and matching env var rewrites). Values win over the engine's own defaults.
    /// The common use is `sslmode` when the branch pod's TLS setup differs from what the
    /// source connection demands.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query_params: BTreeMap<String, String>,
    /// More databases from the same source server, copied into the same branch pod. Each is
    /// dumped with the branch's own source connection, only the database name differs, and
    /// keeps its name on the branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_databases: Vec<PgAdditionalDatabase>,
}

/// One more database a PostgreSQL branch copies from its source server.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PgAdditionalDatabase {
    /// Database name on the source server, reused on the branch.
    pub name: String,
    /// The app's connection to this database. The operator points it at the branch pod with
    /// this database's name. When unset, the database is only created and copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_source: Option<ConnectionSource>,
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
}

/// MySQL-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MysqlOptions {
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
    /// IAM auth config for cloud-managed databases (RDS, Cloud SQL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam_auth: Option<IamAuthConfig>,
}

/// MariaDB-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MariadbOptions {
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
    /// IAM auth config for cloud-managed databases (RDS, Cloud SQL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam_auth: Option<IamAuthConfig>,
}

/// MySQL-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MssqlOptions {
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
}

/// ClickHouse-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClickhouseOptions {
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
}

/// CockroachDB-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CockroachdbOptions {
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
}

/// MongoDB-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MongodbOptions {
    #[serde(default)]
    pub copy: MongodbCopySpec,
    /// IAM auth config for the source connection (MONGODB-AWS mechanism, e.g.
    /// MongoDB Atlas with AWS IAM). Only the `aws_rds` type applies to MongoDB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam_auth: Option<IamAuthConfig>,
}

/// Redis-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RedisOptions {
    #[serde(default)]
    pub copy: RedisCopySpec,

    /// Run the branch as a one node Redis Cluster that owns every hash slot, so Redis Cluster
    /// clients can discover and use it. Only database 0 exists on such a node.
    #[serde(default)]
    pub cluster: bool,
}

/// DynamoDB-specific branch options.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DynamodbOptions {
    #[serde(default)]
    pub copy: DynamodbCopySpec,
    /// IAM auth config used to read the source DynamoDB tables. DynamoDB has no
    /// password-based connection mode, so this is the only way to authenticate
    /// against the source for `all` copy mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam_auth: Option<IamAuthConfig>,
}

/// S3-specific branch options.
///
/// The branch bucket is created and seeded through the provider's own API, so - unlike every
/// other dialect - an S3 branch has no pod, and the spec's `version`/`image` stay unset. The
/// source bucket is named by the `bucket` entry of `connectionSource` `extra` (see [`S3Param`]),
/// resolved from the target like any other connection param; once the branch bucket exists, the
/// operator points that same variable at it.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct S3Options {
    /// Cloud provider hosting the source bucket.
    #[serde(default)]
    pub provider: S3Provider,
    #[serde(default)]
    pub copy: S3CopySpec,
}

/// Cloud provider hosting an S3 branch's source bucket.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum S3Provider {
    /// Amazon S3.
    #[default]
    Aws,
    #[schemars(skip)]
    #[serde(other)]
    Unknown,
}

impl From<ConfigS3Provider> for S3Provider {
    fn from(provider: ConfigS3Provider) -> Self {
        match provider {
            ConfigS3Provider::Aws => Self::Aws,
        }
    }
}

/// The extra connection params an S3 branch accepts, keyed into `ConnectionParamsSpec.extra`.
///
/// A bucket has none of the fixed slots (host, port, user, password, database) to live in, so
/// it comes in as an extra param, and it is the only one an S3 branch takes.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
    strum_macros::VariantNames,
)]
#[strum(serialize_all = "camelCase")]
pub enum S3Param {
    /// Name of the source bucket to branch.
    Bucket,
}

impl ExtraParamSet for S3Param {
    fn parse(key: &str) -> Option<Self> {
        key.parse().ok()
    }

    fn valid_names() -> &'static [&'static str] {
        Self::VARIANTS
    }
}

/// turbopuffer-specific branch options.
///
/// The branch namespace is a copy-on-write clone made through turbopuffer's own API, so -
/// like an S3 branch - it has no pod, and the spec's `version`/`image` stay unset. The source
/// namespace, the API key and the endpoint all come in as `connectionSource` `extra` params
/// (see [`TurbopufferParam`]), resolved from the target like any other connection param; once
/// the branch exists, the operator points the namespace variable at it and leaves the rest
/// alone.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TurbopufferOptions {
    #[serde(default)]
    pub copy: TurbopufferCopySpec,
}

/// The extra connection params a turbopuffer branch accepts, keyed into
/// `ConnectionParamsSpec.extra`.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
    strum_macros::VariantNames,
)]
#[strum(serialize_all = "snake_case")]
pub enum TurbopufferParam {
    /// The source namespace, rewritten to the branch namespace on the app.
    Namespace,
    /// The API key the operator branches and deletes with. Read only.
    ApiKey,
    /// The turbopuffer region the namespace lives in. Read only.
    Region,
    /// The full API endpoint, for dedicated clusters. Read only.
    BaseUrl,
}

impl ExtraParamSet for TurbopufferParam {
    fn parse(key: &str) -> Option<Self> {
        key.parse().ok()
    }

    fn valid_names() -> &'static [&'static str] {
        Self::VARIANTS
    }
}

/// Generic (user-supplied image) branch options.
///
/// The branch runs the user's own image, starting empty - no engine knowledge. The operator
/// injects every resolved connection param into the branch container as a
/// `MIRRORD_PARAM_<NAME>` env var (Secret-backed params as `secretKeyRef`, never read by the
/// operator) so the container can bootstrap itself with the source's values via Kubernetes'
/// `$(VAR)` expansion in `command`/`args`/`env`. Only the app's `host`/`port` vars are
/// redirected to the branch; everything else is left untouched. An optional `copy` Job fills
/// the branch with schema/data before it turns Ready.
///
/// `image` and `port` may be omitted when `spec.profile` names an admin profile that supplies
/// them (`dbPod.branch` in the operator's generic branch config); the operator fails the
/// branch when neither the spec nor the profile provides a value.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GenericOptions {
    /// Full image reference for the branch container, including the tag. Falls back to the
    /// profile's `dbPod.branch.image` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The port the branched service listens on. Used for the default readiness probe and as
    /// the port the app's connection is redirected to. Falls back to the profile's
    /// `dbPod.branch.port` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Entrypoint command override for the branch container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Entrypoint args override for the branch container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// Extra environment variables for the branch container.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Readiness check for the branch container. Defaults to a TCP probe on `port`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<GenericReadinessSpec>,
    /// One-shot Job that copies schema/data from the source into the branch after the branch
    /// container turns ready; the branch only turns Ready once the Job succeeds. Falls back to
    /// the profile's `dbPod.copy` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<GenericCopySpec>,
}

/// Copy Job for a generic branch: a user-authored image that connects to the source (via the
/// same `MIRRORD_PARAM_*` env the branch container gets) and writes into the branch (via
/// `MIRRORD_BRANCH_HOST`/`MIRRORD_BRANCH_PORT`). Copy semantics live entirely in the image.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GenericCopySpec {
    /// Full image reference for the copy Job container, including the tag.
    pub image: String,
    /// Entrypoint command override for the copy Job container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Entrypoint args override for the copy Job container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

/// Readiness check for a generic branch container, shaped like a Kubernetes `Probe`: at most
/// one of `exec`/`httpGet` set (a tagged enum would break kube's structural-schema hoisting,
/// which requires the tag property's schema to be identical across subschemas). When neither
/// is set - or the whole `readiness` field is absent - the branch gets a TCP probe on `port`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GenericReadinessSpec {
    /// Command probe; ready when the command exits 0 inside the branch container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<GenericExecProbeSpec>,
    /// HTTP GET probe; ready on a 2xx/3xx response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_get: Option<GenericHttpGetProbeSpec>,
}

/// Command readiness probe for a generic branch container.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GenericExecProbeSpec {
    pub command: Vec<String>,
}

/// HTTP GET readiness probe for a generic branch container.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GenericHttpGetProbeSpec {
    pub path: String,
    /// Defaults to the branch `port` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// Google Cloud Spanner-specific branch options.
///
/// The branch runs the Cloud Spanner emulator; the app is redirected by injecting
/// `SPANNER_EMULATOR_HOST` so its `project`/`instance`/`database` values keep resolving,
/// now against the emulator. The app keeps those three values unchanged: the source
/// `project`/`instance`/`database` live in `connectionSource` `extra` keyed by [`SpannerParam`]
/// (never in a fixed slot, so no generic override rewrites them) and are resolved from the
/// target pod so the branch init sidecar can recreate and copy them.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpannerOptions {
    #[serde(default)]
    pub copy: SqlBranchCopyConfig,
    /// Name of the env var the operator sets on the local process to point it at the branch
    /// emulator. Defaults to `SPANNER_EMULATOR_HOST` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_host_var: Option<String>,
}

/// The extra connection params Spanner accepts, keyed into `ConnectionParamsSpec.extra`.
///
/// Single source of truth for the names: `from_spanner` builds the keys from these variants,
/// `BranchDatabaseSpec::dialect` validates the spec's keys against them, and
/// `spanner-branch-init` reads them back. Renaming a variant moves all three at once.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
    strum_macros::VariantNames,
)]
#[strum(serialize_all = "camelCase")]
pub enum SpannerParam {
    Project,
    Instance,
    // Named `database_id`, not `database`, for two reasons:
    //  - Meaning: the fixed `database` slot is an override target - the operator rewrites the
    //    app's database var to the branch's database. Spanner's database is the opposite, a
    //    read-only source locator: the app keeps its own database and is redirected wholesale by
    //    SPANNER_EMULATOR_HOST, so the operator must never rewrite it.
    //  - Wire: the extra params are serialized flat next to the fixed slots, and serde binds a
    //    `database` key to the fixed slot rather than into `extra`, so the key has to differ.
    #[strum(serialize = "database_id")]
    Database,
}

impl ExtraParamSet for SpannerParam {
    fn parse(key: &str) -> Option<Self> {
        key.parse().ok()
    }

    fn valid_names() -> &'static [&'static str] {
        Self::VARIANTS
    }
}

/// Extra connection params PostgreSQL branches accept in params mode.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
    strum_macros::VariantNames,
)]
#[strum(serialize_all = "camelCase")]
pub enum PgParam {
    /// TLS mode of the source connection (`require`/`verify-ca`/`verify-full`/...),
    /// forwarded to the dump's source URL. Params mode has no URL to carry it. The branch
    /// side rewrites the param's env var to the branch pod's own TLS mode, so an app that
    /// mirrors `require` from the source does not demand TLS from a plaintext branch.
    Sslmode,
}

impl ExtraParamSet for PgParam {
    fn parse(key: &str) -> Option<Self> {
        key.parse().ok()
    }

    fn valid_names() -> &'static [&'static str] {
        Self::VARIANTS
    }
}

/// Extra connection params CockroachDB branches accept in params mode.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
    strum_macros::VariantNames,
)]
#[strum(serialize_all = "camelCase")]
pub enum CockroachdbParam {
    /// TLS mode of the source connection (`require`/`verify-ca`/`verify-full`/...),
    /// forwarded to the dump's source URL. Params mode has no URL to carry it, and without
    /// it the dump can only choose between plaintext and the TLS-material-based
    /// `verify-full` default.
    Sslmode,
}

impl ExtraParamSet for CockroachdbParam {
    fn parse(key: &str) -> Option<Self> {
        key.parse().ok()
    }

    fn valid_names() -> &'static [&'static str] {
        Self::VARIANTS
    }
}

/// Read-only view of the common fields shared by all dialects.
pub struct CommonFieldsRef<'a> {
    pub id: &'a str,
    pub connection_source: &'a ConnectionSource,
    pub database_name: Option<&'a str>,
    pub target: &'a KubeResourceTarget,
    pub ttl_secs: u64,
    pub version: Option<&'a str>,
    pub image: Option<&'a str>,
    pub profile: Option<&'a str>,
}

impl BranchDatabaseSpec {
    /// Every dialect whose options the spec sets, in [`DatabaseDialect`] order.
    pub fn configured_dialects(&self) -> impl Iterator<Item = DialectConfig<'_>> {
        DatabaseDialect::VARIANTS
            .iter()
            .filter_map(|dialect| match dialect {
                DatabaseDialect::Postgres => {
                    self.postgres_options.as_ref().map(DialectConfig::Postgres)
                }
                DatabaseDialect::Mysql => self.mysql_options.as_ref().map(DialectConfig::Mysql),
                DatabaseDialect::Mariadb => {
                    self.mariadb_options.as_ref().map(DialectConfig::Mariadb)
                }
                DatabaseDialect::Dynamodb => {
                    self.dynamodb_options.as_ref().map(DialectConfig::Dynamodb)
                }
                DatabaseDialect::Mongodb => {
                    self.mongodb_options.as_ref().map(DialectConfig::Mongodb)
                }
                DatabaseDialect::Mssql => self.mssql_options.as_ref().map(DialectConfig::Mssql),
                DatabaseDialect::Redis => self.redis_options.as_ref().map(DialectConfig::Redis),
                DatabaseDialect::Spanner => {
                    self.spanner_options.as_ref().map(DialectConfig::Spanner)
                }
                DatabaseDialect::Clickhouse => self
                    .clickhouse_options
                    .as_ref()
                    .map(DialectConfig::Clickhouse),
                DatabaseDialect::Cockroachdb => self
                    .cockroachdb_options
                    .as_ref()
                    .map(DialectConfig::Cockroachdb),
                DatabaseDialect::S3 => self.s3_options.as_ref().map(DialectConfig::S3),
                DatabaseDialect::Turbopuffer => self
                    .turbopuffer_options
                    .as_ref()
                    .map(DialectConfig::Turbopuffer),
                DatabaseDialect::Generic => {
                    self.generic_options.as_ref().map(DialectConfig::Generic)
                }
            })
    }

    /// Validate and extract the dialect config from the spec.
    /// Exactly one dialect option field must be set.
    pub fn dialect(&self) -> Result<DialectConfig<'_>, DialectValidationError> {
        let mut dialects = self.configured_dialects();

        let config = dialects.next().ok_or(DialectValidationError::NoneSet)?;
        if dialects.next().is_some() {
            return Err(DialectValidationError::MultipleSet);
        }
        let additional_sources = self
            .postgres_options
            .iter()
            .flat_map(|options| &options.additional_databases)
            .filter_map(|database| database.connection_source.as_ref());
        for source in iter::once(&self.connection_source).chain(additional_sources) {
            if let ConnectionSource::Params(params) = source {
                Self::validate_extra_params(&config, &params.extra)?;
            }
        }
        Ok(config)
    }

    /// Reject `connection_source.extra` keys the resolved dialect does not define. Engines with
    /// an [`ExtraParamSet`] validate against it; engines without one accept no extra keys.
    fn validate_extra_params(
        config: &DialectConfig,
        extra: &BTreeMap<String, SingleOrVec<ConnectionSourceKind>>,
    ) -> Result<(), DialectValidationError> {
        fn check<P: ExtraParamSet>(
            dialect: DatabaseDialect,
            extra: &BTreeMap<String, SingleOrVec<ConnectionSourceKind>>,
        ) -> Result<(), DialectValidationError> {
            for key in extra.keys() {
                if P::parse(key).is_none() {
                    return Err(DialectValidationError::UnknownConnectionParam {
                        dialect,
                        key: key.clone(),
                        valid: P::valid_names().join(", "),
                    });
                }
            }
            Ok(())
        }

        match config {
            DialectConfig::Spanner(_) => check::<SpannerParam>(DatabaseDialect::Spanner, extra),
            // For generic branches the extras ARE the point: any key is accepted, as long as
            // it can become an env var name (`MIRRORD_PARAM_<KEY>`). Re-checked here because
            // CRDs can be created by non-CLI clients.
            DialectConfig::Generic(_) => {
                for key in extra.keys() {
                    let mut chars = key.chars();
                    let valid_key = chars
                        .next()
                        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
                    if !valid_key {
                        return Err(DialectValidationError::UnknownConnectionParam {
                            dialect: DatabaseDialect::Generic,
                            key: key.clone(),
                            valid: "any key matching [A-Za-z_][A-Za-z0-9_]*".to_owned(),
                        });
                    }
                }
                Ok(())
            }
            DialectConfig::Cockroachdb(_) => {
                check::<CockroachdbParam>(DatabaseDialect::Cockroachdb, extra)
            }
            DialectConfig::Postgres(_) => check::<PgParam>(DatabaseDialect::Postgres, extra),
            DialectConfig::S3(_) => check::<S3Param>(DatabaseDialect::S3, extra),
            DialectConfig::Turbopuffer(_) => {
                check::<TurbopufferParam>(DatabaseDialect::Turbopuffer, extra)
            }
            other => match extra.keys().next() {
                Some(key) => Err(DialectValidationError::UnknownConnectionParam {
                    dialect: other.discriminant(),
                    key: key.clone(),
                    valid: String::new(),
                }),
                None => Ok(()),
            },
        }
    }

    pub fn common(&self) -> CommonFieldsRef<'_> {
        CommonFieldsRef {
            id: &self.id,
            connection_source: &self.connection_source,
            database_name: self.database_name.as_deref(),
            target: &self.target,
            ttl_secs: self.ttl_secs,
            version: self.version.as_deref(),
            image: self.image.as_deref(),
            profile: self.profile.as_deref(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SqlBranchCopyConfig {
    pub mode: SqlBranchCopyMode,
    /// Per-table copy filters. Only compatible with Empty and Schema modes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<BTreeMap<String, ItemCopyConfig>>,
    /// Arguments passed to the database dump tool. When this field is set,
    /// it replaces the operator's dump defaults. An empty list means no dump args.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_args: Option<Vec<String>>,
    /// Tables the copy leaves out, by name or `*`/`?` pattern. Honored for MySQL and MariaDB.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_tables: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, strum_macros::AsRefStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "lowercase")]
pub enum SqlBranchCopyMode {
    Empty,
    Schema,
    All,
}

impl Default for SqlBranchCopyConfig {
    fn default() -> Self {
        Self {
            mode: SqlBranchCopyMode::Empty,
            items: None,
            dump_args: None,
            exclude_tables: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MongodbCopySpec {
    pub mode: MongodbBranchCopyMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<BTreeMap<String, ItemCopyConfig>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, strum_macros::AsRefStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "lowercase")]
pub enum MongodbBranchCopyMode {
    Empty,
    All,
}

impl Default for MongodbCopySpec {
    fn default() -> Self {
        Self {
            mode: MongodbBranchCopyMode::Empty,
            items: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DynamodbCopySpec {
    pub mode: DynamodbBranchCopyMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<BTreeMap<String, ItemCopyConfig>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, strum_macros::AsRefStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "lowercase")]
pub enum DynamodbBranchCopyMode {
    Empty,
    All,
}

impl Default for DynamodbCopySpec {
    fn default() -> Self {
        Self {
            mode: DynamodbBranchCopyMode::Empty,
            items: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RedisCopySpec {
    pub mode: RedisBranchCopyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patterns: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, strum_macros::AsRefStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "lowercase")]
pub enum RedisBranchCopyMode {
    Empty,
    All,
}

impl Default for RedisCopySpec {
    fn default() -> Self {
        Self {
            mode: RedisBranchCopyMode::Empty,
            patterns: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct S3CopySpec {
    pub mode: S3BranchCopyMode,
    /// Regular expressions matched against the source objects' keys.
    ///
    /// An object is copied when it matches any of them.
    /// Unset or empty copies every object.
    ///
    /// Only valid when [`Self::mode`] is [`S3BranchCopyMode::All`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, strum_macros::AsRefStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "lowercase")]
pub enum S3BranchCopyMode {
    Empty,
    All,
    #[schemars(skip)]
    #[serde(other)]
    Unknown,
}

impl Default for S3CopySpec {
    fn default() -> Self {
        Self {
            mode: S3BranchCopyMode::Empty,
            objects: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TurbopufferCopySpec {
    pub mode: TurbopufferBranchCopyMode,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, strum_macros::AsRefStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "lowercase")]
pub enum TurbopufferBranchCopyMode {
    Empty,
    All,
    #[schemars(skip)]
    #[serde(other)]
    Unknown,
}

impl Default for TurbopufferCopySpec {
    fn default() -> Self {
        Self {
            mode: TurbopufferBranchCopyMode::Empty,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ItemCopyConfig {
    /// Data that matches the filter will be copied.
    /// For SQL databases this is a WHERE clause (e.g. `username = 'alice'`).
    /// For MongoDB this is a JSON query document (e.g. `{"username": "alice"}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
}

impl From<&PgIamAuthConfig> for IamAuthConfig {
    fn from(config: &PgIamAuthConfig) -> Self {
        match config {
            PgIamAuthConfig::AwsRds {
                region,
                access_key_id,
                secret_access_key,
                session_token,
            } => IamAuthConfig::AwsRds {
                region: region.as_ref().map(Into::into),
                access_key_id: access_key_id.as_ref().map(Into::into),
                secret_access_key: secret_access_key.as_ref().map(Into::into),
                session_token: session_token.as_ref().map(Into::into),
            },
            PgIamAuthConfig::GcpCloudSql {
                credentials_json,
                credentials_path,
                project,
            } => IamAuthConfig::GcpCloudSql {
                credentials_json: credentials_json.as_ref().map(Into::into),
                credentials_path: credentials_path.as_ref().map(Into::into),
                project: project.as_ref().map(Into::into),
            },
        }
    }
}

impl From<PgBranchCopyConfig> for SqlBranchCopyConfig {
    fn from(config: PgBranchCopyConfig) -> Self {
        match config {
            PgBranchCopyConfig::Empty { tables, dump_args } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Empty,
                items: convert_item_copy_configs(tables),
                dump_args,
                exclude_tables: Vec::new(),
            },
            PgBranchCopyConfig::Schema { tables, dump_args } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Schema,
                items: convert_item_copy_configs(tables),
                dump_args,
                exclude_tables: Vec::new(),
            },
            PgBranchCopyConfig::All { dump_args } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::All,
                items: None,
                dump_args,
                exclude_tables: Vec::new(),
            },
        }
    }
}

impl From<MysqlBranchCopyConfig> for SqlBranchCopyConfig {
    fn from(config: MysqlBranchCopyConfig) -> Self {
        match config {
            MysqlBranchCopyConfig::Empty {
                tables,
                dump_args,
                exclude_tables,
            } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Empty,
                items: convert_item_copy_configs(tables),
                dump_args,
                exclude_tables: exclude_tables.unwrap_or_default(),
            },
            MysqlBranchCopyConfig::Schema {
                tables,
                dump_args,
                exclude_tables,
            } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Schema,
                items: convert_item_copy_configs(tables),
                dump_args,
                exclude_tables: exclude_tables.unwrap_or_default(),
            },
            MysqlBranchCopyConfig::All {
                dump_args,
                exclude_tables,
            } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::All,
                items: None,
                dump_args,
                exclude_tables: exclude_tables.unwrap_or_default(),
            },
        }
    }
}

impl From<MariadbBranchCopyConfig> for SqlBranchCopyConfig {
    fn from(config: MariadbBranchCopyConfig) -> Self {
        match config {
            MariadbBranchCopyConfig::Empty {
                tables,
                dump_args,
                exclude_tables,
            } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Empty,
                items: convert_item_copy_configs(tables),
                dump_args,
                exclude_tables: exclude_tables.unwrap_or_default(),
            },
            MariadbBranchCopyConfig::Schema {
                tables,
                dump_args,
                exclude_tables,
            } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Schema,
                items: convert_item_copy_configs(tables),
                dump_args,
                exclude_tables: exclude_tables.unwrap_or_default(),
            },
            MariadbBranchCopyConfig::All {
                dump_args,
                exclude_tables,
            } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::All,
                items: None,
                dump_args,
                exclude_tables: exclude_tables.unwrap_or_default(),
            },
        }
    }
}

impl From<MssqlBranchCopyConfig> for SqlBranchCopyConfig {
    fn from(config: MssqlBranchCopyConfig) -> Self {
        match config {
            MssqlBranchCopyConfig::Empty { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Empty,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            MssqlBranchCopyConfig::Schema { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Schema,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            MssqlBranchCopyConfig::All => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::All,
                items: None,
                dump_args: None,
                exclude_tables: Vec::new(),
            },
        }
    }
}

impl From<CockroachdbBranchCopyConfig> for SqlBranchCopyConfig {
    fn from(config: CockroachdbBranchCopyConfig) -> Self {
        match config {
            CockroachdbBranchCopyConfig::Empty { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Empty,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            CockroachdbBranchCopyConfig::Schema { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Schema,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            CockroachdbBranchCopyConfig::All => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::All,
                items: None,
                dump_args: None,
                exclude_tables: Vec::new(),
            },
        }
    }
}

impl From<ClickhouseBranchCopyConfig> for SqlBranchCopyConfig {
    fn from(config: ClickhouseBranchCopyConfig) -> Self {
        match config {
            ClickhouseBranchCopyConfig::Empty { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Empty,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            ClickhouseBranchCopyConfig::Schema { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Schema,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            ClickhouseBranchCopyConfig::All => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::All,
                items: None,
                dump_args: None,
                exclude_tables: Vec::new(),
            },
        }
    }
}

impl From<SpannerBranchCopyConfig> for SqlBranchCopyConfig {
    fn from(config: SpannerBranchCopyConfig) -> Self {
        match config {
            SpannerBranchCopyConfig::Empty { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Empty,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            SpannerBranchCopyConfig::Schema { tables } => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::Schema,
                items: convert_item_copy_configs(tables),
                dump_args: None,
                exclude_tables: Vec::new(),
            },
            SpannerBranchCopyConfig::All => SqlBranchCopyConfig {
                mode: SqlBranchCopyMode::All,
                items: None,
                dump_args: None,
                exclude_tables: Vec::new(),
            },
        }
    }
}

impl From<MongodbBranchCopyConfig> for MongodbCopySpec {
    fn from(config: MongodbBranchCopyConfig) -> Self {
        match config {
            MongodbBranchCopyConfig::Empty { collections } => MongodbCopySpec {
                mode: MongodbBranchCopyMode::Empty,
                items: convert_item_copy_configs(collections),
            },
            MongodbBranchCopyConfig::All { collections } => MongodbCopySpec {
                mode: MongodbBranchCopyMode::All,
                items: convert_item_copy_configs(collections),
            },
        }
    }
}

impl From<RedisBranchCopyConfig> for RedisCopySpec {
    fn from(config: RedisBranchCopyConfig) -> Self {
        match config {
            RedisBranchCopyConfig::Empty => RedisCopySpec {
                mode: RedisBranchCopyMode::Empty,
                patterns: None,
            },
            RedisBranchCopyConfig::All { patterns } => RedisCopySpec {
                mode: RedisBranchCopyMode::All,
                patterns: patterns.filter(|pattern| !pattern.is_empty()),
            },
        }
    }
}

impl From<S3BranchCopyConfig> for S3CopySpec {
    fn from(config: S3BranchCopyConfig) -> Self {
        match config {
            S3BranchCopyConfig::Empty => S3CopySpec {
                mode: S3BranchCopyMode::Empty,
                objects: Default::default(),
            },
            S3BranchCopyConfig::All { objects } => S3CopySpec {
                mode: S3BranchCopyMode::All,
                objects,
            },
        }
    }
}

impl From<TurbopufferBranchCopyConfig> for TurbopufferCopySpec {
    fn from(config: TurbopufferBranchCopyConfig) -> Self {
        match config {
            TurbopufferBranchCopyConfig::Empty => TurbopufferCopySpec {
                mode: TurbopufferBranchCopyMode::Empty,
            },
            TurbopufferBranchCopyConfig::All => TurbopufferCopySpec {
                mode: TurbopufferBranchCopyMode::All,
            },
        }
    }
}

impl From<DynamodbBranchCopyConfig> for DynamodbCopySpec {
    fn from(config: DynamodbBranchCopyConfig) -> Self {
        match config {
            DynamodbBranchCopyConfig::Empty { collections } => DynamodbCopySpec {
                mode: DynamodbBranchCopyMode::Empty,
                items: convert_item_copy_configs(collections),
            },
            DynamodbBranchCopyConfig::All { collections } => DynamodbCopySpec {
                mode: DynamodbBranchCopyMode::All,
                items: convert_item_copy_configs(collections),
            },
        }
    }
}

fn convert_item_copy_configs(
    items: Option<BTreeMap<String, BranchItemCopyConfig>>,
) -> Option<BTreeMap<String, ItemCopyConfig>> {
    items.map(|m| {
        m.into_iter()
            .map(|(name, config)| (name, ItemCopyConfig::from(config)))
            .collect()
    })
}

impl From<BranchItemCopyConfig> for ItemCopyConfig {
    fn from(config: BranchItemCopyConfig) -> Self {
        ItemCopyConfig {
            filter: config.filter,
        }
    }
}

/// Path under the operator API where [`BranchDatabase`]s are served, in `namespace` or across
/// every namespace. The operator reads and writes the stored kind there on the caller's behalf,
/// for CLIs logged in through SSO, whose URL reaches only the operator's own API group.
pub fn branch_databases_api_path(namespace: Option<&str>) -> String {
    let api_version = MirrordOperatorCrd::api_version(&());
    match namespace {
        Some(namespace) => format!("/apis/{api_version}/namespaces/{namespace}/branchdatabases"),
        None => format!("/apis/{api_version}/branchdatabases"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::db_branching::core::ConnectionParamsSpec;

    /// A key that already is a valid name keeps it; any other key still yields a valid name of
    /// its own, since the operator creates a namespace with it.
    #[test]
    fn dedicated_namespace_name_is_always_a_valid_unique_label() {
        assert_eq!(
            dedicated_namespace_name("alice-feature"),
            "mirrord-alice-feature"
        );

        let keys = ["Alice_Feature", "alice-feature-", "", "ü", &"k".repeat(80)];
        let names: Vec<String> = keys
            .iter()
            .map(|key| dedicated_namespace_name(key))
            .collect();
        for name in &names {
            assert!(name.len() <= 63, "{name}");
            assert!(name.starts_with(DEDICATED_NAMESPACE_PREFIX), "{name}");
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{name}"
            );
            assert!(!name.ends_with('-'), "{name}");
        }
        let unique: BTreeSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "{names:?}");
        assert_ne!(
            dedicated_namespace_name("Alice_Feature"),
            "mirrord-alice-feature"
        );
    }

    /// `Unknown` exists for deserialization only; publishing it in the CRD's `flavor` enum
    /// would make it a value users can set.
    #[test]
    fn migrations_spec_schema_omits_the_unknown_flavor() {
        let schema = serde_json::to_value(schemars::schema_for!(MigrationsSpec)).unwrap();
        let flavors = schema.to_string();

        assert!(flavors.contains("flyway"), "{flavors}");
        assert!(flavors.contains("liquibase"), "{flavors}");
        assert!(flavors.contains("container"), "{flavors}");
        assert!(!flavors.contains("unknown"), "{flavors}");
    }

    /// A flavor from a newer build must deserialize rather than fail the whole branch.
    #[test]
    fn unknown_migration_flavor_deserializes_as_unknown() {
        let spec: MigrationsSpec =
            serde_json::from_value(serde_json::json!({ "flavor": "somefutureflavor" })).unwrap();

        assert!(matches!(spec, MigrationsSpec::Unknown));
    }

    #[test]
    fn sql_copy_config_preserves_pg_dump_args() {
        let copy = SqlBranchCopyConfig::from(PgBranchCopyConfig::Schema {
            tables: None,
            dump_args: Some(vec!["--no-comments".to_owned()]),
        });

        assert!(matches!(copy.mode, SqlBranchCopyMode::Schema));
        assert!(copy.items.is_none());
        assert_eq!(copy.dump_args, Some(vec!["--no-comments".to_owned()]));
    }

    #[test]
    fn sql_copy_config_preserves_mysql_empty_dump_args() {
        let copy = SqlBranchCopyConfig::from(MysqlBranchCopyConfig::Empty {
            tables: Some(BTreeMap::from([(
                "users".to_owned(),
                BranchItemCopyConfig {
                    filter: Some("active = true".to_owned()),
                },
            )])),
            dump_args: Some(vec![]),
            exclude_tables: Some(vec!["staging_*".to_owned()]),
        });

        assert!(matches!(copy.mode, SqlBranchCopyMode::Empty));
        assert!(copy.items.is_some());
        assert_eq!(copy.dump_args, Some(vec![]));
        assert_eq!(copy.exclude_tables, ["staging_*"]);
    }

    /// Spanner's source locators parse from their flat wire keys, `database` is deliberately not a
    /// key (it would collide with the fixed slot), and the set drives validation error messages.
    #[test]
    fn spanner_param_parse_and_names() {
        assert_eq!(SpannerParam::parse("project"), Some(SpannerParam::Project));
        assert_eq!(
            SpannerParam::parse("instance"),
            Some(SpannerParam::Instance)
        );
        assert_eq!(
            SpannerParam::parse("database_id"),
            Some(SpannerParam::Database)
        );
        assert_eq!(SpannerParam::parse("database"), None);
        assert_eq!(SpannerParam::parse("nope"), None);

        let names = SpannerParam::valid_names();
        assert!(names.contains(&"database_id"));
        assert!(!names.contains(&"database"));
    }

    fn env_source(variable: &str) -> SingleOrVec<ConnectionSourceKind> {
        ConnectionSourceKind::Env {
            container: None,
            variable: variable.to_owned(),
        }
        .into()
    }

    #[test]
    fn validate_extra_params_spanner_accepts_known_and_rejects_unknown() {
        let options = SpannerOptions {
            copy: SqlBranchCopyConfig::default(),
            emulator_host_var: None,
        };
        let config = DialectConfig::Spanner(&options);

        let good = BTreeMap::from([
            ("project".to_owned(), env_source("GOOGLE_CLOUD_PROJECT")),
            ("instance".to_owned(), env_source("SPANNER_INSTANCE_ID")),
            ("database_id".to_owned(), env_source("SPANNER_DATABASE_ID")),
        ]);
        assert!(BranchDatabaseSpec::validate_extra_params(&config, &good).is_ok());

        let bad = BTreeMap::from([("database".to_owned(), env_source("X"))]);
        let err = BranchDatabaseSpec::validate_extra_params(&config, &bad).unwrap_err();
        assert!(matches!(
            err,
            DialectValidationError::UnknownConnectionParam {
                dialect: DatabaseDialect::Spanner,
                ..
            }
        ));
    }

    /// The bucket is the only param an S3 branch takes, and it has to survive validation
    /// under the key the client config writes it as.
    #[test]
    fn validate_extra_params_s3_accepts_bucket_and_rejects_unknown() {
        let options = S3Options {
            provider: S3Provider::Aws,
            copy: S3CopySpec::default(),
        };
        let config = DialectConfig::S3(&options);

        let good = BTreeMap::from([("bucket".to_owned(), env_source("MY_BUCKET_ENV_VAR"))]);
        assert!(BranchDatabaseSpec::validate_extra_params(&config, &good).is_ok());

        let bad = BTreeMap::from([("region".to_owned(), env_source("AWS_REGION"))]);
        let err = BranchDatabaseSpec::validate_extra_params(&config, &bad).unwrap_err();
        assert!(matches!(
            err,
            DialectValidationError::UnknownConnectionParam {
                dialect: DatabaseDialect::S3,
                ..
            }
        ));
    }

    /// An empty `objects` list would read as "copy nothing" operator-side, while the user
    /// asked for the whole bucket, so it collapses into the unset default.
    #[test]
    fn s3_copy_spec_carries_object_patterns() {
        let empty = S3CopySpec::from(S3BranchCopyConfig::Empty);
        assert!(matches!(empty.mode, S3BranchCopyMode::Empty));
        assert!(empty.objects.is_empty());

        let all = S3CopySpec::from(S3BranchCopyConfig::All {
            objects: vec!["^fixtures/.*".to_owned()],
        });
        assert!(matches!(all.mode, S3BranchCopyMode::All));
        assert_eq!(all.objects, vec!["^fixtures/.*".to_owned()]);

        let all_of_them = S3CopySpec::from(S3BranchCopyConfig::All { objects: vec![] });
        assert!(matches!(all_of_them.mode, S3BranchCopyMode::All));
        assert!(all_of_them.objects.is_empty());
    }

    /// Params mode has no URL to carry `sslmode`, so it is an extra param; unknown keys
    /// still fail so a typo cannot silently connect with the wrong TLS mode.
    #[test]
    fn validate_extra_params_cockroachdb_accepts_sslmode_and_rejects_unknown() {
        let options = CockroachdbOptions {
            copy: SqlBranchCopyConfig::default(),
        };
        let config = DialectConfig::Cockroachdb(&options);

        let good = BTreeMap::from([("sslmode".to_owned(), env_source("PGSSLMODE"))]);
        assert!(BranchDatabaseSpec::validate_extra_params(&config, &good).is_ok());

        let bad = BTreeMap::from([("sslrootcert".to_owned(), env_source("X"))]);
        let err = BranchDatabaseSpec::validate_extra_params(&config, &bad).unwrap_err();
        assert!(matches!(
            err,
            DialectValidationError::UnknownConnectionParam {
                dialect: DatabaseDialect::Cockroachdb,
                ..
            }
        ));
    }

    /// Params mode has no URL to carry `sslmode`, so it is an extra param; unknown keys
    /// still fail so a typo cannot silently connect with the wrong TLS mode.
    #[test]
    fn validate_extra_params_postgres_accepts_sslmode_and_rejects_unknown() {
        let options = PostgresOptions {
            copy: SqlBranchCopyConfig::default(),
            iam_auth: None,
            connection_settings: BTreeMap::new(),
            query_params: BTreeMap::new(),
            additional_databases: Vec::new(),
        };
        let config = DialectConfig::Postgres(&options);

        let good = BTreeMap::from([("sslmode".to_owned(), env_source("PGSSLMODE"))]);
        assert!(BranchDatabaseSpec::validate_extra_params(&config, &good).is_ok());

        let bad = BTreeMap::from([("sslrootcert".to_owned(), env_source("X"))]);
        let err = BranchDatabaseSpec::validate_extra_params(&config, &bad).unwrap_err();
        assert!(matches!(
            err,
            DialectValidationError::UnknownConnectionParam {
                dialect: DatabaseDialect::Postgres,
                ..
            }
        ));
    }

    /// A branch written before `additionalDatabases` existed still reads, and one that
    /// carries it reads the camelCase shape the CLI writes.
    #[test]
    fn postgres_options_additional_databases_are_optional_and_camel_case() {
        let old: PostgresOptions =
            serde_json::from_value(serde_json::json!({ "copy": { "mode": "all" } })).unwrap();
        assert!(old.additional_databases.is_empty());
        assert!(
            serde_json::to_value(&old)
                .unwrap()
                .get("additionalDatabases")
                .is_none(),
            "an empty list must not be written, older operators see the same spec as before"
        );

        let new: PostgresOptions = serde_json::from_value(serde_json::json!({
            "additionalDatabases": [
                { "name": "analytics", "copy": { "mode": "schema" } },
                { "name": "audit" }
            ]
        }))
        .unwrap();
        let [analytics, audit] = new.additional_databases.as_slice() else {
            panic!("expected two additional databases, got {new:?}");
        };
        assert_eq!(analytics.name, "analytics");
        assert!(matches!(analytics.copy.mode, SqlBranchCopyMode::Schema));
        assert!(audit.connection_source.is_none());
        assert!(matches!(audit.copy.mode, SqlBranchCopyMode::Empty));
    }

    /// The additional databases' app connections go through the same extra-param allowlist
    /// as the branch's own, so a typo there fails the branch instead of being ignored.
    #[test]
    fn dialect_checks_extra_params_of_additional_connections() {
        let params = |key: &str| {
            ConnectionSource::Params(Box::new(ConnectionParamsSpec {
                url: None,
                host: Some(env_source("ANALYTICS_HOST")),
                port: None,
                user: None,
                password: None,
                database: None,
                extra: BTreeMap::from([(key.to_owned(), env_source("X"))]),
            }))
        };
        let spec = |extra_key: &str| BranchDatabaseSpec {
            id: "id".to_owned(),
            connection_source: ConnectionSource::Url(env_source("DATABASE_URL")),
            database_name: None,
            target: KubeResourceTarget {
                api_version: "apps/v1".to_owned(),
                kind: "Deployment".to_owned(),
                name: "app".to_owned(),
                container: String::new(),
            },
            ttl_secs: 60,
            version: None,
            image: None,
            profile: None,
            postgres_options: Some(PostgresOptions {
                copy: SqlBranchCopyConfig::default(),
                iam_auth: None,
                connection_settings: BTreeMap::new(),
                query_params: BTreeMap::new(),
                additional_databases: vec![PgAdditionalDatabase {
                    name: "analytics".to_owned(),
                    connection_source: Some(params(extra_key)),
                    copy: SqlBranchCopyConfig::default(),
                }],
            }),
            mysql_options: None,
            mariadb_options: None,
            mongodb_options: None,
            mssql_options: None,
            redis_options: None,
            dynamodb_options: None,
            spanner_options: None,
            clickhouse_options: None,
            cockroachdb_options: None,
            s3_options: None,
            turbopuffer_options: None,
            generic_options: None,
            migrations: None,
            dedicated_namespace_key: None,
            owner: None,
        };

        assert!(spec("sslmode").dialect().is_ok());
        assert!(matches!(
            spec("sslrootcert").dialect(),
            Err(DialectValidationError::UnknownConnectionParam {
                dialect: DatabaseDialect::Postgres,
                ..
            })
        ));
    }
}
