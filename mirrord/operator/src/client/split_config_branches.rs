//! `feature.db_branches: "*"` / `["id", ...]`: the entries come from the `dbBranches` on the
//! target's `MirrordSplitConfig`, resolved by the operator, and sessions started under one key
//! that point at the same entry share one branch. The pieces here are pure; the operator call
//! and the create-and-wait flow live in [`OperatorApi::prepare_branch_dbs`].
//!
//! [`OperatorApi::prepare_branch_dbs`]: crate::client::OperatorApi::prepare_branch_dbs

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Not,
    path::Path,
};

use kube::ResourceExt;
use mirrord_config::{
    LayerConfig,
    config::ConfigContext,
    feature::database_branches::{
        DatabaseBranchConfig, SplitConfigDbBranches, SplitConfigMigrations, SplitConfigRequest,
        SqlBranchMigrationsConfig,
    },
};

use crate::{
    client::{
        database_branches::{MIGRATIONS_REMOTE, read_migrations},
        error::OperatorApiError,
    },
    crd::{
        TARGET_NAMESPACE_ANNOTATION,
        db_branching::{
            branch_database::{
                BranchDatabase, BranchDatabaseSpec, DialectConfig, SqlBranchCopyConfig,
            },
            split_config::ResolveSplitConfigDbBranchesResponse,
        },
        preview::sync_config::check_directory,
    },
};

/// Label carrying the session key on branches resolved from a `MirrordSplitConfig`, so a
/// session can find the other branches under its key and tell when two of them point at the
/// same source database.
pub const MIRRORD_SESSION_KEY_LABEL: &str = "mirrord-session-key";

/// Annotation naming the `mirrord up` service whose session created a branch resolved from a
/// `MirrordSplitConfig`, so the services attaching to it can say whom they share it with.
pub const UP_SERVICE_ANNOTATION: &str = "mirrord.metalbear.co/up-service";

/// The branches a `"*"` / ids request resolved to, as this session's inline entries.
#[derive(Debug, Default)]
pub struct ResolvedSplitConfigBranches {
    /// The entries, each carrying its branch id: the entry id plus the session key, so every
    /// service started under the key that points at the entry lands on one branch.
    pub entries: Vec<DatabaseBranchConfig>,
    /// The branch ids of those entries, for telling resolved branches from inline ones later
    /// in the flow.
    pub branch_ids: HashSet<String>,
    /// The `migrations` the session requests, keyed by the id of the entry whose own they
    /// replace. Empty when it requests none.
    pub migrations: BTreeMap<String, SqlBranchMigrationsConfig>,
}

/// Turns the operator's answer into inline branch entries under `session_key`. The session's own
/// `migrations` are put on them by [`entries_with_migrations`].
///
/// Each entry is parsed with this CLI's config version, so a setting the CLI does not know is
/// an error naming the entry rather than a silently dropped field.
pub fn entries_from_response(
    response: &ResolveSplitConfigDbBranchesResponse,
    session_key: &str,
) -> Result<ResolvedSplitConfigBranches, OperatorApiError> {
    let split_configs = response.split_configs.join("`, `");
    let mut resolved = ResolvedSplitConfigBranches::default();
    for entry in &response.entries {
        let id = format!("{}-{session_key}", entry.id);
        let mut config = entry.config.clone();
        if let serde_json::Value::Object(fields) = &mut config {
            fields.insert("id".to_owned(), serde_json::Value::String(id.clone()));
        }
        let config: DatabaseBranchConfig = serde_json::from_value(config).map_err(|error| {
            OperatorApiError::SplitConfigDbBranchEntry {
                id: entry.id.clone(),
                split_configs: split_configs.clone(),
                error: error.to_string(),
            }
        })?;
        resolved.entries.push(config);
        resolved.branch_ids.insert(id);
    }
    Ok(resolved)
}

/// What the messages about the requested `migrations` tell the user to do when no entry of the
/// workload can take them.
const NO_ENTRY_RUNS_MIGRATIONS: &str = "remove `migrations`, no branch of this workload runs them";

/// Puts the requested `migrations` on the entries they name, failing on a key that names no entry
/// that runs migrations. Returns them keyed by entry id; [`apply_resolved_entries`] checks them.
/// `configs` are the parsed `response.entries`, in the same order, and `request` is what the
/// session asked for, which the messages describe.
fn replace_migrations(
    response: &ResolveSplitConfigDbBranchesResponse,
    configs: &mut [DatabaseBranchConfig],
    request: &SplitConfigRequest,
    migrations: &SplitConfigMigrations,
) -> Result<BTreeMap<String, SqlBranchMigrationsConfig>, OperatorApiError> {
    let by_ids = matches!(request.entries(), SplitConfigDbBranches::Ids(_));
    let by_entry = match migrations {
        SplitConfigMigrations::ByEntry(by_entry) => by_entry.clone(),
        SplitConfigMigrations::Only(migrations) => {
            let id = only_sql_entry(response, configs, by_ids)?;
            BTreeMap::from([(id.to_owned(), migrations.clone())])
        }
    };

    let next_step = if response.entries.is_empty() {
        NO_ENTRY_RUNS_MIGRATIONS
    } else if by_ids {
        "key it by the id of a requested entry whose database runs migrations, or add the entry \
         to `entries`"
    } else {
        "key it by the id of an entry whose database runs migrations"
    };
    for (id, migrations) in &by_entry {
        let entry_error = |problem| OperatorApiError::SplitConfigMigrationsEntry {
            id: id.clone(),
            problem,
            entries: entries_listing(response),
            next_step,
        };
        let Some(config) = response
            .entries
            .iter()
            .zip(configs.iter_mut())
            .find_map(|(entry, config)| (entry.id == *id).then_some(config))
        else {
            return Err(entry_error(
                "is not one of the entries the session asks for",
            ));
        };
        let Some(slot) = config.migrations_mut() else {
            return Err(entry_error("is of a database type that runs no migrations"));
        };
        *slot = Some(migrations.clone());
    }
    Ok(by_entry)
}

/// The id of the only entry of `response` whose database supports migrations, the one
/// `migrations` without an entry id apply to. A ClickHouse entry counts only when there is no
/// other, so that adding one to a workload leaves the migrations of its SQL database where they
/// are. `by_ids` is whether the session asked for a list of ids, so `response` holds only those.
fn only_sql_entry<'a>(
    response: &'a ResolveSplitConfigDbBranchesResponse,
    configs: &[DatabaseBranchConfig],
    by_ids: bool,
) -> Result<&'a str, OperatorApiError> {
    let (clickhouse, other) = response
        .entries
        .iter()
        .zip(configs)
        .filter(|(_, config)| config.supports_migrations())
        .map(|(entry, config)| (entry.id.as_str(), config))
        .partition::<Vec<_>, _>(|(_, config)| {
            matches!(config, DatabaseBranchConfig::Clickhouse(_))
        });
    let sql = if other.is_empty() { clickhouse } else { other }
        .into_iter()
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    let holder = if by_ids {
        "the requested entries hold".to_owned()
    } else {
        format!(
            "MirrordSplitConfig `{}` defines",
            response.split_configs.join("`, `")
        )
    };
    let (sql_entries, next_step) = match sql.as_slice() {
        [id] => return Ok(*id),
        [] if response.entries.is_empty() => (entries_listing(response), NO_ENTRY_RUNS_MIGRATIONS),
        [] if by_ids => (
            format!("{holder} no SQL entry"),
            "request the SQL entry the migrations are for, or remove `migrations`",
        ),
        [] => (format!("{holder} no SQL entry"), NO_ENTRY_RUNS_MIGRATIONS),
        several => (
            format!("{holder} {}: `{}`", several.len(), several.join("`, `")),
            "key the migrations by entry id",
        ),
    };
    Err(OperatorApiError::SplitConfigMigrationsNeedEntryId {
        sql_entries,
        next_step,
    })
}

/// Where a relative migrations `path` resolves, for reading it before the session uploads it.
/// The session resolves it against the directory it runs in, so the check has to as well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationPaths<'a> {
    /// The check runs in the session's directory, as in the session itself and in
    /// `mirrord preview up`.
    CurrentDirectory,
    /// The session runs in this directory, as a `mirrord up` service with `run.directory` does.
    RelativeTo(&'a Path),
    /// Only absolute ones: something that runs before the session may create a relative one, as
    /// a `mirrord up` service's `pre_command` can, so the session reads those when it uploads
    /// them. A service's own `migrations` are absolute by then, resolved against the up file.
    AbsoluteOnly,
}

/// Reads the local migrations `path` of `config`, if it has one, as the session reads it for the
/// upload, so a missing directory or one over the upload limit fails before anything starts.
pub fn check_migrations_path(
    config: &DatabaseBranchConfig,
    paths: MigrationPaths<'_>,
) -> Result<(), OperatorApiError> {
    let mut migrations = config.migrations().cloned();
    let Some(path) = migrations
        .as_mut()
        .and_then(SqlBranchMigrationsConfig::path_mut)
    else {
        return Ok(());
    };
    match paths {
        MigrationPaths::CurrentDirectory => {}
        MigrationPaths::RelativeTo(directory) => *path = directory.join(&*path),
        MigrationPaths::AbsoluteOnly if path.is_absolute() => {}
        MigrationPaths::AbsoluteOnly => {
            // Nothing that runs before the session changes whether `remote` is valid.
            if let Some(SqlBranchMigrationsConfig::Container {
                remote: Some(remote),
                ..
            }) = &migrations
            {
                check_directory(MIGRATIONS_REMOTE, remote)?;
            }
            return Ok(());
        }
    };
    read_migrations(migrations.as_ref()).map(drop)
}

/// Checks the requested migrations now on `config`, the entry `id`, as an inline entry's are
/// checked, so a mistake in them is reported as theirs and not the entry's, and that a local
/// `path` can be uploaded. Checked before any session starts, a missing directory or one over the
/// upload limit stops `mirrord up` and `mirrord preview up` while nothing has changed in the
/// cluster yet.
fn check_requested_migrations(
    id: &str,
    config: &DatabaseBranchConfig,
    response: &ResolveSplitConfigDbBranchesResponse,
    paths: MigrationPaths<'_>,
) -> Result<(), OperatorApiError> {
    // Only the MirrordSplitConfig can set the entry's `name`, so this gets its own message.
    if config
        .database()
        .is_some_and(|database| database.name.is_none())
    {
        return Err(OperatorApiError::SplitConfigMigrationsEntryWithoutName {
            id: id.to_owned(),
            split_configs: response.split_configs.join("`, `"),
        });
    }
    let invalid = |error: String| OperatorApiError::SplitConfigMigrationsInvalid {
        id: id.to_owned(),
        error,
    };
    config
        .verify_migrations()
        .map_err(|error| invalid(error.to_string()))?;
    check_migrations_path(config, paths).map_err(|error| invalid(error.to_string()))
}

/// The entries of `response` with their database types, for messages that name the ids a
/// setting can refer to, or that the workload has none.
fn entries_listing(response: &ResolveSplitConfigDbBranchesResponse) -> String {
    let split_configs = response.split_configs.join("`, `");
    if response.entries.is_empty() {
        return if response.split_configs.is_empty() {
            "the workload has no dbBranches entries, no MirrordSplitConfig matches it".to_owned()
        } else {
            format!(
                "the workload has no dbBranches entries on MirrordSplitConfig `{split_configs}`"
            )
        };
    }
    let entries = response
        .entries
        .iter()
        .map(|entry| {
            let kind = entry.config.get("type").and_then(serde_json::Value::as_str);
            format!("`{}` ({})", entry.id, kind.unwrap_or("unknown type"))
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("the session's entries on MirrordSplitConfig `{split_configs}` are {entries}")
}

/// [`entries_from_response`], with the `migrations` the session requests put on the entries they
/// name (see [`replace_migrations`]). A key that names no entry fails, on a workload without
/// `dbBranches` too. The migrations themselves are not checked yet: [`apply_resolved_entries`]
/// checks them, on the entries the session keeps, given what this returns for them.
pub fn entries_with_migrations(
    response: &ResolveSplitConfigDbBranchesResponse,
    layer_config: &LayerConfig,
) -> Result<ResolvedSplitConfigBranches, OperatorApiError> {
    let mut resolved = entries_from_response(response, layer_config.key.as_str())?;
    if let Some(request) = layer_config.feature.db_branches.split_config_request()
        && let Some(migrations) = request.migrations()
    {
        resolved.migrations =
            replace_migrations(response, &mut resolved.entries, request, migrations)?;
    }
    Ok(resolved)
}

/// Writes `resolved`, what [`entries_with_migrations`] made of `response` for `layer_config`, into
/// `layer_config` as inline entries, so every later reader (branch creation, portforwards, the
/// internal proxy) sees concrete entries, and runs the branch checks the config couldn't run
/// while it only held the request (each entry's own checks, the requested migrations, and the
/// env override conflict).
///
/// The session applies the answer to its config this way, and the checks before `mirrord up`
/// and `mirrord preview up` start apply it to a copy of each service's config, so they reject
/// what the session would. Returns the checks' warnings.
pub fn apply_resolved_entries(
    layer_config: &mut LayerConfig,
    response: &ResolveSplitConfigDbBranchesResponse,
    resolved: &ResolvedSplitConfigBranches,
    paths: MigrationPaths<'_>,
) -> Result<Vec<String>, OperatorApiError> {
    // `resolved` holds one entry per entry of `response`, in its order, as long as the caller
    // placed it from this `response`.
    debug_assert_eq!(
        response.entries.len(),
        resolved.entries.len(),
        "`resolved` was placed from another `response`"
    );
    for (entry, config) in response.entries.iter().zip(&resolved.entries) {
        if resolved.migrations.contains_key(&entry.id) {
            check_requested_migrations(&entry.id, config, response, paths)?;
        }
    }
    layer_config
        .feature
        .db_branches
        .set_inline(resolved.entries.clone());

    let mut context = ConfigContext::default();
    layer_config
        .verify_db_branches(&mut context)
        .map_err(OperatorApiError::ResolvedDbBranchesInvalid)?;
    Ok(context.into_warnings())
}

/// The copy mode a branch spec asks for, as the user spells it (`empty`, `schema`, `all`),
/// followed by the modes of a PostgreSQL branch's additional databases. `None` when the spec
/// leaves the choice to the operator: a generic branch without `copy` may still get a copy Job
/// from its admin profile, so two such specs cannot be compared here.
///
/// Keep in step with [`entry_copy_modes`], the same comparison before a spec exists.
pub fn copy_mode(spec: &BranchDatabaseSpec) -> Option<String> {
    let copy = match spec.dialect().ok()? {
        DialectConfig::Postgres(options) => {
            let mut mode = sql_copy_mode(&options.copy)?;
            let mut additional = options.additional_databases.iter().collect::<Vec<_>>();
            additional.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            for database in additional {
                let database_mode = sql_copy_mode(&database.copy)?;
                mode.push_str(&format!(", {}: {database_mode}", database.name));
            }
            return Some(mode);
        }
        DialectConfig::Mysql(options) => serde_json::to_value(&options.copy),
        DialectConfig::Mariadb(options) => serde_json::to_value(&options.copy),
        DialectConfig::Mssql(options) => serde_json::to_value(&options.copy),
        DialectConfig::Clickhouse(options) => serde_json::to_value(&options.copy),
        DialectConfig::Cockroachdb(options) => serde_json::to_value(&options.copy),
        DialectConfig::Spanner(options) => serde_json::to_value(&options.copy),
        DialectConfig::Mongodb(options) => serde_json::to_value(&options.copy),
        DialectConfig::Redis(options) => serde_json::to_value(&options.copy),
        DialectConfig::Dynamodb(options) => serde_json::to_value(&options.copy),
        DialectConfig::S3(options) => serde_json::to_value(&options.copy),
        DialectConfig::Turbopuffer(options) => serde_json::to_value(&options.copy),
        DialectConfig::Generic(options) => return options.copy.is_some().then(|| "job".to_owned()),
    };
    mode_of(copy.ok()?)
}

/// [`copy_mode`] for a config entry, for comparing entries before any branch spec exists.
///
/// `None` for generic entries as well, with or without a copy Job: [`check_attach_copy_mode`]
/// never refuses a generic branch, so there is nothing to compare.
pub fn entry_copy_modes(entry: &DatabaseBranchConfig) -> Option<String> {
    let mut modes = <&str>::from(entry.copy_mode()?).to_owned();
    let mut additional = entry.pg_additional_databases().iter().collect::<Vec<_>>();
    additional.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    for database in additional {
        let database_mode = <&str>::from(database.copy.mode());
        modes.push_str(&format!(", {}: {database_mode}", database.name));
    }
    Some(modes)
}

fn sql_copy_mode(copy: &SqlBranchCopyConfig) -> Option<String> {
    mode_of(serde_json::to_value(copy).ok()?)
}

fn mode_of(copy: serde_json::Value) -> Option<String> {
    copy.get("mode")?.as_str().map(|mode| mode.to_lowercase())
}

/// A session attaching to a branch another service created under the same key must ask for
/// the copy mode the branch was built with: the data is already there, and a different mode
/// would mean a different branch. Everything else on the entry (`connection`, `version`,
/// `ttlSecs`) is the creator's call and is not compared.
pub fn check_attach_copy_mode(
    existing: &BranchDatabase,
    requested: &BranchDatabaseSpec,
) -> Result<(), OperatorApiError> {
    let (Some(existing_mode), Some(requested_mode)) =
        (copy_mode(&existing.spec), copy_mode(requested))
    else {
        return Ok(());
    };
    if existing_mode == requested_mode {
        return Ok(());
    }
    let created_by = match existing.annotations().get(UP_SERVICE_ANNOTATION) {
        Some(service) => format!("the `mirrord up` service `{service}`"),
        None => format!(
            "a session targeting `{}/{}`",
            existing.spec.target.kind.to_lowercase(),
            existing.spec.target.name
        ),
    };
    Err(OperatorApiError::BranchCopyModeMismatch {
        branch_id: existing.spec.id.clone(),
        existing_mode,
        requested_mode,
        created_by,
    })
}

/// Warnings for branches of this session whose resolved source database is the one another
/// branch under the same key was copied from: two `dbBranches` entries with different ids
/// that point at one database give two copies of it, which is rarely what the admin meant.
///
/// `ours` are this session's branches, `siblings` every branch under the key (ours included).
/// Branches without a recorded source (older operators, or not yet resolved) are skipped, and
/// a source only counts as the same one within one target namespace, since a relative host
/// such as `postgres` names a different Service in each. A pair of our own branches is reported
/// once, on the later name.
pub fn same_source_warnings<'a>(
    ours: impl IntoIterator<Item = &'a BranchDatabase>,
    siblings: &[BranchDatabase],
) -> Vec<String> {
    let mut by_source: BTreeMap<(String, String), Vec<&BranchDatabase>> = BTreeMap::new();
    for sibling in siblings {
        if let Some(source) = sibling
            .status
            .as_ref()
            .and_then(|status| status.source.as_ref())
        {
            let namespace = sibling
                .annotations()
                .get(TARGET_NAMESPACE_ANNOTATION)
                .cloned()
                .unwrap_or_default();
            by_source
                .entry((namespace, source.to_string()))
                .or_default()
                .push(sibling);
        }
    }

    let mut warnings = Vec::new();
    let mut ours_by_name: HashMap<String, &BranchDatabase> = HashMap::new();
    for branch in ours {
        ours_by_name.insert(branch.name_any(), branch);
    }
    for ((_, source), branches) in &by_source {
        for branch in branches {
            let name = branch.name_any();
            if ours_by_name.contains_key(&name).not() {
                continue;
            }
            for other in branches {
                let other_name = other.name_any();
                if other_name == name
                    || (ours_by_name.contains_key(&other_name) && other_name > name)
                {
                    continue;
                }
                warnings.push(format!(
                    "branch `{}` resolved to the same database as `{}` ({}): {source}\n  help: If \
                     these should share a branch, give both SplitConfig entries the same id.",
                    branch.spec.id, other.spec.id, other.spec.target.name,
                ));
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
    use kube::api::ObjectMeta;
    use mirrord_config::{LayerFileConfig, config::MirrordConfig};
    use serde_json::{Value, json};

    use super::*;
    use crate::crd::{
        db_branching::{
            branch_database::{
                PgAdditionalDatabase, PostgresOptions, SqlBranchCopyConfig, SqlBranchCopyMode,
            },
            core::{BranchDatabasePhase, BranchDatabaseStatus, BranchSourceInfo, ConnectionSource},
            split_config::ResolvedSplitConfigDbBranch,
        },
        session::KubeResourceTarget,
    };

    fn pg_branch(name: &str, id: &str, creator: &str, mode: SqlBranchCopyMode) -> BranchDatabase {
        BranchDatabase {
            metadata: ObjectMeta {
                name: Some(name.to_owned()),
                ..Default::default()
            },
            spec: BranchDatabaseSpec {
                id: id.to_owned(),
                connection_source: ConnectionSource::Url(
                    vec![crate::crd::db_branching::core::ConnectionSourceKind::Env {
                        container: None,
                        variable: "DATABASE_URL".to_owned(),
                    }]
                    .into(),
                ),
                database_name: None,
                target: KubeResourceTarget {
                    api_version: "apps/v1".to_owned(),
                    kind: "Deployment".to_owned(),
                    name: creator.to_owned(),
                    container: String::new(),
                },
                ttl_secs: 300,
                version: None,
                image: None,
                profile: None,
                postgres_options: Some(PostgresOptions {
                    copy: SqlBranchCopyConfig {
                        mode,
                        items: None,
                        dump_args: None,
                        exclude_tables: Vec::new(),
                    },
                    iam_auth: None,
                    connection_settings: Default::default(),
                    query_params: Default::default(),
                    additional_databases: Default::default(),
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
            },
            status: None,
        }
    }

    fn with_source(mut branch: BranchDatabase, host: &str, database: &str) -> BranchDatabase {
        branch.status = Some(BranchDatabaseStatus {
            pod_name: None,
            phase: BranchDatabasePhase::Ready,
            expire_time: MicroTime(Default::default()),
            session_info: Default::default(),
            error: None,
            migrations: None,
            copy: None,
            conditions: Vec::new(),
            source: Some(BranchSourceInfo {
                host: host.to_owned(),
                port: Some(5432),
                database: Some(database.to_owned()),
            }),
            source_names: Vec::new(),
        });
        branch
    }

    /// Resolved entries get their branch id written in, and a setting this CLI does not know
    /// names the entry and the configs it came from instead of being dropped.
    #[test]
    fn entries_from_response_set_the_branch_id_and_name_unknown_settings() {
        let response = ResolveSplitConfigDbBranchesResponse {
            entries: vec![ResolvedSplitConfigDbBranch {
                id: "orders-pg".to_owned(),
                config: serde_json::json!({
                    "type": "pg",
                    "connection": { "url": "DATABASE_URL" },
                    "copy": { "mode": "empty" }
                }),
            }],
            split_configs: vec!["cake-maker".to_owned()],
            warnings: Vec::new(),
        };
        let resolved = entries_from_response(&response, "a1b2c3").expect("entry parses");
        let [entry] = resolved.entries.as_slice() else {
            panic!(
                "one entry resolves to one branch, got {:?}",
                resolved.entries
            );
        };
        assert_eq!(
            entry.base().and_then(|base| base.id.as_deref()),
            Some("orders-pg-a1b2c3")
        );
        assert!(resolved.branch_ids.contains("orders-pg-a1b2c3"));

        let unknown = ResolveSplitConfigDbBranchesResponse {
            entries: vec![ResolvedSplitConfigDbBranch {
                id: "orders-pg".to_owned(),
                config: serde_json::json!({
                    "type": "pg",
                    "connection": { "url": "DATABASE_URL" },
                    "from_the_future": true
                }),
            }],
            split_configs: vec!["cake-maker".to_owned()],
            warnings: Vec::new(),
        };
        let error = entries_from_response(&unknown, "a1b2c3")
            .expect_err("an unknown setting is an error")
            .to_string();
        assert!(
            error.contains("orders-pg") && error.contains("cake-maker"),
            "{error}"
        );
        assert!(error.contains("from_the_future"), "{error}");
    }

    fn pg_entry(id: &str) -> ResolvedSplitConfigDbBranch {
        ResolvedSplitConfigDbBranch {
            id: id.to_owned(),
            config: json!({
                "type": "pg",
                "name": "orders",
                "connection": { "url": "DATABASE_URL" }
            }),
        }
    }

    fn mongodb_entry(id: &str) -> ResolvedSplitConfigDbBranch {
        ResolvedSplitConfigDbBranch {
            id: id.to_owned(),
            config: json!({
                "type": "mongodb",
                "connection": { "url": { "type": "env", "variable": "MONGO_URL" } }
            }),
        }
    }

    fn response(entries: Vec<ResolvedSplitConfigDbBranch>) -> ResolveSplitConfigDbBranchesResponse {
        ResolveSplitConfigDbBranchesResponse {
            entries,
            split_configs: vec!["cake-maker".to_owned()],
            warnings: Vec::new(),
        }
    }

    /// A default config whose `feature.db_branches` is `db_branches`.
    fn config_requesting(db_branches: Value) -> LayerConfig {
        let mut config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .expect("default config generates");
        config.feature.db_branches =
            serde_json::from_value(db_branches).expect("the db_branches request parses");
        config
    }

    /// [`apply_resolved_entries`] on what [`entries_with_migrations`] makes of `response`, as the
    /// session runs them. Returns the resolved branches.
    fn apply(
        config: &mut LayerConfig,
        response: &ResolveSplitConfigDbBranchesResponse,
        paths: MigrationPaths<'_>,
    ) -> Result<ResolvedSplitConfigBranches, OperatorApiError> {
        let resolved = entries_with_migrations(response, config)?;
        apply_resolved_entries(config, response, &resolved, paths)?;
        Ok(resolved)
    }

    /// `migrations` from the request are checked like an inline entry's once they replace the
    /// entry's own, and a local `path` is read, so migrations without files to run, or with a
    /// directory that isn't there, stop the session before anything is created, naming the
    /// entry. The same migrations with an existing directory pass.
    #[test]
    fn apply_resolved_entries_checks_the_requested_migrations() {
        let response = response(vec![pg_entry("orders-pg")]);
        let directory = tempfile::tempdir().expect("temp dir");
        std::fs::write(directory.path().join("V1__orders.sql"), "SELECT 1;")
            .expect("migration file written");
        let config_with = |migrations: Value| {
            config_requesting(json!({ "entries": "*", "migrations": migrations }))
        };

        for (migrations, why) in [
            (
                json!({ "flavor": "flyway" }),
                "flyway without `path` or `locations` has nothing to run",
            ),
            (
                json!({ "flavor": "flyway", "path": directory.path().join("missing") }),
                "the `path` directory doesn't exist",
            ),
        ] {
            let error = apply(
                &mut config_with(migrations),
                &response,
                MigrationPaths::CurrentDirectory,
            )
            .expect_err(why);
            assert!(
                matches!(
                    &error,
                    OperatorApiError::SplitConfigMigrationsInvalid { id, .. } if id == "orders-pg"
                ),
                "{error:?}"
            );
        }

        let resolved = apply(
            &mut config_with(json!({ "flavor": "flyway", "path": directory.path() })),
            &response,
            MigrationPaths::CurrentDirectory,
        )
        .expect("flyway with an existing `path` is valid");
        assert!(
            resolved
                .entries
                .first()
                .and_then(DatabaseBranchConfig::migrations)
                .is_some()
        );
    }

    /// A relative `path` is read where the session resolves it: against the service's
    /// `run.directory` with [`MigrationPaths::RelativeTo`], as `mirrord up` checks it, and against
    /// the directory of this process with [`MigrationPaths::CurrentDirectory`], as the session and
    /// `mirrord preview up` do. A directory that only exists in another place fails, naming the
    /// entry. An absolute `path` is read as it is, with [`MigrationPaths::AbsoluteOnly`] too, which
    /// leaves only a relative one to the session.
    #[test]
    fn apply_resolved_entries_reads_a_relative_path_where_the_session_runs() {
        let run_directory = tempfile::tempdir().expect("temp dir");
        let relative = "migrations-only-the-session-directory-has";
        let migrations = run_directory.path().join(relative);
        std::fs::create_dir(&migrations).expect("migrations directory created");
        std::fs::write(migrations.join("V1__orders.sql"), "SELECT 1;")
            .expect("migration file written");
        let config = |path: &Path| {
            config_requesting(json!({
                "entries": "*",
                "migrations": { "flavor": "flyway", "path": path }
            }))
        };
        let response = response(vec![pg_entry("orders-pg")]);
        let fails_naming_the_entry = |result: Result<_, OperatorApiError>, why: &str| {
            let error = result.expect_err(why);
            assert!(
                matches!(
                    &error,
                    OperatorApiError::SplitConfigMigrationsInvalid { id, .. } if id == "orders-pg"
                ),
                "{error:?}"
            );
        };

        let resolved = apply(
            &mut config(Path::new(relative)),
            &response,
            MigrationPaths::RelativeTo(run_directory.path()),
        )
        .expect("the relative `path` exists in the session's directory");
        assert!(
            resolved
                .entries
                .first()
                .and_then(DatabaseBranchConfig::migrations)
                .is_some()
        );

        fails_naming_the_entry(
            apply(
                &mut config(Path::new(relative)),
                &response,
                MigrationPaths::CurrentDirectory,
            ),
            "the relative `path` doesn't exist in the directory of this process",
        );
        let elsewhere = tempfile::tempdir().expect("temp dir");
        fails_naming_the_entry(
            apply(
                &mut config(Path::new(relative)),
                &response,
                MigrationPaths::RelativeTo(elsewhere.path()),
            ),
            "the relative `path` doesn't exist in another service's directory",
        );

        apply(
            &mut config(&migrations),
            &response,
            MigrationPaths::RelativeTo(elsewhere.path()),
        )
        .expect("an absolute `path` is read as it is");
        fails_naming_the_entry(
            apply(
                &mut config(&elsewhere.path().join("missing")),
                &response,
                MigrationPaths::RelativeTo(run_directory.path()),
            ),
            "a missing absolute `path` fails wherever the session runs",
        );

        apply(
            &mut config(Path::new("migrations-a-pre-command-creates")),
            &response,
            MigrationPaths::AbsoluteOnly,
        )
        .expect("a relative `path` something may create before the session starts is not read");
        fails_naming_the_entry(
            apply(
                &mut config(&elsewhere.path().join("missing")),
                &response,
                MigrationPaths::AbsoluteOnly,
            ),
            "a missing absolute `path`, like a service's own `migrations`, is still read",
        );
    }

    /// An entry without a database `name` can't run the requested migrations, and only the
    /// MirrordSplitConfig can set it, so the message sends the user to its owner rather than to
    /// their own `migrations`.
    #[test]
    fn requested_migrations_on_an_entry_without_name_name_the_split_config() {
        let unnamed = ResolvedSplitConfigDbBranch {
            id: "orders-pg".to_owned(),
            config: json!({ "type": "pg", "connection": { "url": "DATABASE_URL" } }),
        };
        let error = apply(
            &mut config_requesting(json!({
                "entries": "*",
                "migrations": { "flavor": "container", "image": "example.com/migrate:1" }
            })),
            &response(vec![unnamed]),
            MigrationPaths::CurrentDirectory,
        )
        .expect_err("the entry sets no `name`");
        assert!(
            matches!(
                &error,
                OperatorApiError::SplitConfigMigrationsEntryWithoutName { id, split_configs }
                    if id == "orders-pg" && split_configs == "cake-maker"
            ),
            "{error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("ask the MirrordSplitConfig owner"),
            "{error}"
        );
    }

    /// `migrations` without an entry id go on the only SQL entry. Without one, the message says
    /// what holds no SQL entry: the MirrordSplitConfig for `"*"`, and for a list of ids the
    /// requested entries, whose fix is to request the SQL entry.
    #[test]
    fn migrations_without_an_entry_id_need_one_sql_entry() {
        let migrations = json!({ "flavor": "container", "image": "example.com/migrate:1" });
        let only_mongodb = response(vec![mongodb_entry("events-mongo")]);

        let all = entries_with_migrations(
            &only_mongodb,
            &config_requesting(json!({ "entries": "*", "migrations": &migrations })),
        )
        .expect_err("the workload has no SQL entry")
        .to_string();
        assert!(
            all.contains("MirrordSplitConfig `cake-maker` defines no SQL entry"),
            "{all}"
        );
        assert!(all.contains(NO_ENTRY_RUNS_MIGRATIONS), "{all}");

        let ids = entries_with_migrations(
            &only_mongodb,
            &config_requesting(json!({ "entries": ["events-mongo"], "migrations": &migrations })),
        )
        .expect_err("the requested entries hold no SQL entry")
        .to_string();
        assert!(
            ids.contains("the requested entries hold no SQL entry"),
            "{ids}"
        );
        assert!(
            ids.contains("request the SQL entry the migrations are for"),
            "{ids}"
        );

        let resolved = entries_with_migrations(
            &response(vec![mongodb_entry("events-mongo"), pg_entry("orders-pg")]),
            &config_requesting(json!({ "entries": "*", "migrations": &migrations })),
        )
        .expect("the only SQL entry takes the migrations");
        assert_eq!(
            resolved.migrations.keys().collect::<Vec<_>>(),
            ["orders-pg"]
        );
        assert!(
            resolved
                .entries
                .get(1)
                .and_then(DatabaseBranchConfig::migrations)
                .is_some()
        );
    }

    /// A key must name an entry of the session whose database runs migrations. On a workload
    /// without `dbBranches` both forms fail, saying the workload has no entries.
    #[test]
    fn keyed_migrations_name_an_entry_that_runs_them() {
        let container = json!({ "flavor": "container", "image": "example.com/migrate:1" });

        let error = entries_with_migrations(
            &response(vec![mongodb_entry("events-mongo"), pg_entry("orders-pg")]),
            &config_requesting(
                json!({ "entries": "*", "migrations": { "events-mongo": &container } }),
            ),
        )
        .expect_err("mongodb runs no migrations")
        .to_string();
        assert!(
            error.contains("`events-mongo`, which is of a database type that runs no migrations"),
            "{error}"
        );
        assert!(error.contains("`orders-pg` (pg)"), "{error}");

        let error = entries_with_migrations(
            &response(vec![mongodb_entry("events-mongo")]),
            &config_requesting(json!({
                "entries": ["events-mongo"],
                "migrations": { "orders-pg": &container }
            })),
        )
        .expect_err("`orders-pg` is not requested")
        .to_string();
        assert!(
            error.contains("is not one of the entries the session asks for"),
            "{error}"
        );
        assert!(error.contains("or add the entry to `entries`"), "{error}");

        let no_entries = ResolveSplitConfigDbBranchesResponse::default();
        for migrations in [json!({ "orders-pg": &container }), container.clone()] {
            let error = entries_with_migrations(
                &no_entries,
                &config_requesting(json!({ "entries": "*", "migrations": migrations })),
            )
            .expect_err("a workload without dbBranches has no entry to run migrations on")
            .to_string();
            assert!(
                error.contains(
                    "the workload has no dbBranches entries, no MirrordSplitConfig matches it"
                ),
                "{error}"
            );
            assert!(error.contains(NO_ENTRY_RUNS_MIGRATIONS), "{error}");
        }
    }

    /// Attaching with the creator's copy mode is fine; a different mode is refused, naming the
    /// branch, both modes, and, without a `mirrord up` service to name, the creator's target.
    #[test]
    fn attach_copy_mode_must_match_the_creator() {
        let existing = pg_branch(
            "b",
            "orders-pg-a1b2c3",
            "cake-maker",
            SqlBranchCopyMode::Schema,
        );
        let same = pg_branch("b", "orders-pg-a1b2c3", "orders", SqlBranchCopyMode::Schema);
        assert!(check_attach_copy_mode(&existing, &same.spec).is_ok());

        let other = pg_branch("b", "orders-pg-a1b2c3", "orders", SqlBranchCopyMode::Empty);
        let error = check_attach_copy_mode(&existing, &other.spec).expect_err("mismatch");
        let OperatorApiError::BranchCopyModeMismatch {
            branch_id,
            existing_mode,
            requested_mode,
            created_by,
        } = error
        else {
            panic!("unexpected error {error:?}");
        };
        assert_eq!(branch_id, "orders-pg-a1b2c3");
        assert_eq!(existing_mode, "schema");
        assert_eq!(requested_mode, "empty");
        assert_eq!(created_by, "a session targeting `deployment/cake-maker`");
    }

    /// A PostgreSQL entry's additional databases are copied too, so their modes are part of
    /// what an attaching service has to agree on.
    #[test]
    fn attach_compares_additional_database_copy_modes() {
        let with_additional = |mode| {
            let mut branch = pg_branch(
                "b",
                "orders-pg-a1b2c3",
                "cake-maker",
                SqlBranchCopyMode::Schema,
            );
            let options = branch.spec.postgres_options.as_mut().expect("a pg branch");
            options.additional_databases = vec![PgAdditionalDatabase {
                name: "analytics".to_owned(),
                connection_source: None,
                copy: SqlBranchCopyConfig {
                    mode,
                    items: None,
                    dump_args: None,
                    exclude_tables: Vec::new(),
                },
            }];
            branch
        };
        let existing = with_additional(SqlBranchCopyMode::Schema);
        assert!(
            check_attach_copy_mode(&existing, &with_additional(SqlBranchCopyMode::Schema).spec)
                .is_ok()
        );

        let error =
            check_attach_copy_mode(&existing, &with_additional(SqlBranchCopyMode::Empty).spec)
                .expect_err("the additional database's mode differs");
        let OperatorApiError::BranchCopyModeMismatch {
            existing_mode,
            requested_mode,
            ..
        } = error
        else {
            panic!("unexpected error {error:?}");
        };
        assert_eq!(existing_mode, "schema, analytics: schema");
        assert_eq!(requested_mode, "schema, analytics: empty");
    }

    /// Two branches under one key copied from the same database warn on the session that owns
    /// the second one, naming both branches, the other branch's creator, and the database.
    /// Branches with distinct sources, or without a recorded one, stay quiet.
    #[test]
    fn same_source_is_warned_once_per_pair_and_only_for_own_branches() {
        let orders = with_source(
            pg_branch(
                "orders",
                "orders-pg-a1b2c3",
                "cake-maker",
                SqlBranchCopyMode::Empty,
            ),
            "orders-db.bakery.svc",
            "orders",
        );
        let main = with_source(
            pg_branch("main", "pg-main-a1b2c3", "shop", SqlBranchCopyMode::Empty),
            "orders-db.bakery.svc",
            "orders",
        );
        let users = with_source(
            pg_branch("users", "users-pg-a1b2c3", "shop", SqlBranchCopyMode::Empty),
            "users-db.bakery.svc",
            "users",
        );
        let unresolved = pg_branch("old", "old-a1b2c3", "shop", SqlBranchCopyMode::Empty);
        let siblings = vec![orders.clone(), main.clone(), users.clone(), unresolved];

        let warnings = same_source_warnings([&main, &users], &siblings);
        let [warning] = warnings.as_slice() else {
            panic!("one shared source gives one warning, got {warnings:?}");
        };
        assert!(
            warning.starts_with(
                "branch `pg-main-a1b2c3` resolved to the same database as `orders-pg-a1b2c3` \
                 (cake-maker): orders-db.bakery.svc:5432/orders"
            ),
            "{warning}"
        );
        assert!(warning.contains("give both SplitConfig entries the same id"));

        assert!(same_source_warnings([&users], &siblings).is_empty());

        // Both branches ours: the pair is still one warning, not one per direction.
        let warnings = same_source_warnings([&orders, &main, &users], &siblings);
        let [warning] = warnings.as_slice() else {
            panic!("a pair of our own branches gives one warning, got {warnings:?}");
        };
        assert!(
            warning.starts_with(
                "branch `orders-pg-a1b2c3` resolved to the same database as `pg-main-a1b2c3`"
            ),
            "{warning}"
        );

        // The same relative host in another target namespace is another database.
        let mut elsewhere = main.clone();
        elsewhere
            .metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(TARGET_NAMESPACE_ANNOTATION.to_owned(), "other".to_owned());
        let siblings = vec![orders.clone(), elsewhere.clone()];
        assert!(same_source_warnings([&elsewhere], &siblings).is_empty());
    }
}
