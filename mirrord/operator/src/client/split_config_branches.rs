//! `feature.db_branches: "*"` / `["id", ...]`: the entries come from the `dbBranches` on the
//! target's `MirrordSplitConfig`, resolved by the operator, and sessions started under one key
//! that point at the same entry share one branch. The pieces here are pure; the operator call
//! and the create-and-wait flow live in [`OperatorApi::prepare_branch_dbs`].
//!
//! [`OperatorApi::prepare_branch_dbs`]: crate::client::OperatorApi::prepare_branch_dbs

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Not,
};

use kube::ResourceExt;
use mirrord_config::{
    LayerConfig,
    config::ConfigContext,
    feature::database_branches::{DatabaseBranchConfig, SplitConfigMigrations, SplitConfigRequest},
};

use crate::{
    client::error::OperatorApiError,
    crd::{
        TARGET_NAMESPACE_ANNOTATION,
        db_branching::{
            branch_database::{
                BranchDatabase, BranchDatabaseSpec, DialectConfig, SqlBranchCopyConfig,
            },
            split_config::ResolveSplitConfigDbBranchesResponse,
        },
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
}

/// Turns the operator's answer into inline branch entries under `session_key`, with
/// `migrations` replacing the `migrations` of the entries they name.
///
/// Each entry is parsed with this CLI's config version, so a setting the CLI does not know is
/// an error naming the entry rather than a silently dropped field.
pub fn entries_from_response(
    response: &ResolveSplitConfigDbBranchesResponse,
    session_key: &str,
    migrations: Option<&SplitConfigMigrations>,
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

    // A workload without `dbBranches` gives no branches to run migrations on, and the session
    // goes on without branches as it does without `migrations`.
    if let Some(migrations) = migrations
        && response.entries.is_empty().not()
    {
        replace_migrations(response, &mut resolved.entries, migrations)?;
    }
    Ok(resolved)
}

/// Puts `migrations` on the entries they name. `configs` are the parsed `response.entries`, in
/// the same order.
fn replace_migrations(
    response: &ResolveSplitConfigDbBranchesResponse,
    configs: &mut [DatabaseBranchConfig],
    migrations: &SplitConfigMigrations,
) -> Result<(), OperatorApiError> {
    let ids = response.entries.iter().map(|entry| entry.id.as_str());
    let split_configs = response.split_configs.join("`, `");

    match migrations {
        SplitConfigMigrations::Only(migrations) => {
            let mut sql = ids
                .zip(configs.iter_mut())
                .filter_map(|(id, config)| Some((id, config.migrations_mut()?)))
                .collect::<Vec<_>>();
            if let [(_, slot)] = sql.as_mut_slice() {
                **slot = Some(migrations.clone());
                return Ok(());
            }
            let (sql_entries, next_step) = match sql.as_slice() {
                [] => (
                    format!("MirrordSplitConfig `{split_configs}` defines no SQL entry"),
                    "remove `migrations`, no branch of this workload runs them",
                ),
                several => (
                    format!(
                        "MirrordSplitConfig `{split_configs}` defines {}: `{}`",
                        several.len(),
                        several
                            .iter()
                            .map(|(id, _)| *id)
                            .collect::<Vec<_>>()
                            .join("`, `")
                    ),
                    "key the migrations by entry id",
                ),
            };
            Err(OperatorApiError::SplitConfigMigrationsNeedEntryId {
                sql_entries,
                next_step,
            })
        }
        SplitConfigMigrations::ByEntry(by_entry) => {
            for (id, migrations) in by_entry {
                let entry_error = |problem| OperatorApiError::SplitConfigMigrationsEntry {
                    id: id.clone(),
                    problem,
                    entries: entries_listing(response),
                };
                let Some(config) = ids
                    .clone()
                    .zip(configs.iter_mut())
                    .find_map(|(entry_id, config)| (entry_id == id).then_some(config))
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
            Ok(())
        }
    }
}

/// The entries of `response`, which is never empty here, with their database types, for messages
/// that name the ids a setting can refer to.
fn entries_listing(response: &ResolveSplitConfigDbBranchesResponse) -> String {
    let entries = response
        .entries
        .iter()
        .map(|entry| {
            let kind = entry.config.get("type").and_then(serde_json::Value::as_str);
            format!("`{}` ({})", entry.id, kind.unwrap_or("unknown type"))
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "the session's entries on MirrordSplitConfig `{}` are {entries}",
        response.split_configs.join("`, `")
    )
}

/// Writes the entries a `"*"` / ids request resolved to into `layer_config` as inline entries, so
/// every later reader (branch creation, portforwards, the internal proxy) sees concrete entries,
/// and runs the branch checks the config couldn't run while it only held the request (each
/// entry's own checks, and the env override conflict).
///
/// The session applies the answer to its config this way, and `mirrord up`'s check before launch
/// applies it to a copy of each service's config, so it rejects exactly what the session would.
/// Returns the resolved branches and the checks' warnings.
pub fn apply_resolved_entries(
    layer_config: &mut LayerConfig,
    response: &ResolveSplitConfigDbBranchesResponse,
) -> Result<(ResolvedSplitConfigBranches, Vec<String>), OperatorApiError> {
    let migrations = layer_config
        .feature
        .db_branches
        .split_config_request()
        .and_then(SplitConfigRequest::migrations);
    let resolved = entries_from_response(response, layer_config.key.as_str(), migrations)?;
    layer_config
        .feature
        .db_branches
        .set_inline(resolved.entries.clone());

    let mut context = ConfigContext::default();
    layer_config
        .verify_db_branches(&mut context)
        .map_err(OperatorApiError::ResolvedDbBranchesInvalid)?;
    Ok((resolved, context.into_warnings()))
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
        let resolved = entries_from_response(&response, "a1b2c3", None).expect("entry parses");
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
        let error = entries_from_response(&unknown, "a1b2c3", None)
            .expect_err("an unknown setting is an error")
            .to_string();
        assert!(
            error.contains("orders-pg") && error.contains("cake-maker"),
            "{error}"
        );
        assert!(error.contains("from_the_future"), "{error}");
    }

    /// `migrations` from the request are checked like the entry's own once they replace them, so
    /// migrations without files to run stop the session before anything is created, and the same
    /// migrations with a `path` pass.
    #[test]
    fn apply_resolved_entries_checks_the_requested_migrations() {
        let response = ResolveSplitConfigDbBranchesResponse {
            entries: vec![ResolvedSplitConfigDbBranch {
                id: "orders-pg".to_owned(),
                config: serde_json::json!({
                    "type": "pg",
                    "name": "orders",
                    "connection": { "url": "DATABASE_URL" }
                }),
            }],
            split_configs: vec!["cake-maker".to_owned()],
            warnings: Vec::new(),
        };
        let config_with = |migrations: serde_json::Value| {
            let mut config = LayerFileConfig::default()
                .generate_config(&mut ConfigContext::default().strict_env(true))
                .expect("default config generates");
            config.feature.db_branches = serde_json::from_value(serde_json::json!({
                "entries": "*",
                "migrations": migrations
            }))
            .expect("a request with migrations parses");
            config
        };

        let error = apply_resolved_entries(
            &mut config_with(serde_json::json!({ "flavor": "flyway" })),
            &response,
        )
        .expect_err("flyway without `path` or `locations` has nothing to run");
        assert!(
            matches!(error, OperatorApiError::ResolvedDbBranchesInvalid(_)),
            "{error:?}"
        );

        let (resolved, _) = apply_resolved_entries(
            &mut config_with(serde_json::json!({
                "flavor": "flyway",
                "path": "/repo/migrations"
            })),
            &response,
        )
        .expect("flyway with a `path` is valid");
        assert!(
            resolved
                .entries
                .first()
                .and_then(DatabaseBranchConfig::migrations)
                .is_some()
        );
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
