//! What `mirrord up` checks before it starts the services that request DB branching
//! (`feature.db_branches: "*"`, the default of the modes that branch) or split queues. The
//! operator is asked what each service's DB branching request resolves to, so an operator that
//! can't serve it, or rejects it, stops the run before any session starts, and what the services
//! will get is printed up front. A mode's `queues` line the operator can't serve stops it too.
//!
//! The sessions still resolve the request themselves: the lookup here creates nothing, and each
//! session's resolution is what marks the branches as shared under the run's key.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Not,
    sync::Arc,
};

use futures::future::join_all;
use itertools::Itertools;
use mirrord_analytics::NullReporter;
use mirrord_config::{
    LayerConfig,
    feature::database_branches::{
        DatabaseBranchConfig, DatabaseBranchEngine, DatabaseBranchesConfig, SplitConfigRequest,
        SqlBranchMigrationsConfig,
    },
    target::Target,
};
use mirrord_operator::{
    client::{
        NoClientCert, OperatorApi,
        error::OperatorApiError,
        required_branching_feature,
        split_config_branches::{
            MigrationPaths, apply_resolved_entries, check_migrations_path, entries_with_migrations,
            entry_copy_modes,
        },
    },
    crd::NewOperatorFeature,
};
use mirrord_progress::NullProgress;
use mirrord_up::{Printer, RequestOrigin, SubprocessCfg};
use thiserror::Error;

use super::UpCliError;
use crate::{
    connection::{OperatorAvailability, operator_availability, report_local_feature_gate},
    error::CliError,
    preview::target_namespace,
};

/// The operator each service would use, by the settings that pick it ([`OperatorKey`]), for the
/// services that request DB branching or split queues, or why its cluster has no usable one.
pub(super) type Operators = HashMap<OperatorKey, Result<OperatorApi<NoClientCert>, NoOperator>>;

/// Why a service has no operator to use, for the messages that say so. The license error itself
/// isn't kept: `mirrord operator status` shows it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NoOperator {
    Disabled,
    NotInstalled,
    LicenseInvalid,
}

impl std::fmt::Display for NoOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "`operator: false` is set",
            Self::NotInstalled => "none is installed in the cluster",
            Self::LicenseInvalid => {
                "its license can't be used, see `mirrord operator status` for why"
            }
        })
    }
}

/// Why a service's DB branching request can't be served.
#[derive(Debug, Error)]
pub(crate) enum Unservable {
    #[error("there is no usable mirrord operator ({0})")]
    NoOperator(NoOperator),
    #[error("no MirrordSplitConfig defines `dbBranches` for `{target}` in namespace `{namespace}`")]
    NoDefinitions { target: Target, namespace: String },
    #[error("the mirrord operator doesn't support {0}")]
    Unsupported(NewOperatorFeature),
}

impl Unservable {
    /// What else the user can do, besides turning the mode's `db_branching` off.
    fn hint(&self) -> &'static str {
        match self {
            Self::NoOperator(_) => "DB branching needs the mirrord operator.",
            Self::NoDefinitions { .. } => {
                "Or ask the MirrordSplitConfig owner to add `dbBranches` for the workload."
            }
            Self::Unsupported(_) => "Or upgrade the mirrord operator, or enable the feature in it.",
        }
    }

    /// The failure of a request from the mode's `db_branching` line, naming the mode.
    fn mode_error(self, service: &SubprocessCfg) -> UpCliError {
        UpCliError::ModeDbBranchesUnservable {
            service: service.service_name.clone(),
            mode: service.mode.clone(),
            hint: self.hint(),
            reason: Box::new(self),
        }
    }
}

/// A request from the mode's `db_branching` line fails the run. Any other one is dropped, saying
/// so, and the service runs against the source databases.
fn drop_or_fail(
    service: &mut SubprocessCfg,
    reason: Unservable,
    printer: &Printer,
) -> Result<(), UpCliError> {
    if service.db_branches_origin == RequestOrigin::ModeLine {
        return Err(reason.mode_error(service));
    }
    printer.note(
        Some(&service.service_name),
        &format!("{reason}, running against the source DB"),
    );
    drop_request(service, printer);
    Ok(())
}

/// Whether `service` defines inline branches with a local migrations `path`, which
/// [`check_db_branches`] reads when the service has a usable operator.
fn has_local_inline_migrations(service: &SubprocessCfg) -> bool {
    service
        .config
        .feature
        .db_branches
        .inline()
        .iter()
        .any(|entry| {
            entry
                .migrations()
                .and_then(SqlBranchMigrationsConfig::path)
                .is_some()
        })
}

/// Where `service`'s session resolves a relative migrations `path`: its `run.directory`, or the
/// directory `mirrord up` runs in, which is where this check runs too. A service with a
/// `pre_command` leaves relative ones to the session, since that command may create them.
fn migration_paths(service: &SubprocessCfg) -> MigrationPaths<'_> {
    if service.run.pre_command.is_empty().not() {
        return MigrationPaths::AbsoluteOnly;
    }
    service
        .run
        .directory
        .as_deref()
        .map_or(MigrationPaths::CurrentDirectory, MigrationPaths::RelativeTo)
}

/// Drops the service's DB branch request, saying so when it carried the service's own
/// `migrations`, which go with it.
fn drop_request(service: &mut SubprocessCfg, printer: &Printer) {
    if let Some(ignored) = drop_db_branches(&mut service.config.feature.db_branches) {
        printer.note(Some(&service.service_name), ignored);
    }
}

/// Drops a DB branch request, returning what to tell the user when it carried the service's own
/// `migrations`, which go with it. `mirrord up`, `mirrord preview up` and `mirrord preview sync`
/// drop requests their operator can't serve this way.
pub(crate) fn drop_db_branches(db_branches: &mut DatabaseBranchesConfig) -> Option<&'static str> {
    let had_migrations = db_branches
        .split_config_request()
        .and_then(SplitConfigRequest::migrations)
        .is_some();
    *db_branches = DatabaseBranchesConfig::default();
    had_migrations.then_some("`migrations` is ignored, the service gets no DB branches")
}

/// Looks up the operator of every service that requests DB branching, has inline branches with
/// local migrations to read, or splits queues, once per [`OperatorKey`]. An operator the config
/// requires (`operator: true`) but that can't be used stops the run with the error the session
/// would give.
pub(super) async fn usable_operators(services: &[SubprocessCfg]) -> Result<Operators, UpCliError> {
    let lookups = services
        .iter()
        .filter(|service| {
            service
                .config
                .feature
                .db_branches
                .split_config_request()
                .is_some()
                || has_local_inline_migrations(service)
                || service.queues_origin != RequestOrigin::Config
        })
        .unique_by(|service| operator_key(&service.config))
        .map(|service| async move {
            let operator =
                usable_operator(&service.config)
                    .await
                    .map_err(|error| UpCliError::DbBranches {
                        service: service.service_name.clone(),
                        error: Box::new(error),
                    })?;
            Ok((operator_key(&service.config), operator))
        });
    // `join_all` keeps the service order, so the failure reported is the first failing service's.
    join_all(lookups).await.into_iter().collect()
}

/// Stops the run when a mode's `queues` line can't be served: the service has no usable operator,
/// or one that splits none of its queue kinds. Without the line, the run goes on, saying so when
/// the operator splits none of them. With no operator at all it says nothing, as a session
/// wouldn't.
///
/// The queues are split from a wildcard over every broker, less those a Kafka branch takes over,
/// so an operator that splits one of the remaining brokers serves it.
pub(super) fn check_queue_splits(
    services: &[SubprocessCfg],
    operators: &Operators,
    printer: &Printer,
) -> Result<(), UpCliError> {
    for service in services {
        let Some(operator) = operators.get(&operator_key(&service.config)) else {
            continue;
        };
        let splits_queues = operator.as_ref().is_ok_and(|api| {
            let supported = api.operator().spec.supported_features();
            service
                .config
                .feature
                .split_queues
                .kinds()
                .into_iter()
                .filter_map(NewOperatorFeature::queue_splitting)
                .any(|feature| supported.contains(&feature))
        });
        match (service.queues_origin, operator) {
            (RequestOrigin::ModeLine, Err(reason)) => {
                return Err(UpCliError::ModeQueuesNoOperator {
                    service: service.service_name.clone(),
                    mode: service.mode.clone(),
                    reason: *reason,
                });
            }
            (RequestOrigin::ModeLine, Ok(_)) if splits_queues.not() => {
                return Err(UpCliError::ModeQueuesUnsupported {
                    service: service.service_name.clone(),
                    mode: service.mode.clone(),
                });
            }
            (RequestOrigin::Default, Ok(_)) if splits_queues.not() => {
                printer.note(
                    Some(&service.service_name),
                    "the mirrord operator doesn't split queues, running without queue splitting",
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// What a service is told when [`resolves_default_db_branches`] says no and its default DB
/// branching is dropped.
pub(crate) const DEFAULT_DB_BRANCHES_UNSUPPORTED: &str =
    "the mirrord operator doesn't support DB branching, running against the source DB";

/// Whether `operator` can resolve the `"*"` that `mirrord up`, `mirrord preview up` and `mirrord
/// preview sync` add to a service's DB branches by default.
///
/// The operator leaves the feature out when its branching is off, its license tier doesn't
/// include it, or it predates it. A `"*"` the user didn't ask for must not stop the service on
/// such an operator, so the callers drop it instead.
pub(crate) fn resolves_default_db_branches(operator: &OperatorApi<NoClientCert>) -> bool {
    operator
        .operator()
        .spec
        .supported_features()
        .contains(&NewOperatorFeature::DbBranchesFromSplitConfig)
}

/// Each DB branch the services of one run resolve to, with the copy mode every service asks it
/// for.
#[derive(Default)]
pub(crate) struct BranchCopyModes(BTreeMap<BranchKey, Vec<(Arc<str>, String)>>);

/// One DB branch: a branch name mixes in its target's namespace and carries the engine, and the
/// branch lives in its cluster, so one entry id in two namespaces, or with two engines, is two
/// branches.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct BranchKey {
    /// The API server URL, since two kube contexts can name one cluster.
    cluster: String,
    namespace: String,
    engine: &'static str,
    branch: String,
}

impl BranchCopyModes {
    /// Records the copy modes `service` asks for on `entries`, the branches its request resolved
    /// to in `namespace` of the cluster at `cluster`. An entry that leaves the mode to the operator
    /// isn't compared.
    pub(crate) fn add(
        &mut self,
        service: &Arc<str>,
        cluster: &str,
        namespace: &str,
        entries: &[DatabaseBranchConfig],
    ) {
        for entry in entries {
            let (Some(branch), Some(mode)) = (
                entry.base().and_then(|base| base.id.clone()),
                entry_copy_modes(entry),
            ) else {
                continue;
            };
            let engine = <&str>::from(DatabaseBranchEngine::from(entry));
            self.0
                .entry(BranchKey {
                    cluster: cluster.to_owned(),
                    namespace: namespace.to_owned(),
                    engine,
                    branch,
                })
                .or_default()
                .push((service.clone(), mode));
        }
    }

    /// The branches asked for with different copy modes.
    ///
    /// The first service to create the branch builds it with its mode, and the others fail when
    /// they attach to it, while the rest of the run's services may already be up. The callers know
    /// every request resolved from a `MirrordSplitConfig` before any service starts, so they stop
    /// on a conflict before any of them.
    pub(crate) fn conflicts(self) -> Vec<CopyModeConflict> {
        self.0
            .into_iter()
            .filter(|(_, requests)| requests.iter().map(|(_, mode)| mode).all_equal().not())
            .map(|(key, requests)| CopyModeConflict {
                branch: key.branch,
                requests,
            })
            .collect()
    }
}

/// A DB branch that services of one run ask for with different copy modes.
#[derive(Debug, Error)]
#[error(
    "DB branch `{branch}` is requested with different copy modes: {}",
    .requests.iter().map(|(service, modes)| format!("`{service}` {modes}")).join(", ")
)]
pub(crate) struct CopyModeConflict {
    pub(crate) branch: String,
    /// Each service asking for the branch, with the copy modes it asks for.
    pub(crate) requests: Vec<(Arc<str>, String)>,
}

/// Asks the operator what each service requesting DB branching gets, printing it, before any
/// service starts.
///
/// Services whose cluster has no usable operator (not installed, disabled, or with an expired
/// license) run without branching, unless the config insists on the operator (`operator: true`),
/// in which case the run stops with the error the session would give. So do services with the
/// default `"*"` whose operator can't resolve it, and services that get no entries back.
///
/// A request from the mode's `db_branching` line is never dropped: the user asked for branches,
/// so running against the source databases instead would be a surprise. No usable operator, one
/// that doesn't support the request, no entries, or a copy mode an entry doesn't allow stops the
/// run, naming the mode to change.
///
/// Services that define their branches inline (e.g. through `config_patch`) have nothing to look
/// up; their migrations `path`s are read when they have a usable operator (relative ones not
/// after a `pre_command`), and they are announced.
///
/// Returns the services that requested DB branching: those asking the operator, including those
/// that got no entries, and those with inline branches.
pub(super) async fn check_db_branches(
    services: &mut [SubprocessCfg],
    apis: &mut Operators,
    printer: &Printer,
) -> Result<Vec<Arc<str>>, UpCliError> {
    for service in services.iter_mut() {
        if service
            .config
            .feature
            .db_branches
            .split_config_request()
            .is_none()
        {
            continue;
        }
        let key = operator_key(&service.config);
        match apis.get(&key) {
            Some(Err(reason)) => drop_or_fail(service, Unservable::NoOperator(*reason), printer)?,
            // One the user set fails below, as it would in a session.
            Some(Ok(api))
                if service.db_branches_origin == RequestOrigin::Default
                    && resolves_default_db_branches(api).not() =>
            {
                printer.note(Some(&service.service_name), DEFAULT_DB_BRANCHES_UNSUPPORTED);
                drop_request(service, printer);
            }
            _ => {}
        }
    }

    // Inline entries (a `config_patch` can define them) look nothing up, so their migrations
    // `path` is read here, before any session starts, and not only when their session starts
    // (see `migration_paths` for a service with a `pre_command`). A session without a usable
    // operator runs without its inline branches, so it isn't held to them.
    let mut inline = Vec::new();
    for service in services
        .iter()
        .filter(|service| service.config.feature.db_branches.inline().is_empty().not())
    {
        if has_local_inline_migrations(service)
            && matches!(apis.get(&operator_key(&service.config)), Some(Ok(_)))
        {
            for entry in service.config.feature.db_branches.inline() {
                check_migrations_path(entry, migration_paths(service)).map_err(|error| {
                    UpCliError::DbBranches {
                        service: service.service_name.clone(),
                        error: Box::new(error.into()),
                    }
                })?;
            }
        }
        inline.push(service.service_name.clone());
    }
    // Every service still asking, with its request and the operator to ask: a required operator
    // that can't be used has failed the run above, and a missing optional one dropped the request.
    let requesting = services
        .iter_mut()
        .filter_map(|service| {
            let request = service
                .config
                .feature
                .db_branches
                .split_config_request()?
                .clone();
            let key = operator_key(&service.config);
            apis.get(&key)?.as_ref().ok()?;
            Some((service, request, key))
        })
        .collect::<Vec<_>>();
    let requested = requesting
        .iter()
        .map(|(service, ..)| service.service_name.clone())
        .collect::<Vec<_>>();
    for service in &requested {
        printer.note(Some(service), "requesting DB branching");
    }
    for service in &inline {
        printer.note(Some(service), "using its own DB branch definitions");
    }

    // The lookups are independent, so they run at once: the run waits about one round trip to
    // the operator instead of one per service. `join_all` keeps the results in service order, so
    // the failure reported below is still the first failing service's.
    let lookups = join_all(requesting.iter().map(|(service, request, key)| {
        let api = apis
            .get(key)
            .and_then(|operator| operator.as_ref().ok())
            .expect("requesting services have a usable operator");
        async move {
            let response = api
                .lookup_split_config_db_branches(&service.config, request)
                .await?;
            let resolved = entries_with_migrations(&response, &service.config)?;
            Ok::<_, OperatorApiError>((response, resolved))
        }
    }))
    .await;

    // Entry id -> the (cluster, namespace) pairs it resolved in, and the services in each. A
    // branch is named for its namespace and lives in its cluster, so each pair is one branch. The
    // cluster is the API server URL, since two kube contexts can name one cluster.
    let mut entry_namespaces: BTreeMap<String, BTreeMap<_, Vec<Arc<str>>>> = BTreeMap::new();
    let mut branch_modes = BranchCopyModes::default();
    for ((service, _, key), lookup) in requesting.into_iter().zip(lookups) {
        let (response, resolved) = match lookup {
            Ok(lookup) => lookup,
            Err(OperatorApiError::SplitConfigCopyModeNotAllowed(message))
                if service.db_branches_origin == RequestOrigin::ModeLine =>
            {
                return Err(UpCliError::ModeCopyModeNotAllowed {
                    service: service.service_name.clone(),
                    mode: service.mode.clone(),
                    message,
                });
            }
            Err(OperatorApiError::UnsupportedFeature {
                feature: NewOperatorFeature::DbBranchesSplitConfigCopyMode,
                ..
            }) if service.db_branches_origin == RequestOrigin::ModeLine => {
                return Err(UpCliError::ModeCopyModeUnsupported {
                    service: service.service_name.clone(),
                    mode: service.mode.clone(),
                });
            }
            Err(
                OperatorApiError::UnsupportedFeature { feature, .. }
                | OperatorApiError::FeatureDisabled { feature },
            ) if service.db_branches_origin == RequestOrigin::ModeLine => {
                return Err(Unservable::Unsupported(feature).mode_error(service));
            }
            Err(error) => {
                if service.db_branches_origin != RequestOrigin::Default
                    && let OperatorApiError::LocalFeatureNotLicensed { feature, .. } = &error
                {
                    // Lookups share a Kubernetes-only client. Only the refusal that stops the
                    // run needs credentials for reporting; no resource action follows it.
                    let api = apis
                        .remove(&key)
                        .and_then(Result::ok)
                        .expect("requesting services have a usable operator");
                    report_local_feature_gate(
                        api,
                        *feature,
                        &service.config,
                        &NullProgress,
                        &mut NullReporter::default(),
                    )
                    .await;
                }
                return Err(UpCliError::DbBranches {
                    service: service.service_name.clone(),
                    error: Box::new(error.into()),
                });
            }
        };

        let api = apis
            .get(&key)
            .and_then(|operator| operator.as_ref().ok())
            .expect("requesting services have a usable operator");
        let namespace = target_namespace(api, &service.config).to_owned();

        if response.entries.is_empty() {
            let target = service
                .config
                .target
                .path
                .clone()
                .unwrap_or(Target::Targetless);
            drop_or_fail(
                service,
                Unservable::NoDefinitions { target, namespace },
                printer,
            )?;
            continue;
        }

        // The session refuses an entry whose engine the operator has turned off, once the run
        // has started; checked here, a request nobody asked for is dropped instead.
        let supported = api.operator().spec.supported_features();
        let disabled = resolved
            .entries
            .iter()
            .filter_map(required_branching_feature)
            .find(|feature| supported.contains(feature).not());
        if let Some(feature) = disabled
            && service.db_branches_origin != RequestOrigin::Config
        {
            drop_or_fail(service, Unservable::Unsupported(feature), printer)?;
            continue;
        }

        // The session applies the answer to its config the same way. Applied to a copy here, it
        // rejects what the session would (an env override clashing with a branch's connection
        // variable, the service's own `migrations`), before any session starts. It runs after
        // the drop above, so the files of a dropped request's `migrations` are not read. Their
        // keys were checked in the lookup.
        apply_resolved_entries(
            &mut service.config.clone(),
            &response,
            &resolved,
            migration_paths(service),
        )
        .map_err(|error| UpCliError::DbBranches {
            service: service.service_name.clone(),
            error: Box::new(error.into()),
        })?;

        let cluster = api.cluster_url();
        branch_modes.add(
            &service.service_name,
            cluster,
            &namespace,
            &resolved.entries,
        );
        for entry in &response.entries {
            entry_namespaces
                .entry(entry.id.clone())
                .or_default()
                .entry((cluster.to_owned(), namespace.clone()))
                .or_default()
                .push(service.service_name.clone());
        }
    }

    if let Some(conflict) = branch_modes.conflicts().into_iter().next() {
        return Err(UpCliError::BranchCopyModeConflict(conflict));
    }

    for (entry, namespaces) in entry_namespaces {
        if namespaces.len() < 2 {
            continue;
        }
        // The cluster only tells the pairs apart when they span more than one.
        let several_clusters = namespaces
            .keys()
            .map(|(cluster, _)| cluster)
            .collect::<BTreeSet<_>>()
            .len()
            > 1;
        let services_by_namespace = namespaces
            .iter()
            .map(|((cluster, namespace), services)| {
                if several_clusters {
                    format!(
                        "{} in `{namespace}` of cluster `{cluster}`",
                        services.join(", ")
                    )
                } else {
                    format!("{} in `{namespace}`", services.join(", "))
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        printer.note(
            None,
            &format!(
                "DB branch `{entry}` is requested from more than one namespace \
                 ({services_by_namespace}); each namespace gets its own branch, so those \
                 branches are not shared"
            ),
        );
    }

    Ok(requested.into_iter().chain(inline).collect())
}

/// The settings that decide which operator a session finds and whether it has to use it, so
/// services that agree on them share one [`usable_operator`] answer.
pub(super) type OperatorKey = (Option<String>, Option<String>, Option<bool>, Option<bool>);

fn operator_key(config: &LayerConfig) -> OperatorKey {
    (
        config.kubeconfig.clone(),
        config.kube_context.clone(),
        config.accept_invalid_certificates,
        config.operator,
    )
}

/// The operator a session with `config` would use, or why there is none, decided as the session
/// decides it ([`operator_availability`]). So a service only requests branching when its session
/// will be able to, and an operator the config requires but can't be used fails here, before any
/// session starts, with the session's error.
async fn usable_operator(
    config: &LayerConfig,
) -> Result<Result<OperatorApi<NoClientCert>, NoOperator>, CliError> {
    let required = config.operator == Some(true);
    match operator_availability(
        config,
        &mut NullReporter::default(),
        &NullProgress,
        &NullProgress,
    )
    .await?
    {
        OperatorAvailability::Usable(api) => Ok(Ok(*api)),
        OperatorAvailability::NotInstalled if required => Err(CliError::OperatorNotInstalled),
        OperatorAvailability::LicenseInvalid(error) if required => Err(error.into()),
        OperatorAvailability::Disabled => Ok(Err(NoOperator::Disabled)),
        OperatorAvailability::NotInstalled => Ok(Err(NoOperator::NotInstalled)),
        OperatorAvailability::LicenseInvalid(_) => Ok(Err(NoOperator::LicenseInvalid)),
    }
}
