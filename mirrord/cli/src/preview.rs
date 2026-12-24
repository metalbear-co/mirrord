//! Handlers for `mirrord preview` commands.
//!
//! The CLI is responsible for creating `PreviewSession` resources and watching their status —
//! all actual work (pod creation, agent spawning, traffic routing) is done by the operator.
//! The `start` command creates a CR and watches for the status to reach `Ready`, the `status`
//! command lists existing sessions, and the `stop` command deletes them. The `wake` command (see
//! [`wake`]) asks the operator to wake idle sessions and waits until they are ready.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    ops::Not,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use base64::prelude::*;
use futures::{StreamExt, future::join_all};
use glob::Pattern;
use itertools::Itertools;
use k8s_openapi::{
    ByteString,
    jiff::{SignedDuration, Timestamp},
};
use kube::{
    Api, Client, Resource, ResourceExt,
    api::{DeleteParams, ListParams, ObjectMeta, PostParams},
    runtime::{
        wait::{await_condition, delete},
        watcher::{self, Event, watcher},
    },
};
use mirrord_analytics::{
    AnalyticsReporter, ExecutionKind,
    preview::{PreviewEvent, PreviewEventKind},
};
use mirrord_config::{
    LayerConfig,
    config::{ConfigContext, ConfigError, EnvKey},
    feature::{
        database_branches::DatabaseBranchConfig,
        network::incoming::{
            IncomingMode,
            http_filter::{HttpFilterConfig, session_key_header_filter},
            tls_delivery::{LocalTlsDelivery, TlsClientCertSource, TlsDeliveryProtocol},
        },
        preview::{ConfigMount, ConfigMountType, PreviewHelmConfig},
        split_queues::{QueueKind, QueueMode, SplitQueuesConfig},
    },
    target::{Target, TargetDisplay, label::LabelTarget},
};
use mirrord_kube::api::runtime::RuntimeDataProvider;
use mirrord_operator::{
    client::{
        MaybeClientCert, NoClientCert, OperatorApi, active_operator_login,
        check_targetless_db_branches, connect_params::BranchDbNames, error::OperatorApiError,
        split_config_branches::entries_from_response, temporal_mirror_warning,
    },
    crd::{
        MirrordOperatorCrd, MirrordOperatorSpec, NewOperatorFeature, TARGET_NAMESPACE_ANNOTATION,
        TargetCrd,
        preview::{
            PreviewAutoscaleConfig, PreviewAutoscalingStatus, PreviewCronJobConfig,
            PreviewDbBranchingConfig, PreviewEnvVarsConfig, PreviewIdleConfig,
            PreviewIncomingConfig, PreviewLabelFilter, PreviewPodLogs, PreviewQueueSplittingConfig,
            PreviewSecretMountFile, PreviewSession, PreviewSessionPhase, PreviewSessionSpec,
            PreviewSyncStatus, PreviewTlsClientAuth, PreviewTlsClientAuthFromTarget,
            PreviewTlsDelivery,
            view::{PreviewEnv, PreviewMessageKind},
        },
        session::{KubeResourceTarget, PodSetTarget, SessionTarget},
    },
    types::OPERATOR_OWNERSHIP_LABEL,
};
use mirrord_progress::{Progress, ProgressTracker};
use mirrord_up::{PreviewRun, SyncEntry};
use prettytable::{Table, row};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;
use tracing::Level;

use crate::{
    config::{
        ManifestSourceArgs, PreviewArgs, PreviewCommand, PreviewCommonArgs, PreviewDiffArgs,
        PreviewLogsArgs, PreviewStartArgs, PreviewStatusArgs, PreviewStopArgs, PreviewSyncArgs,
    },
    connection::report_local_feature_gate,
    data::UserData,
    error::{CliError, CliResult, format_preview_logs},
};

mod multicluster;
pub(crate) mod resources;
mod sync;
mod up;
mod wake;

/// Handle commands related to preview environments: `mirrord preview ...`
#[mirrord_macros::boxed_future]
pub(crate) async fn preview_command(
    args: PreviewArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    let PreviewArgs { common, command } = args;

    match command {
        PreviewCommand::Start(start_args) => {
            preview_start(&common, start_args, watch, user_data).await
        }
        PreviewCommand::Up(up_args) => {
            up::preview_up(&common, up_args, PreviewRun::Up, false, watch, user_data).await
        }
        PreviewCommand::Sync(PreviewSyncArgs {
            up: up_args,
            watch: watch_files,
        }) => {
            up::preview_up(
                &common,
                up_args,
                PreviewRun::Sync,
                watch_files,
                watch,
                user_data,
            )
            .await
        }
        PreviewCommand::Status(status_args) => {
            preview_status(&common, status_args, watch, user_data).await
        }
        PreviewCommand::Stop(stop_args) => {
            preview_stop(&common, stop_args, StopMode::Stop, watch, user_data).await
        }
        PreviewCommand::Down => up::preview_down(&common, watch, user_data).await,
        PreviewCommand::Wake(wake_args) => {
            wake::preview_wake(&common, wake_args, watch, user_data).await
        }
        PreviewCommand::Logs(logs_args) => preview_logs(&common, logs_args, watch, user_data).await,
        PreviewCommand::Diff(diff_args) => preview_diff(&common, diff_args, watch, user_data).await,
    }
}

/// Label key used to store the preview session's label-safe environment key on the CR.
///
/// New sessions store [`EnvKey::to_hashed_label_value`] here. Sessions created by older CLIs
/// stored the raw key, so lookups use a set selector that matches either representation when the
/// raw key itself is a valid Kubernetes label value.
pub const PREVIEW_SESSION_KEY_LABEL: &str = "preview.mirrord.metalbear.co/key";

/// Handle `mirrord preview start` command.
///
/// Creates a new preview environment or updates an existing one by creating
/// a `PreviewSession` resource that the operator will reconcile, then watches
/// the status until `Ready` or failure.
#[tracing::instrument(level = Level::TRACE, ret, skip_all)]
async fn preview_start(
    common: &PreviewCommonArgs,
    args: PreviewStartArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    let mut progress = ProgressTracker::from_env("mirrord preview start");

    let mut layer_config =
        load_preview_config(args.as_env_vars(common), false, &mut progress).await?;

    // Read before contacting the cluster, so a broken manifest fails without side effects.
    let sources = manifest_sources(args.manifests, &mut layer_config);
    let supplied_objects = if sources.paths.is_empty() {
        None
    } else {
        Some(load_manifests(&sources.paths, &progress)?)
    };

    let mut analytics = AnalyticsReporter::only_error(
        layer_config.telemetry,
        ExecutionKind::Preview,
        watch,
        user_data.machine_id(),
        Some(layer_config.key.as_str().to_owned()),
    );

    let (operator_api, api) =
        create_preview_api(&layer_config, false, &[], &progress, &mut analytics).await?;

    let (summary, _) = PreparedPreview::prepare(
        layer_config,
        operator_api,
        api,
        &sources,
        supplied_objects,
        false,
        None,
        None,
        &progress,
        analytics,
    )
    .await?
    .start(false, &mut progress)
    .await?;

    progress.success(Some("preview environment created successfully"));
    summary.report(&progress);
    summary.report_scaling(&progress, "`feature.preview.autoscale` in mirrord.json");

    Ok(())
}

/// What [`PreparedPreview::start`] reports about the preview session it created.
struct PreviewSummary {
    key: String,
    namespace: String,
    session_name: String,
    preview_url_host: Option<String>,
    global_url_host: Option<String>,
    /// The session started idle, its pods boot on first traffic.
    idle: bool,
    /// The session's target, as the user named it.
    target: String,
    /// How the operator resolved the session's scaling, `None` while an older operator doesn't
    /// report it or the session runs no preview pods.
    autoscaling: Option<PreviewAutoscalingStatus>,
    /// Whether the session asked to copy the target's autoscaler.
    autoscale_requested: bool,
    /// The pod count of a session that runs a fixed number of pods.
    fixed_replicas: i32,
}

impl PreviewSummary {
    /// Reports how the session's pods scale: the bounds of the preview's own autoscaler, or, for
    /// a target that autoscales while the preview runs a fixed number of pods, how to make the
    /// preview follow it. `autoscale_option` names the option to set in the config file the
    /// session was started from.
    fn report_scaling(&self, progress: &ProgressTracker, autoscale_option: &str) {
        let Some(autoscaling) = &self.autoscaling else {
            return;
        };

        let pods = match self.fixed_replicas {
            1 => "1 pod".to_owned(),
            replicas => format!("{replicas} pods"),
        };
        match (autoscaling.preview, autoscaling.target) {
            (Some(preview), _) => progress
                .subtask(&format!(
                    "autoscale {}-{}",
                    preview.min_replicas, preview.max_replicas
                ))
                .success(None),
            (None, Some(target)) => progress.info(&format!(
                "{} autoscales in the cluster ({target}). Its preview runs {pods}. To match, set \
                 {autoscale_option}.",
                self.target
            )),
            (None, None) if self.autoscale_requested => progress.info(&format!(
                "{} has no autoscaler in the cluster. Its preview runs {pods}.",
                self.target
            )),
            (None, None) => {}
        }
    }

    /// Reports the session's key, namespace, name and preview URL(s) on `progress`, one task each.
    fn report(&self, progress: &ProgressTracker) {
        // These lines are parsed by the github action to generate its outputs, so please update
        // it as well if you're gonna change them. We're doing this weird .subtask().success()
        // stuff because otherwise it messes up the ordering or looks weird in some other way :'(
        progress
            .subtask(&format!("key: {}", self.key))
            .success(None);
        progress
            .subtask(&format!("namespace: {}", self.namespace))
            .success(None);
        progress
            .subtask(&format!("session: {}", self.session_name))
            .success(None);

        if let Some(preview_host) = &self.preview_url_host {
            progress
                .subtask(&format!("preview URL: https://{preview_host}"))
                .success(None);
        }

        if let Some(global_host) = &self.global_url_host {
            progress
                .subtask(&format!("global URL: https://{global_host}"))
                .success(None);
        }
    }
}

/// A preview session checked against the operator and the cluster, but not created yet: nothing
/// in the cluster has changed, so a preview running under the same key and target is untouched.
///
/// Split from [`PreparedPreview::start`] so that `mirrord preview up` and `mirrord preview sync`
/// can check every service's session before they replace any, and one invalid service doesn't
/// leave the others replaced.
struct PreparedPreview {
    layer_config: LayerConfig,
    operator_api: OperatorApi<NoClientCert>,
    api: Api<PreviewSession>,
    /// Retained through startup so refusals during branch preparation can also be reported.
    analytics: AnalyticsReporter,
    /// The "preparing preview session" task, which [`PreparedPreview::start`] finishes once the
    /// session resource is created.
    subtask: ProgressTracker,
    config_target: Target,
    /// The image of the target's container, when the operator reports it, which decides whether
    /// a sync session without an image of its own is reused.
    target_image: Option<String>,
    /// Sent to the operator once the session exists, see [`resolve_secret_mounts`].
    secret_values: BTreeMap<String, ByteString>,
    /// The session's spec, but for what [`PreparedPreview::start`] fills in: `db_branching`,
    /// from the branches it prepares, and `share_host`, from the session it replaces.
    spec: PreviewSessionSpec,
    /// The code sync of a session with `sync`.
    sync: Option<PreparedSync>,
}

/// The code sync of a session with `sync`, which [`PreparedPreview::start`] runs while it waits
/// for the session to be ready.
struct PreparedSync {
    /// The service's `sync` entries, in the order of `spec.sync`.
    entries: Vec<SyncEntry>,

    /// What tells the CLI that the preview pod is done with a sync.
    handled_by: sync::HandledBy,

    /// The client of the sync websocket, with the user's certificate if the user has one.
    api: OperatorApi<MaybeClientCert>,
}

/// Drops what only a preview pod could use from the config and flags of a preview without a
/// target: every setting `verify_for_targetless_preview` reports as ignored, so the CR never
/// carries what the user was just told is ignored. Done before the feature check and the file
/// reads of `prepare`, so an unused queue split is not held against the operator and an unused
/// mount or env file is never opened. `auto_queue_splitting` is `mirrord up` asking the operator
/// to split queues by default; with no pod to consume them it goes off too, otherwise the
/// operator would set up splits for a session that never reads a message.
fn drop_pod_settings(layer_config: &mut LayerConfig, auto_queue_splitting: &mut bool) {
    layer_config.feature.env = Default::default();
    layer_config.feature.split_queues = Default::default();
    layer_config.feature.kafka_branch = false;
    layer_config.feature.preview.image = None;
    layer_config.feature.preview.replicas = PreviewSessionSpec::default_replicas();
    layer_config.feature.preview.autoscale = None;
    layer_config.feature.preview.labels = Default::default();
    layer_config.feature.preview.secret_mounts.clear();
    layer_config.feature.preview.config_mounts.clear();
    *auto_queue_splitting = false;
}

impl PreparedPreview {
    /// Runs every check `mirrord preview start` can run before it changes anything in the
    /// cluster, against the operator and API from [`create_preview_api`].
    ///
    /// `supplied_objects` are the manifests read from `sources.paths`, the chart in
    /// `sources.chart` is rendered here. With `auto_queue_splitting`, `feature.split_queues` are
    /// defaults the operator drops what it can't serve of, so they aren't checked against its
    /// features. A session with `sync` needs no `feature.preview.image`, because without
    /// one it runs the target's image. `up_service` is the `mirrord preview up` service this
    /// config belongs to, which names the placeholder target of a preview without a target (see
    /// [`targetless_session_target`]).
    #[allow(
        clippy::too_many_arguments,
        reason = "The prepared session owns its reporter so branch refusals during startup can be attributed."
    )]
    async fn prepare(
        mut layer_config: LayerConfig,
        operator_api: OperatorApi<NoClientCert>,
        api: Api<PreviewSession>,
        sources: &ManifestSources,
        mut supplied_objects: Option<Vec<resources::SuppliedObject>>,
        mut auto_queue_splitting: bool,
        sync: Option<sync::ServiceSync>,
        up_service: Option<&str>,
        progress: &ProgressTracker,
        mut analytics: AnalyticsReporter,
    ) -> CliResult<Self> {
        // A preview without a target is its branch databases: the operator provisions them and
        // keeps them for the preview's TTL, and runs no pod. So the target may only be left out
        // when there are branches for the operator to provision, and nothing that needs a pod
        // can come along.
        let config_target = layer_config
            .target
            .path
            .clone()
            .unwrap_or(Target::Targetless);
        let targetless = matches!(config_target, Target::Targetless);
        if targetless {
            // Branches cannot stand in for the pod `mirrord preview sync` runs the code in, so it is
            // refused before the checks that suggest adding them.
            if sync.is_some() {
                return Err(CliError::UnsupportedTargetConfig(
                    "`mirrord preview sync` needs a target workload to run the synced code in; \
                     set a `target`"
                        .to_owned(),
                ));
            }
            if layer_config
                .feature
                .db_branches
                .split_config_request()
                .is_some()
            {
                return Err(CliError::UnsupportedTargetConfig(
                    "`feature.db_branches` as `\"*\"` or a list of ids is looked up in the target \
                     workload's `MirrordSplitConfig`, so it needs a target; define the branches \
                     inline or set a `target`"
                        .to_owned(),
                ));
            }
            if !layer_config
                .feature
                .db_branches
                .any_provisioned_by_operator()
            {
                return Err(CliError::PreviewTargetOrDbBranchesRequired);
            }
            if !sources.is_empty() {
                return Err(manifests_need_a_target());
            }
            // Run here, not with the general config check: that one also loads the config for
            // `preview stop` and friends, where a missing `-t` is not a preview without a target.
            let mut context = ConfigContext::default();
            let verified = layer_config.verify_for_targetless_preview(&mut context);
            for warning in context.into_warnings() {
                progress.warning(&warning);
            }
            verified?;
            drop_pod_settings(&mut layer_config, &mut auto_queue_splitting);
        }

        let is_cronjob_target = matches!(layer_config.target.path, Some(Target::CronJob(_)));
        let feature_support = async {
            operator_api.check_feature_support(&layer_config, auto_queue_splitting)?;

            // A preview session carries only entries with a filter of their own, so an entry that
            // leaves the filter to the `MirrordSplitConfig` would be dropped and its queue left
            // unrequested. Refuse here, before the existing session with the same key is replaced.
            if layer_config
                .feature
                .split_queues
                .uses_split_config_filters()
            {
                let queue_ids = layer_config
                    .feature
                    .split_queues
                    .splits()
                    .iter()
                    .filter(|split| !split.has_filter())
                    .map(|split| format!("`{}`", split.queue_id))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(CliError::UnsupportedTargetConfig(format!(
                    "preview environments do not take the queue filter from the MirrordSplitConfig \
                     yet; set `message_filter`, `filter` or `jq_filter` on the `split_queues` \
                     entries {queue_ids}"
                )));
            }

            refuse_under_login(&operator_api, &layer_config, sources)?;

            if !sources.is_empty() {
                require_spec_resources_support(&operator_api.operator().spec)?;
            }
            // The chart renders under the target's namespace, which the kube client resolves when the
            // config leaves it out, so this waits for the connection. Rendering still touches nothing
            // in the cluster.
            if let Some(chart) = &sources.chart {
                let rendered = render_chart(
                    chart,
                    &layer_config,
                    target_namespace(&operator_api, &layer_config),
                    progress,
                )
                .await?;
                supplied_objects.get_or_insert_default().extend(rendered);
            }

            if is_cronjob_target {
                operator_api
                    .operator()
                    .spec
                    .require_feature(NewOperatorFeature::PreviewCronJobTarget)?;
            }

            if let Some(sync) = &sync {
                check_sync(sync, &operator_api.operator().spec)?;
            }

            // An older operator's CRD would drop `spec.autoscale` and run a fixed number of
            // pods without a word, so refuse before the running preview is replaced.
            if layer_config.feature.preview.autoscale_range().is_some() {
                operator_api
                    .operator()
                    .spec
                    .require_feature(NewOperatorFeature::PreviewAutoscale)?;
            }

            if let Some(Target::Label(label_target)) = &layer_config.target.path {
                operator_api
                    .operator()
                    .spec
                    .require_feature(NewOperatorFeature::PreviewLabelTarget)?;

                // Branch preparation reads a single workload out of the target and a label selector
                // names none, so it would fail later. Refuse here, before the existing session with the
                // same key is replaced, so a bad config never tears down a running preview.
                if !layer_config.feature.db_branches.is_empty() {
                    return Err(CliError::UnsupportedTargetConfig(format!(
                        "database branching does not support label target `{label_target}`; remove \
                     `feature.db_branches` or target a single workload"
                    )));
                }
            }
            // A `"*"` / ids request needs the operator's lookup. Refuse here too, before the existing
            // session with the same key is replaced, so an older operator never tears down a running
            // preview and then fails to start its replacement.
            if layer_config
                .feature
                .db_branches
                .split_config_request()
                .is_some()
            {
                operator_api
                    .operator()
                    .spec
                    .require_feature(NewOperatorFeature::DbBranchesFromSplitConfig)?;
            }
            // Same reason: a branch that needs the target pod, or an operator without targetless
            // branching, must fail before `start` replaces anything. `mirrord up` prepares every
            // service and then starts them all, so a refusal in `start` would come after a targeted
            // service already replaced its preview.
            if targetless {
                check_targetless_db_branches(
                    &operator_api.operator().spec,
                    &layer_config.feature.db_branches,
                )?;
            }
            check_preview_branches(&operator_api, &layer_config, up_service.is_none()).await?;

            Ok::<(), CliError>(())
        };
        if let Err(error) = feature_support.await {
            if let CliError::LocalPaidFeatureRequiresPlan { feature, .. } = &error {
                report_local_feature_gate(
                    operator_api,
                    *feature,
                    &layer_config,
                    progress,
                    &mut analytics,
                )
                .await;
            }
            return Err(error);
        }

        let mut subtask = progress.subtask("preparing preview session");

        // Owned, like the target above: `PreparedPreview` keeps them for `start`. With no pod to
        // run there is no image to run it from. An empty image, such as from `-i ""`, counts as
        // no image.
        let image = match layer_config
            .feature
            .preview
            .image
            .clone()
            .filter(|image| image.is_empty().not())
        {
            Some(image) => image,
            None if targetless || sync.is_some() => String::new(),
            None => {
                subtask.failure(None);
                return Err(CliError::PreviewImageRequired);
            }
        };

        // Reject unsupported or invalid delivery before replacing a running preview.
        let mut secret_values = BTreeMap::new();
        // A CronJob preview has no long-running pod to steal traffic to, so incoming is never
        // sent (the config check already warned when the user configured it). The `cronjob`
        // block travels only for cronjob targets, so the CR stays identical to what older CLIs
        // send for every other kind.
        let (incoming, cronjob) = if is_cronjob_target {
            (
                None,
                Some(PreviewCronJobConfig {
                    schedule: layer_config.feature.preview.cronjob.schedule.clone(),
                    // Only the opt-out travels: the CR stays identical to what older CLIs send
                    // for the default, and `None` means "trigger" on the operator side.
                    trigger_on_start: (!layer_config.feature.preview.cronjob.trigger_on_start)
                        .then_some(false),
                }),
            )
        } else if targetless {
            (None, None)
        } else {
            let mut incoming = preview_incoming(&layer_config, operator_api.operator());

            if let Some(incoming) = incoming.as_mut() {
                let tls_config = layer_config
                    .feature
                    .network
                    .incoming
                    .tls_delivery
                    .as_ref()
                    .or(layer_config
                        .feature
                        .network
                        .incoming
                        .https_delivery
                        .as_ref());
                let (tls_delivery, warnings) = match resolve_tls_delivery(
                    tls_config,
                    &mut secret_values,
                    &operator_api.operator().spec,
                ) {
                    Ok(delivery) => delivery,
                    Err(error) => {
                        if let CliError::LocalPaidFeatureRequiresPlan { feature, .. } = &error {
                            report_local_feature_gate(
                                operator_api,
                                *feature,
                                &layer_config,
                                progress,
                                &mut analytics,
                            )
                            .await;
                        }
                        return Err(error);
                    }
                };
                for warning in warnings {
                    subtask.warning(&warning);
                }
                incoming.tls_delivery = tls_delivery;
            }

            (incoming, None)
        };

        let (session_target, target_image) = if targetless {
            (targetless_session_target(up_service), None)
        } else {
            resolve_config_target(
                &config_target,
                operator_api.client(),
                layer_config.target.namespace.as_deref(),
            )
            .await
            .inspect_err(|_| subtask.failure(None))?
        };

        // Planned before an existing session is replaced. `plan` dry-runs the manifests and rejects
        // a template that would widen the preview's access, so either failure leaves the running
        // preview alone.
        if let Some(objects) = supplied_objects.as_mut() {
            resources::resolve_workload_refs(
                operator_api.client(),
                objects,
                resources_target(&session_target).inspect_err(|_| subtask.failure(None))?,
                target_namespace(&operator_api, &layer_config),
            )
            .await
            .inspect_err(|_| subtask.failure(None))?;
        }
        let resource_plan = match &supplied_objects {
            Some(objects) => {
                let plan = resources::plan(
                    operator_api.client(),
                    objects,
                    sources.label(),
                    resources_target(&session_target)?,
                    target_namespace(&operator_api, &layer_config),
                )
                .await
                .inspect_err(|_| subtask.failure(None))?;
                for message in resources::summary(&plan) {
                    subtask.info(&message);
                }
                if let Some(hint) = release_name_hint(&plan, sources, &layer_config) {
                    subtask.warning(&hint);
                }
                for note in &plan.notes {
                    subtask.warning(note);
                }
                Some(plan)
            }
            None => None,
        };
        let spec_resources = resource_plan
            .as_ref()
            .map(|plan| plan.spec_resources(&mut secret_values))
            .transpose()?
            .flatten();

        // The files these name are read here, so one that is missing or unreadable fails before
        // an existing session is replaced.
        //
        // Secret mounts never travel on the CR. Their contents are sent to the operator (which
        // creates the backing Secret, naming it after the session) once the session exists; the
        // spec carries only where each key mounts. The TLS client certificate for stolen traffic
        // rides in the same Secret.
        let secret_mounts = resolve_secret_mounts(
            std::mem::take(&mut layer_config.feature.preview.secret_mounts),
            &mut secret_values,
        )?;
        let env =
            PreviewEnvVarsConfig::from_config(&layer_config.feature.env).map_err(|error| {
                CliError::EnvFileAccessError(
                    layer_config
                        .feature
                        .env
                        .env_file
                        .clone()
                        .unwrap_or_default(),
                    error,
                )
            })?;
        let config_mounts = std::mem::take(&mut layer_config.feature.preview.config_mounts)
            .into_iter()
            .map(|m| m.resolve().map(Into::into))
            .collect::<Result<Vec<_>, _>>()?;

        let idle_config = &layer_config.feature.preview.idle;
        let idle = idle_config.is_enabled().then_some(PreviewIdleConfig {
            start_idle: idle_config.start_idle,
            sleep_after_secs: idle_config.sleep_after_secs,
            wake_timeout_secs: idle_config.wake_timeout_secs,
        });

        // Preview start never opens an operator websocket, so `QueueSplitProgress` never runs.
        // The config already names the Temporal queues it asked to mirror (including `*` from
        // `mirrord up`), so warn from that before the session is created.
        for id in temporal_mirror_requested(&layer_config.feature.split_queues) {
            subtask.warning(&temporal_mirror_warning(&id));
        }

        let (sync_entries, sync_config) = sync.map(|sync| (sync.entries, sync.config)).unzip();
        let handled_by = match sync_config.as_ref().and_then(|config| config.run.as_ref()) {
            Some(_) => sync::HandledBy::Supervisor,
            None => sync::HandledBy::Volume,
        };
        let spec = PreviewSessionSpec {
            image,
            key: layer_config.key.as_str().to_owned(),
            target: session_target,
            ttl_secs: layer_config.feature.preview.resolved_ttl_secs(),
            replicas: layer_config.feature.preview.replicas,
            // Whether a target without an autoscaler is tolerated is decided by the caller:
            // `mirrord preview up` tolerates it for an `autoscale` that comes from `common`.
            autoscale: layer_config.feature.preview.autoscale_range().map(|range| {
                PreviewAutoscaleConfig {
                    min_replicas: range.min,
                    max_replicas: range.max,
                    target_autoscaler_optional: None,
                }
            }),
            incoming,
            queue_splitting: PreviewQueueSplittingConfig::from_config(
                &layer_config.feature.split_queues,
                layer_config.feature.kafka_branch,
            ),
            db_branching: None,
            env,
            labels: PreviewLabelFilter::from_config(&layer_config.feature.preview.labels),
            config_mounts,
            secret_mounts,
            idle,
            cronjob,
            spec_resources,
            share_host: None,
            auto_queue_splitting,
            sync: sync_config,
            // The operator's preview session route writes the creator; a body never names one.
            owner: None,
        };

        // The sync websocket claims a developer seat, as a target connection does, so the
        // operator needs the user's certificate on it. A user without a certificate gets a
        // client without one, and the operator's sync route then refuses the sync. A session
        // without `sync` opens no websocket, so it doesn't get the certificate.
        let sync = match sync_entries {
            None => None,
            Some(entries) => Some(PreparedSync {
                entries,
                handled_by,
                api: operator_api
                    .clone()
                    .with_client_certificate(&mut analytics, progress, &layer_config)
                    .await,
            }),
        };

        Ok(Self {
            layer_config,
            operator_api,
            api,
            analytics,
            subtask,
            config_target,
            target_image,
            secret_values,
            spec,
            sync,
        })
    }

    /// Creates the session, replacing the preview under the same key and target, and waits for
    /// it to be ready. A session with `sync` and no image of its own reuses the live session under
    /// the same key and target when its spec is the same (see [`reusable_session`]). Once a
    /// session with `sync` is ready, its sync has pushed the local code, and the preview pod is
    /// done with that push. With `watch_files`, also returns the sync's task, which
    /// keeps pushing the changes; without it, the sync stops once the session is ready.
    async fn start(
        self,
        watch_files: bool,
        progress: &mut ProgressTracker,
    ) -> CliResult<(PreviewSummary, Option<SyncTask>)> {
        let Self {
            mut layer_config,
            operator_api,
            api,
            mut analytics,
            mut subtask,
            config_target,
            target_image,
            secret_values,
            mut spec,
            sync,
        } = self;

        // Read before `spec` goes to the operator.
        let autoscale_requested = spec.autoscale.is_some();
        let fixed_replicas = spec.replicas;

        // Label targets with branches were rejected in `prepare`, so an empty config is the only
        // way a label target gets here and it skips branch preparation entirely. The branches are
        // prepared before an existing preview under the same key is replaced: a lookup or
        // creation that fails must not have taken the running preview down first, and branches
        // are keyed by the session key, so the replacement attaches to the same ones.
        //
        // `prepare` refused the branches the operator can't carry in a preview, but a
        // `MirrordSplitConfig` can gain one before the request resolves here, so the resolved
        // branches are checked again rather than left for the operator's CRD to drop.
        let branch_db_names = if layer_config.feature.db_branches.is_empty() {
            BranchDbNames::default()
        } else {
            let prepared = operator_api
                .prepare_branch_dbs(&mut layer_config, None, &*progress)
                .await
                .and_then(|names| {
                    require_preview_branch_features(
                        &operator_api.operator().spec,
                        layer_config.feature.db_branches.inline(),
                    )?;
                    Ok(names)
                });
            match prepared {
                Ok(names) => names,
                Err(error) => {
                    if let OperatorApiError::LocalFeatureNotLicensed { feature, .. } = &error {
                        report_local_feature_gate(
                            operator_api,
                            *feature,
                            &layer_config,
                            &*progress,
                            &mut analytics,
                        )
                        .await;
                    }
                    return Err(error.into());
                }
            }
        };

        // Check for an existing session with the same key+target.
        let key = layer_config.key.as_str();
        let existing_sessions = KeyMatcher::Simple(key)
            .list_matching_sessions(&api)
            .await
            .inspect_err(|_| subtask.failure(None))?;

        let mut replaced_sessions = existing_sessions
            .into_iter()
            .filter(|session| session.spec.target == spec.target)
            .collect::<Vec<_>>();

        // Same key and target means the same preview, so the new session asks the operator for the
        // host the old one was shared on: links posted in a PR or Slack keep working after a new
        // image. The operator decides whether it can honour the request.
        //
        // The newest session is the one the link currently points at, so it is asked first. A
        // session replaced before the operator stamped its status (two pushes in quick succession)
        // still carries the host it asked for on its spec, so that is the fallback.
        replaced_sessions.sort_by(|a, b| {
            b.metadata
                .creation_timestamp
                .cmp(&a.metadata.creation_timestamp)
        });
        let share_host = replaced_sessions.iter().find_map(|session| {
            session
                .status
                .as_ref()
                .and_then(|status| status.share_host.clone())
                .or_else(|| session.spec.share_host.clone())
        });

        // The namespace the session (and therefore the preview pod) lands in.
        let session_namespace = preview_namespace(&operator_api, &layer_config);

        spec.db_branching = PreviewDbBranchingConfig::from_db_names(branch_db_names);

        // Only a sync session without an image of its own is reused. A session with an image is
        // replaced, so that a rerun with the same tag pulls the image again, and a session
        // without `sync` is always replaced.
        let now = Timestamp::now();
        let reused = if sync.is_some() && spec.image.is_empty() {
            reusable_session(
                &replaced_sessions,
                &spec,
                target_image.as_deref(),
                secret_values.is_empty().not(),
                now,
            )
            .cloned()
        } else {
            None
        };

        let created = reused.is_none();
        let session = match reused {
            Some(session) => {
                let remaining = session
                    .status
                    .as_ref()
                    .and_then(|status| status.expires_at.as_ref())
                    .and_then(|expires_at| {
                        Duration::try_from(expires_at.0.duration_since(now)).ok()
                    })
                    .map(|left| humantime::format_duration(Duration::from_secs(left.as_secs())));
                let ttl = match remaining {
                    _ if session.spec.has_infinite_ttl() => "no TTL".to_owned(),
                    Some(remaining) => format!("{remaining} of its TTL left"),
                    None => "its TTL not started yet".to_owned(),
                };
                subtask.success(Some(&format!(
                    "reusing session '{}', which has the same settings ({ttl})",
                    session.name_any()
                )));
                session
            }
            None => {
                for session in replaced_sessions {
                    let name = session.name_any();

                    subtask.warning(&format!("replacing existing session '{name}'"));
                    // Two sync sessions without an image of their own both run the target's
                    // image, which is no image to name.
                    if session.spec.image == spec.image && spec.image.is_empty().not() {
                        subtask.warning(&format!(
                            "the existing session runs the same image ('{}'), so the new session \
                             runs the same code unless the image's tag now points to a new image",
                            spec.image
                        ));
                    }

                    // Delete and wait for the existing session to be fully removed.
                    match tokio::time::timeout(
                        Duration::from_secs(60),
                        delete::delete_and_finalize(api.clone(), &name, &DeleteParams::default()),
                    )
                    .await
                    {
                        Err(_) => {
                            subtask.failure(None);
                            return Err(CliError::PreviewDeleteFailed {
                                name: name.clone(),
                                reason: "timed out waiting for previous session to be deleted"
                                    .to_owned(),
                            });
                        }
                        Ok(Err(e)) => {
                            subtask.failure(None);
                            return Err(CliError::PreviewDeleteFailed {
                                name,
                                reason: e.to_string(),
                            });
                        }
                        _ => continue,
                    };
                }

                spec.share_host = share_host;
                let session = create_session(
                    &api,
                    &operator_api,
                    &layer_config,
                    &config_target,
                    spec,
                    secret_values,
                    &session_namespace,
                )
                .await
                .inspect_err(|_| subtask.failure(None))?;

                subtask.success(Some("preview session resource created"));
                session
            }
        };
        let session_name = session.name_any();

        let Started {
            preview_url_host,
            global_url_host,
            idle,
            autoscaling,
            sync_task,
        } = wait_until_started(
            &api,
            operator_api.client(),
            &session_namespace,
            &session_name,
            sync,
            created,
            watch_files,
            Duration::from_secs(layer_config.feature.preview.creation_timeout_secs),
            progress,
        )
        .await?;

        // Display summary of the created preview environment.

        let namespace = layer_config
            .target
            .namespace
            .as_deref()
            .unwrap_or(operator_api.client().default_namespace());

        // On multicluster, `Ready` above reflects the default cluster; the other clusters'
        // replicas converge on their own. Wait for them (bounded) so "ready" means ready
        // EVERYWHERE, without letting one dead cluster hold the start hostage.
        let outcome = multicluster::wait_for_replica_clusters(
            operator_api.client().clone(),
            namespace,
            &session_name,
            progress,
        )
        .await;
        match outcome {
            multicluster::ReplicaOutcome::Live => {}
            // The preview is gone: reporting a successful start would print a key and session
            // name for something the user cannot use.
            multicluster::ReplicaOutcome::Failed(message) => {
                let error = session_failed(
                    operator_api.client(),
                    &session_namespace,
                    &session_name,
                    message,
                )
                .await;

                progress.failure(None);
                return Err(error);
            }
            multicluster::ReplicaOutcome::Deleted => {
                progress.failure(None);
                return Err(CliError::PreviewSessionDeleted);
            }
        }

        let summary = PreviewSummary {
            key: layer_config.key.as_str().to_owned(),
            namespace: namespace.to_owned(),
            session_name,
            preview_url_host,
            global_url_host,
            idle,
            target: config_target.to_string(),
            autoscaling,
            autoscale_requested,
            fixed_replicas,
        };

        Ok((summary, sync_task))
    }
}

/// A session that [`wait_until_started`] saw start.
struct Started {
    /// Host for this session's `preview URL:`, when minted by the operator.
    preview_url_host: Option<String>,

    /// Key-level global host for this session's `global URL:`, when distinct from
    /// `preview_url_host`.
    global_url_host: Option<String>,

    /// Whether the session started idle, see `feature.preview.idle.start_idle`.
    idle: bool,

    /// How the operator resolved the session's scaling, when it reports it.
    autoscaling: Option<PreviewAutoscalingStatus>,

    /// With `watch_files`, the task of the session's sync, which keeps pushing the changes.
    sync_task: Option<SyncTask>,
}

/// Waits for the session `session_name` in `session_namespace` to reach `Ready` or `Idle`, and,
/// with `sync`, runs its sync meanwhile, which pushes the local code. A session with `sync` only
/// counts as started once the preview pod is done with the first push.
///
/// Emits periodic warnings while the start takes long, so that the user knows that the command
/// hasn't hung. A session that doesn't start within `creation_timeout`, which for a session with
/// `sync` counts only time without progress, fails, and when `created`, the CLI deletes it.
#[allow(clippy::too_many_arguments)]
async fn wait_until_started(
    api: &Api<PreviewSession>,
    client: &Client,
    session_namespace: &str,
    session_name: &str,
    sync: Option<PreparedSync>,
    created: bool,
    watch_files: bool,
    creation_timeout: Duration,
    progress: &mut ProgressTracker,
) -> CliResult<Started> {
    let mut subtask = progress.subtask("waiting for preview to be ready");

    let mut stream = std::pin::pin!(watcher(
        api.clone(),
        watcher::Config::default().fields(&format!("metadata.name={session_name}")),
    ));

    let initialization_start = Instant::now();
    let mut long_initialization_timer = tokio::time::interval(Duration::from_secs(60));
    // First tick is instant
    long_initialization_timer.tick().await;

    let mut deadline = ProgressDeadline::new(creation_timeout);

    let mut last_known_phase: &str = "unknown";
    let mut previous_phase = None;
    // What the operator last said the preview waits for, the message of its `Ready` condition,
    // such as the namespace's ResourceQuota refusing the preview pod. The timeout alone says
    // nothing of it.
    let mut ready_reason: Option<String> = None;

    // Fails the start with `error`. Deletes the session only if this run created it, and the
    // session still exists and is of use: another CLI that took over its sync uses it now, and a
    // session that failed or was deleted has nothing to delete.
    let fail = async |error: CliError, subtask: &mut ProgressTracker| {
        let gone = matches!(
            error,
            CliError::PreviewSyncReplaced
                | CliError::PreviewSessionFailed { .. }
                | CliError::PreviewSessionDeleted
        );
        if created && gone.not() {
            abandon_session(api, session_name, subtask, error).await
        } else {
            subtask.failure(None);
            error
        }
    };

    // The pod of a session with `sync` becomes ready only once its sidecar holds a push, so
    // the sync runs while the loop below waits for `Ready`.
    let (mut sync_task, mut activity) = match sync {
        None => (None, None),
        Some(PreparedSync {
            entries,
            handled_by,
            api: sync_api,
        }) => {
            let (progress_tx, progress_rx) =
                watch::channel(progress.subtask("syncing the local code"));
            // The driver creates the watcher of `--watch`, which can fail after this run created
            // the session, such as when the user has no inotify instances left.
            let (driver, activity) = match sync::SyncDriver::new(
                Arc::new(sync_api),
                session_namespace.to_owned(),
                session_name.to_owned(),
                entries,
                handled_by,
                watch_files,
                progress_rx,
            ) {
                Ok(driver) => driver,
                Err(error) => return Err(fail(error, &mut subtask).await),
            };
            let api = api.clone();
            let client = client.clone();
            let (namespace, name) = (session_namespace.to_owned(), session_name.to_owned());
            let task = async move {
                let error = driver.run().await;
                sync_end(&api, &client, &namespace, &name, error).await
            };
            let sync_task = SyncTask {
                handle: AbortOnDropHandle::new(tokio::spawn(task)),
                progress_tx,
            };
            (Some(sync_task), Some(activity))
        }
    };

    // The session's share hosts and whether it is idle, once it is `Ready` or `Idle`. The
    // session can turn `Ready` before the supervisor in the preview pod is done with the first
    // push, so the loop also waits for that, which the creation timeout bounds too.
    let mut started = None;
    let (preview_url_host, global_url_host, idle, autoscaling) = loop {
        // The `Ready` of a reused session predates the push, and the volume holds the push
        // before the supervisor ran `prepare` and restarted the app, so the first push only
        // counts once the preview pod is done with it, as `SyncActivity::handled` says: once the
        // supervisor reports it, or, without `run`, once the volume holds it. The `changed` arm below only wakes the
        // loop, so the loop hands each activity that it reads to the deadline here, and the
        // deadline sees every change of the sync's work.
        let first_push_handled = match &mut activity {
            None => true,
            Some(activity) => {
                let activity = activity.borrow_and_update().clone();
                deadline.on_activity(&activity);
                match activity.first_push {
                    Some(first_push) if activity.handled >= Some(first_push) => {
                        if activity.prepare_failed {
                            return Err(
                                fail(CliError::PreviewSyncPrepareFailed, &mut subtask).await
                            );
                        }
                        true
                    }
                    _ => false,
                }
            }
        };
        if first_push_handled && let Some(outcome) = started.take() {
            break outcome;
        }

        tokio::select! {
            result = async {
                match &mut sync_task {
                    Some(task) => (&mut task.handle).await,
                    None => std::future::pending().await,
                }
            } => {
                return Err(fail(sync_task_error(result), &mut subtask).await);
            }
            Ok(()) = async {
                match &mut activity {
                    Some(activity) => activity.changed().await,
                    None => std::future::pending().await,
                }
            } => {}
            _ = deadline.expired() => {
                // Read the pods before deleting the session: the delete tears down the
                // deployment, and their output goes with it.
                let logs = fetch_preview_logs_best_effort(client, session_namespace, session_name)
                    .await;

                let (paused, not_ready) = activity
                    .as_ref()
                    .map(|activity| {
                        let activity = activity.borrow();
                        (activity.paused, activity.not_ready.clone())
                    })
                    .unwrap_or_default();
                let error = if paused {
                    CliError::PreviewSyncPaused { logs }
                } else if let Some(reason) = not_ready {
                    CliError::PreviewSyncNotReady { reason, logs }
                } else {
                    CliError::PreviewTimeout {
                        ready_reason,
                        logs,
                    }
                };
                return Err(fail(error, &mut subtask).await);
            }
            _ = long_initialization_timer.tick() => {
                subtask.warning(&format!(
                    "preview initialization is taking over {}s, phase: {}",
                    initialization_start.elapsed().as_secs(),
                    last_known_phase
                ));
            }
            event = stream.next() => {
                match event {
                    Some(Ok(Event::Apply(current) | Event::InitApply(current))) => {
                        if let Some(status) = &current.status {
                            ready_reason = status
                                .conditions
                                .iter()
                                .find(|condition| {
                                    condition.type_ == "Ready" && condition.status == "False"
                                })
                                .map(|condition| condition.message.clone())
                                .filter(|message| message.is_empty().not());
                            // A new phase is progress too, for a session with `sync`, whose
                            // timeout counts time without progress. The timeout of any other
                            // session counts from its start.
                            if activity.is_some()
                                && previous_phase.replace(status.phase) != Some(status.phase)
                            {
                                deadline.on_progress();
                            }

                            match &status.phase {
                                // A session that leaves `Ready` or `Idle`, such as a reused
                                // one that the sync woke, isn't started any more.
                                PreviewSessionPhase::Initializing => {
                                    last_known_phase = "initializing preview env";
                                    started = None;
                                }
                                PreviewSessionPhase::Waiting => {
                                    last_known_phase = "waiting for preview pod to be ready";
                                    started = None;
                                }
                                PreviewSessionPhase::Ready => {
                                    started = Some((
                                        status.primary_share_host().map(str::to_owned),
                                        status.global_share_host().map(str::to_owned),
                                        false,
                                        status.autoscaling,
                                    ));
                                }
                                // Sessions started with `feature.preview.idle.start_idle` never
                                // pass through `Ready` on creation — `Idle` is their terminal
                                // success state (pods boot on first traffic).
                                PreviewSessionPhase::Idle => {
                                    started = Some((
                                        status.primary_share_host().map(str::to_owned),
                                        status.global_share_host().map(str::to_owned),
                                        true,
                                        status.autoscaling,
                                    ));
                                }
                                PreviewSessionPhase::Failed => {
                                    let error = session_failed(
                                        client,
                                        session_namespace,
                                        session_name,
                                        status.failure_message.clone().unwrap_or_default(),
                                    )
                                    .await;
                                    return Err(fail(error, &mut subtask).await);
                                }
                                PreviewSessionPhase::Paused => {
                                    last_known_phase = "preview session is paused";
                                    started = None;
                                }
                                PreviewSessionPhase::Unknown => last_known_phase = "unknown",
                            }
                        }
                    }

                    Some(Ok(Event::Delete(_))) => {
                        return Err(fail(CliError::PreviewSessionDeleted, &mut subtask).await);
                    }

                    Some(Ok(Event::Init | Event::InitDone)) => continue,

                    Some(Err(error)) => {
                        subtask.failure(None);
                        return Err(CliError::PreviewWatchFailed(error.to_string()));
                    }

                    None => {
                        subtask.failure(None);
                        return Err(CliError::PreviewWatchFailed("stream closed".to_owned()));
                    }
                }
            }
        }
    };

    subtask.success(Some(if idle {
        "preview session is idle (pods will boot on first traffic)"
    } else {
        "preview session is ready"
    }));

    // With `--watch`, the driver keeps reporting on the sync until every service has started.
    if watch_files.not()
        && let Some(task) = sync_task.take()
    {
        task.finish_sync(None);
    }

    Ok(Started {
        preview_url_host,
        global_url_host,
        idle,
        autoscaling,
        sync_task,
    })
}

/// Creates the session `spec` describes for `config_target`, and hands `secret_values` to the
/// operator once it exists. The session's namespace is `session_namespace`.
async fn create_session(
    api: &Api<PreviewSession>,
    operator_api: &OperatorApi<NoClientCert>,
    layer_config: &LayerConfig,
    config_target: &Target,
    spec: PreviewSessionSpec,
    secret_values: BTreeMap<String, ByteString>,
    session_namespace: &str,
) -> CliResult<PreviewSession> {
    let session_name =
        PreviewSession::make_resource_name(config_target, layer_config.key.as_str().to_owned());

    // Operators running with a custom OPERATOR_ISOLATION_MARKER only reconcile preview
    // sessions labeled with their marker (see the label selector in the preview-env
    // controller). The runtime env var check here allows developers to label the session
    // so it gets picked up by an isolated operator instead of the production one.
    let session_labels = {
        let mut labels = BTreeMap::from([(
            PREVIEW_SESSION_KEY_LABEL.to_owned(),
            EnvKey::to_hashed_label_value(layer_config.key.as_str()),
        )]);
        if let Ok(marker) = std::env::var("OPERATOR_ISOLATION_MARKER") {
            labels.insert(OPERATOR_OWNERSHIP_LABEL.to_owned(), marker);
        }
        labels
    };

    let annotations = operator_api
        .operator()
        .spec
        .operator_namespace
        .is_some()
        .then(|| {
            let target_ns = layer_config
                .target
                .namespace
                .as_deref()
                .unwrap_or(operator_api.client().default_namespace());
            BTreeMap::from([(TARGET_NAMESPACE_ANNOTATION.to_owned(), target_ns.to_owned())])
        });

    // Create the `PreviewSession` resource in the cluster. The CR name is derived from
    // the target with a short random suffix to avoid collisions (e.g. `deploy-my-app-a1b2c3d4`).
    // The operator watches for these resources and reconciles them into preview pods.
    let session = PreviewSession {
        metadata: ObjectMeta {
            name: Some(session_name.clone()),
            labels: Some(session_labels),
            annotations,
            ..Default::default()
        },
        spec,
        status: None,
    };

    let session = api
        .create(&PostParams::default(), &session)
        .await
        .map_err(|e| CliError::PreviewSessionRejected(e.to_string()))?;

    // Now that the session exists we can hand its secret-mount contents to the operator, tagging
    // the Secret with the session's owner reference so it is garbage-collected together with the
    // session. Done after creation so a rejected session never leaves an orphaned Secret.
    if !secret_values.is_empty() {
        let owner_ref = session.owner_ref(&()).ok_or_else(|| {
            CliError::PreviewSecretMountFailed("created session is missing a UID".to_owned())
        })?;

        if let Err(error) = operator_api
            .create_preview_secret_mounts(session_namespace, owner_ref, secret_values)
            .await
        {
            // The session can never become ready without its Secret, so remove it.
            let _ = api.delete(&session_name, &DeleteParams::default()).await;
            return Err(CliError::PreviewSecretMountFailed(error.to_string()));
        }
    }

    Ok(session)
}

/// The task of a session's code sync, which ends only with the error that ended the sync (see
/// [`sync::SyncDriver::run`] and [`sync_end`]). Dropping it stops the sync, so a start that fails
/// or a run that ends leaves no sync running.
struct SyncTask {
    handle: AbortOnDropHandle<CliError>,
    /// Preview startup — active progress task for driver messages → sync driver.
    progress_tx: watch::Sender<ProgressTracker>,
}

impl SyncTask {
    /// Switch the driver's messages to the watch before a later push can overwrite the
    /// completed sync line.
    fn finish_sync(&self, watch: Option<(&ProgressTracker, &str)>) {
        self.progress_tx.send_modify(|progress| {
            progress.success(Some("synced the local code"));
            *progress = match watch {
                Some((root, name)) => root.subtask("watching for changes").prefixed(name),
                None => ProgressTracker::null(),
            };
        });
    }

    /// A watch that ended on its own must keep its final message when Ctrl-C stops the others.
    fn take_progress(&self) -> ProgressTracker {
        self.progress_tx.send_replace(ProgressTracker::null())
    }
}

/// The error that ended a code sync task. A panic of the task becomes
/// [`CliError::PreviewSyncFailed`].
fn sync_task_error(result: Result<CliError, tokio::task::JoinError>) -> CliError {
    result.unwrap_or_else(|error| CliError::PreviewSyncFailed(Box::new(error)))
}

/// How long the CLI waits for the status of a session whose code sync ended, to tell whether the
/// session failed or was deleted. The controller writes a failure into the status a few seconds
/// after the operator ends the sync.
const SYNC_END_STATUS_WAIT: Duration = Duration::from_secs(10);

/// The error to report for the code sync of the session `name` in `namespace`, which `error`
/// ended. The operator ends the sync of a session that failed or was deleted with an error that
/// only says that the preview doesn't run, so the session's own failure, or its deletion, is
/// reported instead, once the session shows it within [`SYNC_END_STATUS_WAIT`]. An error of the
/// CLI's own, or another CLI's takeover, says all there is to say.
async fn sync_end(
    api: &Api<PreviewSession>,
    client: &Client,
    namespace: &str,
    name: &str,
    error: CliError,
) -> CliError {
    if matches!(
        error,
        CliError::PreviewSyncReplaced
            | CliError::PreviewSyncReadFailed { .. }
            | CliError::PreviewSyncWatchFailed { .. }
    ) {
        return error;
    }

    let ended = await_condition(api.clone(), name, |session: Option<&PreviewSession>| {
        session.is_none_or(|session| {
            session.metadata.deletion_timestamp.is_some()
                || session
                    .status
                    .as_ref()
                    .is_some_and(|status| status.phase == PreviewSessionPhase::Failed)
        })
    });

    match tokio::time::timeout(SYNC_END_STATUS_WAIT, ended).await {
        Ok(Ok(Some(session))) if session.metadata.deletion_timestamp.is_none() => {
            let message = session
                .status
                .and_then(|status| status.failure_message)
                .unwrap_or_default();
            session_failed(client, namespace, name, message).await
        }
        Ok(Ok(_)) => CliError::PreviewSessionDeleted,
        // The watch failed, or the session showed no failure or deletion in time.
        Ok(Err(_)) | Err(_) => error,
    }
}

/// The error of the session `name` in `namespace`, which failed with `message`, with the logs of
/// its pods.
async fn session_failed(client: &Client, namespace: &str, name: &str, message: String) -> CliError {
    let logs = fetch_preview_logs_best_effort(client, namespace, name).await;
    CliError::PreviewSessionFailed { message, logs }
}

/// The least TTL a session must have left to be reused, enough for a push and a start. A session
/// with less is replaced, so that the operator doesn't delete it soon after the start.
const MIN_REUSED_TTL: SignedDuration = SignedDuration::from_mins(5);

/// The session that a sync session with `spec` can keep using rather than replace: the one live
/// session in `sessions` with the same spec and at least [`MIN_REUSED_TTL`] left at `now`.
/// `sessions` holds the sessions under the same key and target. A failed session or one that is
/// being deleted isn't live. `share_host` doesn't count: a session that replaced another one asks for its host,
/// and one that didn't has its host only in its status, so the field differs between two runs
/// with the same settings. `owner` doesn't count either: the operator writes it, never the CLI.
///
/// A session without an image of its own runs the image that the target named when the operator
/// built its pod, so it must still be `target_image`, the image that the target names now. A
/// session whose status doesn't name its image yet, and a target whose image is unknown, give a
/// new session, which runs the current image whatever it is.
///
/// With `secret_mounts`, there is none: the operator can't tell whether the session's Secret
/// holds the current contents of the files, so the session is replaced, which writes them again.
fn reusable_session<'a>(
    sessions: &'a [PreviewSession],
    spec: &PreviewSessionSpec,
    target_image: Option<&str>,
    secret_mounts: bool,
    now: Timestamp,
) -> Option<&'a PreviewSession> {
    let [session] = sessions else {
        return None;
    };

    let live = session.metadata.deletion_timestamp.is_none()
        && session
            .status
            .as_ref()
            .is_none_or(|status| status.phase != PreviewSessionPhase::Failed);

    let lasts = session
        .status
        .as_ref()
        .and_then(|status| status.expires_at.as_ref())
        .is_none_or(|expires_at| expires_at.0.duration_since(now) >= MIN_REUSED_TTL);

    let same_spec = PreviewSessionSpec {
        share_host: session.spec.share_host.clone(),
        owner: session.spec.owner.clone(),
        ..spec.clone()
    } == session.spec;

    let session_image = session
        .status
        .as_ref()
        .and_then(|status| status.sync.as_ref())
        .and_then(|sync| sync.image.as_deref());
    let same_image =
        spec.image.is_empty().not() || (target_image.is_some() && session_image == target_image);

    (secret_mounts.not() && live && lasts && same_spec && same_image).then_some(session)
}

/// The creation timeout of a preview session. For a session with `sync`, it measures time without
/// progress: each report of progress starts the timeout again, and while the preview pod does
/// work whose length the CLI can't predict, such as `prepare`, the timeout doesn't run at all.
/// For any other session, nothing reports progress, so it measures the time since its start.
struct ProgressDeadline {
    timeout: Duration,

    /// When the timeout runs out, or `None` while it doesn't run.
    at: Option<tokio::time::Instant>,

    /// The count of progress reports in the last [`sync::SyncActivity`] seen.
    progress: u64,
}

impl ProgressDeadline {
    fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            at: Some(deadline_after(timeout)),
            progress: 0,
        }
    }

    /// Starts the timeout again, unless it doesn't run.
    fn on_progress(&mut self) {
        if self.at.is_some() {
            self.at = Some(deadline_after(self.timeout));
        }
    }

    /// Takes in the code sync's `activity`: stops the timeout while the pod is busy, and starts
    /// it again after progress, or when the pod stops being busy.
    fn on_activity(&mut self, activity: &sync::SyncActivity) {
        let progressed = activity.progress != self.progress;
        self.progress = activity.progress;

        if activity.busy {
            self.at = None;
        } else if progressed || self.at.is_none() {
            self.at = Some(deadline_after(self.timeout));
        }
    }

    /// Waits until the timeout runs out, and forever while it doesn't run.
    async fn expired(&self) {
        match self.at {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    }
}

/// The longest that a `mirrord preview` command waits for anything, which a `--timeout` or a
/// preview's `wake_timeout_secs` may exceed: no deadline that far off can be told from none.
const MAX_WAIT: Duration = Duration::from_secs(30 * 365 * 24 * 60 * 60);

/// When a wait of `timeout` that starts now ends, or [`MAX_WAIT`] from now for a longer
/// `timeout`, which an [`Instant`](tokio::time::Instant) may not hold.
fn deadline_after(timeout: Duration) -> tokio::time::Instant {
    tokio::time::Instant::now() + timeout.min(MAX_WAIT)
}

/// Deletes the session `session_name`, whose start failed with `error`, and fails `subtask`.
/// Returns `error`, so that the caller can return it.
async fn abandon_session(
    api: &Api<PreviewSession>,
    session_name: &str,
    subtask: &mut ProgressTracker,
    error: CliError,
) -> CliError {
    if let Err(err) =
        delete::delete_and_finalize(api.clone(), session_name, &DeleteParams::default()).await
    {
        subtask.warning(&format!(
            "failed to delete session '{session_name}': {err}, you may need to delete it manually \
             or with `mirrord preview stop`",
        ));
    }

    subtask.failure(None);
    error
}

/// Handle `mirrord preview status` command.
///
/// Lists preview environments, optionally filtered by key, namespace, and whether failed
/// sessions should be shown.
#[tracing::instrument(level = Level::TRACE, ret, skip_all)]
async fn preview_status(
    common: &PreviewCommonArgs,
    args: PreviewStatusArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    let mut progress = ProgressTracker::from_env("mirrord preview status");

    let layer_config = load_preview_config(args.as_env_vars(common), false, &mut progress).await?;

    let mut analytics = AnalyticsReporter::only_error(
        layer_config.telemetry,
        ExecutionKind::Preview,
        watch.clone(),
        user_data.machine_id(),
        Some(layer_config.key.as_str().to_owned()),
    );

    let (operator_api, api) = create_preview_api(
        &layer_config,
        args.all_namespaces,
        &[],
        &progress,
        &mut analytics,
    )
    .await?;

    // List and filter sessions.

    let mut subtask = progress.subtask("listing preview sessions");

    let matcher = match args.glob.as_deref() {
        Some(glob) => KeyMatcher::Glob(glob),
        None => match layer_config.key.provided() {
            Some(key) => KeyMatcher::Simple(key),
            None => KeyMatcher::Any,
        },
    };

    let sessions = matcher
        .list_matching_sessions(&api)
        .await
        .inspect_err(|_| subtask.failure(None))?;

    let sessions: Vec<_> = sessions
        .iter()
        .filter(|session| {
            let Some(status) = session.status.as_ref() else {
                return false;
            };

            // Older operators reused the `Failed` phase with a specific failure message
            // when the preview TTL elapsed instead of deleting them, so we need to handle
            // that to hide expired preview sessions in a backwards compatible way.
            // See https://github.com/metalbear-co/operator/blob/17e4c645d59affefc672f597a10e2880c405f043/crates/operator-preview-env/src/task.rs#L774-L775
            let (failed, expired) = match (status.phase, status.failure_message.as_deref()) {
                (PreviewSessionPhase::Failed, Some("preview session TTL expired")) => (false, true),
                (PreviewSessionPhase::Failed, _) => (true, false),
                _ => (false, false),
            };

            if args.failed {
                failed
            } else {
                // Not failed and not expired = alive
                !failed && !expired
            }
        })
        .collect();

    if sessions.is_empty() {
        subtask.success(Some("no preview sessions found"));
        progress.success(None);
        return Ok(());
    }

    subtask.success(Some(&format!(
        "found {} session{}",
        sessions.len(),
        if sessions.len() == 1 { "" } else { "s" }
    )));

    progress.success(None);

    // One previews-API call per session backs the multicluster detail below; they run
    // concurrently so the command costs one round trip rather than one per session.
    let views = multicluster::cluster_views(operator_api.client(), &sessions).await;

    // Display sessions ordered by key.

    let mut sessions_by_key: BTreeMap<&str, Vec<&PreviewSession>> = BTreeMap::new();

    for session in &sessions {
        sessions_by_key
            .entry(session.spec.key.as_str())
            .or_default()
            .push(session);
    }

    let mut table = Table::new();
    table.add_row(row![
        "Key",
        "Session ID",
        "Target",
        "Namespace",
        "Status",
        "Clusters",
        "Message",
        "Sync"
    ]);

    for (key, sessions) in sessions_by_key {
        for session in sessions.iter() {
            let session_name = session.metadata.name.as_deref().unwrap_or("<unknown>");

            let status = match session.status.as_ref().map(|status| status.phase) {
                Some(PreviewSessionPhase::Initializing) => "initializing".to_owned(),
                Some(PreviewSessionPhase::Waiting) => "waiting".to_owned(),
                Some(PreviewSessionPhase::Ready) => {
                    if session.spec.has_infinite_ttl() {
                        "running (infinite)".to_owned()
                    } else {
                        let remaining = session
                            .status
                            .as_ref()
                            .and_then(|s| s.expires_at.as_ref())
                            .and_then(|expires_at| {
                                Duration::try_from(expires_at.0.duration_since(Timestamp::now()))
                                    .ok()
                            })
                            .map(|d| Duration::from_secs(d.as_secs()));
                        match remaining {
                            Some(d) => {
                                format!("running ({} remaining)", humantime::format_duration(d))
                            }
                            None => "running".to_owned(),
                        }
                    }
                }
                Some(PreviewSessionPhase::Failed) => session
                    .status
                    .as_ref()
                    .and_then(|status| status.failure_message.as_deref())
                    .unwrap_or("unknown")
                    .to_owned(),
                Some(PreviewSessionPhase::Idle) => "idle (waiting for traffic)".to_owned(),
                Some(PreviewSessionPhase::Paused) => "paused".to_owned(),
                Some(PreviewSessionPhase::Unknown) => "unknown".to_owned(),
                None => "pending".to_owned(),
            };
            // The preview's own autoscaler, when the operator created one. An idle or paused
            // session keeps it, dormant, so the bounds show in every phase that has them.
            let status = match session
                .status
                .as_ref()
                .and_then(|status| status.autoscaling)
                .and_then(|autoscaling| autoscaling.preview)
            {
                Some(range) => format!(
                    "{status}, autoscale {}-{}",
                    range.min_replicas, range.max_replicas
                ),
                None => status,
            };

            // Multicluster detail from the previews view, best-effort (older operators do
            // not serve it): the per-cluster phases `preview start` waited on, and any
            // replica degradation - so `status` can actually re-check what `start` reported.
            let (clusters, message) = session
                .metadata
                .namespace
                .as_deref()
                .and_then(|namespace| views.get(&(namespace.to_owned(), session_name.to_owned())))
                .map(|view_status| {
                    let clusters = view_status
                        .clusters
                        .iter()
                        .map(|(cluster, status)| {
                            format!("{cluster}: {}", status.phase.to_string().to_lowercase())
                        })
                        .join(", ");

                    let message = view_status
                        .message
                        .as_ref()
                        .map(|message| {
                            let label = match message.kind {
                                PreviewMessageKind::Failure => "failure",
                                PreviewMessageKind::Degraded => "degraded",
                                PreviewMessageKind::Unknown => "unknown",
                            };
                            format!("{label}: {}", message.text)
                        })
                        .unwrap_or_default();

                    (clusters, message)
                })
                .unwrap_or_default();

            let sync = session
                .status
                .as_ref()
                .and_then(|status| status.sync.as_ref())
                .map(describe_sync_status)
                .unwrap_or_default();

            table.add_row(row![
                key,
                session_name,
                session.spec.target,
                session.metadata.namespace.as_deref().unwrap_or_default(),
                status,
                clusters,
                message,
                sync
            ]);

            if let Some(license_fingerprint) =
                operator_api.operator().spec.license.fingerprint.as_deref()
            {
                PreviewEvent::new(
                    &session.spec.key,
                    license_fingerprint,
                    session.runtime_secs(),
                    PreviewEventKind::Status,
                )
                .cli_report_analytics(
                    layer_config.telemetry,
                    watch.clone(),
                    user_data.machine_id(),
                );
            }
        }
    }

    table.printstd();

    Ok(())
}

/// The code sync of a session in `mirrord preview status`, one line per fact: whether a CLI is
/// attached, when the last sync was applied and its generation, the state of `prepare` with the
/// last line of its error, the app, and why idle mode is off.
fn describe_sync_status(sync: &PreviewSyncStatus) -> String {
    let mut lines = Vec::new();

    lines.push(match sync.cli_attached {
        Some(true) => "CLI attached".to_owned(),
        _ => "no CLI attached".to_owned(),
    });

    match (&sync.last_synced_at, sync.generation) {
        (Some(synced_at), generation) => {
            let ago = Duration::try_from(Timestamp::now().duration_since(synced_at.0))
                .map(|ago| humantime::format_duration(Duration::from_secs(ago.as_secs())))
                .map(|ago| format!("{ago} ago"))
                .unwrap_or_else(|_| "just now".to_owned());
            lines.push(match generation {
                Some(generation) => format!("last sync {ago} (generation {generation})"),
                None => format!("last sync {ago}"),
            });
        }
        (None, Some(generation)) => lines.push(format!("holds generation {generation}")),
        (None, None) => lines.push("no sync yet".to_owned()),
    }

    if let Some(prepare) = &sync.prepare {
        let last_error_line = prepare.error.as_deref().and_then(|error| {
            error
                .lines()
                .rev()
                .find(|line| line.trim().is_empty().not())
        });
        lines.extend(sync::describe_prepare(prepare, last_error_line));
    }

    if let Some(app) = &sync.app {
        lines.push(format!("app: {}", sync::describe_app(app)));
    }

    if let Some(reason) = &sync.idle_disabled {
        lines.push(format!("idle off: {reason}"));
    }

    lines.join("\n")
}

/// Handle `mirrord preview logs` command.
///
/// Prints what the preview pods of every matching environment have written. Unlike
/// `preview status`, failed environments are included: the output of one that died is the
/// main thing worth reading, and it stays available for as long as the operator retains the
/// failed session.
async fn preview_logs(
    common: &PreviewCommonArgs,
    args: PreviewLogsArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    let mut progress = ProgressTracker::from_env("mirrord preview logs");

    let layer_config = load_preview_config(args.as_env_vars(common), false, &mut progress).await?;

    let mut analytics = AnalyticsReporter::only_error(
        layer_config.telemetry,
        ExecutionKind::Preview,
        watch.clone(),
        user_data.machine_id(),
        Some(layer_config.key.as_str().to_owned()),
    );

    let (operator_api, api) = create_preview_api(
        &layer_config,
        args.all_namespaces,
        &[],
        &progress,
        &mut analytics,
    )
    .await?;

    let mut subtask = progress.subtask("listing preview sessions");

    let matcher = match args.glob.as_deref() {
        Some(glob) => KeyMatcher::Glob(glob),
        None => match layer_config.key.provided() {
            Some(key) => KeyMatcher::Simple(key),
            None => KeyMatcher::Any,
        },
    };

    // Reading every environment that shares a key is rarely what someone wants; a target
    // narrows it to the one they are actually debugging.
    let up_service = args
        .target
        .as_deref()
        .and_then(|target| split_targetless_service(target).1);
    let session_target = match &layer_config.target.path {
        Some(Target::Targetless) if up_service.is_some() => {
            Some(targetless_session_target(up_service))
        }
        Some(config_target) => Some(
            resolve_config_target(
                config_target,
                operator_api.client(),
                layer_config.target.namespace.as_deref(),
            )
            .await
            .inspect_err(|_| subtask.failure(None))?
            .0,
        ),
        None => None,
    };

    let sessions: Vec<_> = matcher
        .list_matching_sessions(&api)
        .await
        .inspect_err(|_| subtask.failure(None))?
        .into_iter()
        .filter(|session| {
            session_target
                .as_ref()
                .is_none_or(|target| session_has_target(session, target))
        })
        .collect();

    // Silence would be ambiguous here: this command's only output is the logs themselves, so
    // finding nothing has to say so. `preview stop` treats an empty match the same way.
    if sessions.is_empty() {
        subtask.failure(None);
        return Err(CliError::PreviewNotFound(matcher.as_str().to_owned()));
    }

    subtask.success(Some(&format!(
        "found {} session{}",
        sessions.len(),
        if sessions.len() == 1 { "" } else { "s" }
    )));
    progress.success(None);

    let sessions: Vec<&PreviewSession> = sessions.iter().collect();
    print_session_logs(operator_api.client(), &sessions)
        .await
        .map_err(|error| CliError::PreviewLogsFailed(error.to_string()))?;

    Ok(())
}

/// Prints each session's pod output, for the sessions that produced any.
///
/// A read that FAILS is reported rather than skipped: printing nothing for it would be
/// indistinguishable from a preview whose pods stayed quiet, and this command exists to answer
/// exactly that question. Reads run concurrently: one round trip for the whole command rather
/// than one per session, matching how `preview status` fetches its multicluster detail.
async fn print_session_logs(
    client: &Client,
    sessions: &[&PreviewSession],
) -> Result<(), kube::Error> {
    let reads = sessions.iter().filter_map(|session| {
        let name = session.metadata.name.as_deref()?;
        let namespace = session.metadata.namespace.as_deref()?;

        Some(async move {
            (
                session.spec.key.as_str(),
                name,
                fetch_preview_logs(client, namespace, name).await,
            )
        })
    });

    for (key, name, logs) in futures::future::join_all(reads).await {
        let rendered = format_preview_logs(&logs?);
        if rendered.is_empty() {
            continue;
        }

        println!("\n{key} ({name}){rendered}");
    }

    Ok(())
}

/// Which command [`preview_stop`] runs as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopMode {
    /// `mirrord preview stop`.
    Stop,
    /// `mirrord preview down`: the config comes from `common` and the global config alone, so
    /// neither a mirrord config nor `MIRRORD_*` variables in the environment (like
    /// `MIRRORD_IMPERSONATED_TARGET`) can narrow what it deletes, and finding nothing succeeds.
    Down,
}

/// Handle `mirrord preview stop` command.
///
/// Deletes preview environments matching the given key and, optionally, a target filter and
/// namespace.
#[tracing::instrument(level = Level::TRACE, ret, skip_all)]
async fn preview_stop(
    common: &PreviewCommonArgs,
    args: PreviewStopArgs,
    mode: StopMode,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    let down = mode == StopMode::Down;
    let mut progress = ProgressTracker::from_env(if down {
        "mirrord preview down"
    } else {
        "mirrord preview stop"
    });

    let layer_config = load_preview_config(args.as_env_vars(common), down, &mut progress).await?;

    let mut analytics = AnalyticsReporter::only_error(
        layer_config.telemetry,
        ExecutionKind::Preview,
        watch,
        user_data.machine_id(),
        Some(layer_config.key.as_str().to_owned()),
    );

    let matcher = match args.glob.as_deref() {
        Some(glob) => KeyMatcher::Glob(glob),
        None => KeyMatcher::Simple(
            layer_config
                .key
                .provided()
                .ok_or(CliError::SessionKeyRequired)?,
        ),
    };

    let (operator_api, api) = create_preview_api(
        &layer_config,
        args.all_namespaces,
        &[],
        &progress,
        &mut analytics,
    )
    .await?;

    let mut subtask = progress.subtask("finding preview sessions");

    let up_service = args
        .target
        .as_deref()
        .and_then(|target| split_targetless_service(target).1);
    let session_target = match &layer_config.target.path {
        Some(Target::Targetless) if up_service.is_some() => {
            Some(targetless_session_target(up_service))
        }
        Some(config_target) => Some(
            resolve_config_target(
                config_target,
                operator_api.client(),
                layer_config.target.namespace.as_deref(),
            )
            .await
            .inspect_err(|_| subtask.failure(None))?
            .0,
        ),
        None => None,
    };

    let sessions_to_delete: Vec<_> = matcher
        .list_matching_sessions(&api)
        .await
        .inspect_err(|_| subtask.failure(None))?
        .into_iter()
        .filter(|session| {
            session_target
                .as_ref()
                .is_none_or(|target| session_has_target(session, target))
        })
        .collect();

    if sessions_to_delete.is_empty() {
        if down {
            subtask.success(Some("no sessions to delete"));
            progress.success(None);
            return Ok(());
        }
        subtask.failure(None);
        return Err(CliError::PreviewNotFound(matcher.as_str().to_owned()));
    }

    subtask.success(Some(&format!(
        "found {} session{} to delete",
        sessions_to_delete.len(),
        if sessions_to_delete.len() == 1 {
            ""
        } else {
            "s"
        }
    )));

    // Delete all matching sessions.

    let mut delete_subtask = progress.subtask("deleting sessions");

    // Deleted together: each deletion waits for the operator to finalize the session, so one at
    // a time `mirrord preview down` would take that long once per service.
    let deletions = sessions_to_delete.iter().map(|session| {
        let name = session
            .metadata
            .name
            .as_deref()
            .expect("preview session should have a name");
        let namespace = session
            .metadata
            .namespace
            .as_deref()
            .expect("preview session should have a namespace");
        // The same client as the listing, so the deletion takes the same route to the operator.
        let namespaced_api =
            Api::<PreviewSession>::namespaced(api.clone().into_client(), namespace);

        async move {
            delete::delete_and_finalize(namespaced_api, name, &DeleteParams::default())
                .await
                .map_err(|error| (name, error))
        }
    });
    let failures = join_all(deletions)
        .await
        .into_iter()
        .filter_map(Result::err)
        .collect::<Vec<_>>();

    if let [(name, error)] = failures.as_slice() {
        delete_subtask.failure(None);
        return Err(CliError::PreviewDeleteFailed {
            name: (*name).to_owned(),
            reason: error.to_string(),
        });
    }
    if failures.is_empty().not() {
        delete_subtask.failure(None);
        return Err(CliError::PreviewDeletesFailed(
            failures
                .iter()
                .map(|(name, error)| format!("`{name}`: {error}"))
                .collect(),
        ));
    }

    delete_subtask.success(Some("all sessions deleted"));
    progress.success(None);

    Ok(())
}

/// Handle `mirrord preview diff` command.
///
/// Runs the `--resource` checks of `preview start` (scope, comparison with the live cluster,
/// server-side dry runs) and prints how each object in scope differs. Creates nothing.
#[tracing::instrument(level = Level::TRACE, ret, skip_all)]
async fn preview_diff(
    common: &PreviewCommonArgs,
    args: PreviewDiffArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    let mut progress = ProgressTracker::from_env("mirrord preview diff");

    let mut layer_config =
        load_preview_config(args.as_env_vars(common), false, &mut progress).await?;

    let sources = manifest_sources(args.manifests, &mut layer_config);
    if sources.is_empty() {
        return Err(CliError::PreviewResourcesRequired);
    }
    let mut objects = if sources.paths.is_empty() {
        Vec::new()
    } else {
        load_manifests(&sources.paths, &progress)?
    };

    let mut analytics = AnalyticsReporter::only_error(
        layer_config.telemetry,
        ExecutionKind::Preview,
        watch,
        user_data.machine_id(),
        Some(layer_config.key.as_str().to_owned()),
    );

    // The comparison reads the live objects themselves, which an SSO login's URL does not serve,
    // so it is refused before anything asks the operator for features the command never uses.
    if let Some(login) = active_operator_login().await? {
        return Err(CliError::PreviewNeedsKubeconfig {
            feature: "`mirrord preview diff`",
            url: login.url,
        });
    }
    let (operator_api, _) =
        create_preview_api(&layer_config, false, &[], &progress, &mut analytics).await?;
    // Nothing is sent to the operator, so an operator without `PreviewSpecResources` can still
    // show what would change.
    reject_management_only(&operator_api.operator().spec)?;

    if let Some(chart) = &sources.chart {
        let rendered = render_chart(
            chart,
            &layer_config,
            target_namespace(&operator_api, &layer_config),
            &progress,
        )
        .await?;
        objects.extend(rendered);
    }

    let mut subtask = progress.subtask("comparing manifests with the cluster");

    let config_target = layer_config.target.path.as_ref().ok_or_else(|| {
        subtask.failure(None);
        CliError::PreviewTargetRequired
    })?;

    let (session_target, _) = resolve_config_target(
        config_target,
        operator_api.client(),
        layer_config.target.namespace.as_deref(),
    )
    .await
    .inspect_err(|_| subtask.failure(None))?;
    let session_target =
        resources_target(&session_target).inspect_err(|_| subtask.failure(None))?;

    resources::resolve_workload_refs(
        operator_api.client(),
        &mut objects,
        session_target,
        target_namespace(&operator_api, &layer_config),
    )
    .await
    .inspect_err(|_| subtask.failure(None))?;

    let plan = resources::plan(
        operator_api.client(),
        &objects,
        sources.label(),
        session_target,
        target_namespace(&operator_api, &layer_config),
    )
    .await
    .inspect_err(|_| subtask.failure(None))?;

    if let Some(hint) = release_name_hint(&plan, &sources, &layer_config) {
        subtask.warning(&hint);
    }
    for note in &plan.notes {
        subtask.warning(note);
    }
    subtask.success(Some(
        "compared manifests with the cluster, nothing was created",
    ));
    progress.success(None);

    print!("{}", resources::render_diff(&plan));

    Ok(())
}

/// Where the manifests come from: `--resource` paths, a `--chart`, or both.
#[derive(Debug, Default, PartialEq, Eq)]
struct ManifestSources {
    paths: Vec<PathBuf>,
    chart: Option<PreviewHelmConfig>,
}

impl ManifestSources {
    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.chart.is_none()
    }

    /// The sources as the user wrote them, for messages (`./k8s/, ./chart`).
    fn label(&self) -> String {
        let chart = self.chart.iter().map(|chart| chart.chart.clone());
        resources::sources_label(&self.paths.iter().cloned().chain(chart).collect::<Vec<_>>())
    }
}

/// The manifest sources after the command line replaced the config. `--resource` paths replace
/// `feature.preview.spec_resources` and `--chart` (with its `--values` and `--release-name`)
/// replaces `feature.preview.helm`, each as a whole instead of adding to it, so a CI job can
/// point one shared config at the manifests of the change it is previewing.
fn manifest_sources(args: ManifestSourceArgs, config: &mut LayerConfig) -> ManifestSources {
    let from_config = std::mem::take(&mut config.feature.preview.spec_resources);
    let paths = if args.resources.is_empty() {
        from_config
    } else {
        args.resources
    };

    let chart = match args.chart {
        Some(chart) => Some(PreviewHelmConfig {
            chart,
            values: args.values,
            release_name: args.release_name,
        }),
        None => config.feature.preview.helm.take(),
    };

    ManifestSources { paths, chart }
}

fn load_manifests(
    paths: &[PathBuf],
    progress: &ProgressTracker,
) -> CliResult<Vec<resources::SuppliedObject>> {
    let mut subtask = progress.subtask("reading manifests");
    let objects = resources::load(paths).inspect_err(|_| subtask.failure(None))?;
    subtask.success(Some(&format!(
        "read {} object{} from {}",
        objects.len(),
        if objects.len() == 1 { "" } else { "s" },
        resources::sources_label(paths),
    )));
    Ok(objects)
}

/// The release name `--chart` is rendered under: `--release-name`, else the target's name,
/// which is what `helm install <name>` of a service is usually called. `None` without a target.
fn chart_release_name<'a>(
    chart: &'a PreviewHelmConfig,
    config: &'a LayerConfig,
) -> Option<&'a str> {
    chart
        .release_name
        .as_deref()
        .or_else(|| config.target.path.as_ref().map(Target::name))
}

/// Renders `--chart` for the configured target.
async fn render_chart(
    chart: &PreviewHelmConfig,
    config: &LayerConfig,
    namespace: &str,
    progress: &ProgressTracker,
) -> CliResult<Vec<resources::SuppliedObject>> {
    let mut subtask = progress.subtask("rendering chart");
    let release_name = chart_release_name(chart, config).ok_or_else(|| {
        subtask.failure(None);
        CliError::PreviewTargetRequired
    })?;

    if chart.values.is_empty() {
        subtask.info(&format!(
            "Rendering {} with its default values.yaml only (no --values given).\n\
             This may not match what is deployed in your environment.",
            chart.chart.display()
        ));
    }

    let objects = resources::render_chart(chart, release_name, namespace)
        .await
        .inspect_err(|_| subtask.failure(None))?;
    subtask.success(Some(&format!(
        "rendered {} object{} from {} as release {release_name}",
        objects.len(),
        if objects.len() == 1 { "" } else { "s" },
        chart.chart.display(),
    )));
    Ok(objects)
}

/// A chart whose rendered objects do not include the target was most likely rendered under the
/// wrong release name: templates build object names from it, so the target comes out under
/// another name and lands outside the scope. The plan already reports the missing definition;
/// this names the likely cause and the fix.
fn release_name_hint(
    plan: &resources::ResourcePlan<'_>,
    sources: &ManifestSources,
    config: &LayerConfig,
) -> Option<String> {
    let chart = sources.chart.as_ref()?;
    if plan.target().is_some() {
        return None;
    }
    let release_name = chart_release_name(chart, config)?;
    Some(format!(
        "{} was rendered as release `{release_name}`. If the chart names {} after a different \
         release, pass `--release-name <name>` or set `feature.preview.helm.release_name`.",
        chart.chart.display(),
        plan.target_display,
    ))
}

/// The feature a preview needs to branch `branch` on top of its engine's own: a generic branch
/// needs [`NewOperatorFeature::PreviewGenericDbBranches`]. Without it the operator's
/// `PreviewSession` CRD drops generic branch names, so the preview would keep the source
/// database's connection, and a `sync` rerun would never find the stored spec equal to its own
/// and would replace the preview every time.
fn preview_branch_feature(branch: &DatabaseBranchConfig) -> Option<NewOperatorFeature> {
    matches!(branch, DatabaseBranchConfig::Generic(_))
        .then_some(NewOperatorFeature::PreviewGenericDbBranches)
}

/// The incoming part of the preview's spec, `None` when the config turns incoming off.
///
/// A steal preview without a filter of its own gets a default one, and which one depends on the
/// operator, see [`MirrordOperatorCrd::pauses_preview_by_key`].
fn preview_incoming(
    layer_config: &LayerConfig,
    operator: &MirrordOperatorCrd,
) -> Option<PreviewIncomingConfig> {
    let key = layer_config.key.as_str();
    let mut incoming = layer_config.feature.network.incoming.clone();

    if matches!(incoming.mode, IncomingMode::Steal)
        && incoming.http_filter.is_filter_set().not()
        && operator.pauses_preview_by_key()
    {
        incoming.http_filter = HttpFilterConfig {
            header_filter: Some(format!("^{}", session_key_header_filter(key))),
            ..Default::default()
        };
    }

    PreviewIncomingConfig::from_config(&incoming, key)
}

/// Fails with [`MirrordOperatorSpec::require_feature`]'s error for the first of `branches` the
/// operator can't carry in a preview (see [`preview_branch_feature`]).
fn require_preview_branch_features(
    spec: &MirrordOperatorSpec,
    branches: &[DatabaseBranchConfig],
) -> Result<(), OperatorApiError> {
    branches
        .iter()
        .filter_map(preview_branch_feature)
        .try_for_each(|feature| spec.require_feature(feature))
}

/// Refuses, before the running preview is replaced, the branches the operator can't carry in a
/// preview (see [`preview_branch_feature`]): the inline ones, and with `resolve_request` the ones
/// a `"*"` / ids request resolves to. `mirrord preview up` and `mirrord preview sync` partition
/// their request against the same rule before they prepare, so only `mirrord preview start`
/// resolves it here, and only on an operator without `PreviewGenericDbBranches`.
async fn check_preview_branches(
    operator_api: &OperatorApi<NoClientCert>,
    layer_config: &LayerConfig,
    resolve_request: bool,
) -> CliResult<()> {
    let spec = &operator_api.operator().spec;
    let db_branches = &layer_config.feature.db_branches;
    require_preview_branch_features(spec, db_branches.inline())?;
    if let Some(request) = db_branches.split_config_request()
        && resolve_request
        && spec
            .supported_features()
            .contains(&NewOperatorFeature::PreviewGenericDbBranches)
            .not()
    {
        let response = operator_api
            .lookup_split_config_db_branches(layer_config, request)
            .await?;
        let resolved = entries_from_response(&response, layer_config.key.as_str())?;
        require_preview_branch_features(spec, &resolved.entries)?;
    }
    Ok(())
}

/// `--resource` compares against and builds from objects in the target's cluster, which the
/// CLI reaches with the user's own credentials. A management-only operator lives in a cluster
/// without the target, and an operator without `PreviewSpecResources` would drop the field
/// the files travel in and silently run the live spec: both are refused up front.
fn require_spec_resources_support(spec: &MirrordOperatorSpec) -> CliResult<()> {
    spec.require_feature(NewOperatorFeature::PreviewSpecResources)?;
    reject_management_only(spec)
}

/// Refuses a session with `sync` before the cluster changes when the operator `spec` lacks
/// `PreviewCodeSync`, when the operator is a multicluster primary that doesn't relay the sync to
/// the cluster with the preview's pod (`PreviewCodeSyncMultiCluster`), or when a `local` isn't a
/// directory. [`sync::ServiceSync::of_service`] refuses the settings of the service that a sync
/// preview can't run.
fn check_sync(sync: &sync::ServiceSync, spec: &MirrordOperatorSpec) -> CliResult<()> {
    spec.require_feature(NewOperatorFeature::PreviewCodeSync)?;

    // Previews ignore `multi_cluster`, so every preview of a primary operator is multicluster. A
    // primary relays the sync to the cluster that runs the preview's pod only from the version
    // that advertises it; an older one would take the sync and then refuse it as disabled.
    let features = spec.supported_features();
    if features.contains(&NewOperatorFeature::MultiClusterPrimary)
        && features
            .contains(&NewOperatorFeature::PreviewCodeSyncMultiCluster)
            .not()
    {
        return Err(CliError::PreviewSyncMultiCluster);
    }

    if let Some(entry) = sync.entries.iter().find(|entry| entry.local.is_dir().not()) {
        return Err(CliError::PreviewSyncLocalNotADirectory(entry.local.clone()));
    }

    Ok(())
}

fn reject_management_only(spec: &MirrordOperatorSpec) -> CliResult<()> {
    if spec.operator_namespace.is_some() {
        return Err(CliError::PreviewResourcesManagementOnly);
    }
    Ok(())
}

/// The placeholder target of a preview without a target. Sessions under one key and target
/// replace each other, and what stands in for the workload here is the config the preview came
/// from: a `mirrord preview start` config is one preview, so a rerun under the same key replaces
/// the earlier session whatever its branches are, the way editing the branches of a config with
/// a target does. `mirrord preview up` names the placeholder after the service (`up_service`),
/// so two services without a target under one key (a pg branch for `orders-db`, a redis branch
/// for `cache-db`) run side by side, and a rerun of a service with a changed branch set still
/// replaces its own earlier session. The operator only reads the kind.
fn targetless_session_target(up_service: Option<&str>) -> SessionTarget {
    SessionTarget::KubeResource(KubeResourceTarget {
        name: up_service.unwrap_or_default().to_owned(),
        ..KubeResourceTarget::targetless()
    })
}

/// Whether `target`, as `stop`, `logs` or `status` resolved it from the config or `-t`, names
/// `session`. The placeholder of a preview without a target may carry the `mirrord preview up`
/// service in its name (see [`targetless_session_target`]): a bare one, from a config without a
/// target or `-t targetless`, means every such preview under the key, while one carrying a
/// service, from `-t targetless/<service>`, means only that service's.
fn session_has_target(session: &PreviewSession, target: &SessionTarget) -> bool {
    if target.is_targetless() && target.display_name().is_empty() {
        return session.spec.target.is_targetless();
    }
    session.spec.target == *target
}

/// Splits a `-t` value into the target the config parses and the `mirrord preview up` service a
/// `targetless/<service>` value names. `Target` knows only a bare `targetless`, so `stop` and
/// `logs` give the config the bare target and match sessions with
/// [`targetless_session_target`] of the service instead.
pub(crate) fn split_targetless_service(target: &str) -> (&str, Option<&str>) {
    match target.split_once('/') {
        Some(("targetless", service)) if service.is_empty().not() => ("targetless", Some(service)),
        _ => (target, None),
    }
}

/// What `start` and `diff` refuse `--resource` and `--chart` with when there is no target.
fn manifests_need_a_target() -> CliError {
    CliError::UnsupportedTargetConfig(
        "`--resource` and `--chart` need a target workload to run the manifests against; set a \
         `target` or leave them out"
            .to_owned(),
    )
}

/// `--resource` compares the files with one workload's live pod template. A label target matches
/// pods of any number of workloads, and the placeholder of a preview without a target names none.
fn resources_target(target: &SessionTarget) -> CliResult<&KubeResourceTarget> {
    match target {
        SessionTarget::KubeResource(target) if target.is_targetless() => {
            Err(manifests_need_a_target())
        }
        SessionTarget::KubeResource(target) => Ok(target),
        SessionTarget::PodSet(_) => Err(CliError::UnsupportedTargetConfig(format!(
            "`--resource` and `--chart` do not support label target `{}`; target a single \
             workload, or leave them out",
            target.display_name()
        ))),
    }
}

/// The target's namespace: the configured one, or the kubeconfig default.
pub(crate) fn target_namespace<'a>(
    operator_api: &'a OperatorApi<NoClientCert>,
    config: &'a LayerConfig,
) -> &'a str {
    config
        .target
        .namespace
        .as_deref()
        .unwrap_or(operator_api.client().default_namespace())
}

/// Resolves a [`Target`] to a [`SessionTarget`] by fetching the target from the operator's
/// GET TargetCrd API. The operator validates the target exists and resolves the container if
/// not specified. Works for both single-cluster and multi-cluster.
///
/// Falls back to local `runtime_data` resolution if the operator didn't resolve the
/// container (backwards compatibility with older operators).
///
/// A label target is sent as written: it has no single workload for the operator to fetch,
/// and the pods it matches can each name their container differently. The operator reports
/// a selector that matches no ready pod as a failed session.
///
/// Also returns the image of the target's container, when the operator reports one.
async fn resolve_config_target(
    config_target: &Target,
    client: &kube::Client,
    namespace: Option<&str>,
) -> CliResult<(SessionTarget, Option<String>)> {
    if let Target::Label(label_target) = config_target {
        return Ok((label_session_target(label_target), None));
    }
    // A branch-only preview has no workload to look up. `start` builds its placeholder with
    // `targetless_session_target`; `stop`, `logs` and `status` get the bare one, which
    // `session_has_target` matches against every session without a target under the key.
    if matches!(config_target, Target::Targetless) {
        return Ok((SessionTarget::targetless(), None));
    }

    let ns = namespace.unwrap_or(client.default_namespace());
    let target_api: Api<TargetCrd> = Api::namespaced(client.clone(), ns);
    let target_crd = target_api
        .get(&TargetCrd::urlfied_name(config_target))
        .await
        .map_err(|e| CliError::PreviewTargetResolutionFailed(e.to_string()))?;
    let mut target = target_crd
        .spec
        .target
        .as_known()
        .map_err(|e| CliError::PreviewTargetResolutionFailed(e.to_string()))?
        .clone();

    // Older operators don't resolve the container in GET TargetCrd. Fall back to
    // querying the cluster directly so the CLI stays compatible with them.
    if target.container().is_none() {
        let runtime_data = config_target
            .runtime_data(client, namespace)
            .await
            .map_err(|e| CliError::PreviewTargetResolutionFailed(e.to_string()))?;
        target.set_container(runtime_data.container_name);
    }

    let session_target = SessionTarget::from_config(target).ok_or_else(|| {
        CliError::PreviewTargetResolutionFailed("no valid container found".to_owned())
    })?;

    Ok((session_target, target_crd.spec.image))
}

/// Builds the session target for a label target. An empty container tells the operator to
/// pick the container in each matching pod on its own.
fn label_session_target(label_target: &LabelTarget) -> SessionTarget {
    SessionTarget::PodSet(PodSetTarget::new(
        label_target.labels.clone().into_iter().collect(),
        label_target.container.clone().unwrap_or_default(),
    ))
}

/// Resolves the mirrord config of a `mirrord preview` command from `env_overrides` (the CLI
/// flags) over the process environment. With `strict_env`, only `env_overrides` are read.
async fn load_preview_config(
    mut env_overrides: HashMap<&OsStr, Cow<'_, OsStr>>,
    strict_env: bool,
    progress: &mut ProgressTracker,
) -> CliResult<LayerConfig> {
    let mut subtask = progress.subtask("loading configuration");

    if strict_env {
        keep_connection_envs(&mut env_overrides, |name| std::env::var_os(name));
    }
    let mut cfg_context = ConfigContext::default()
        .override_envs(env_overrides)
        .strict_env(strict_env);

    let mut config = crate::util::resolve_layer_config(&mut cfg_context)
        .await
        .inspect_err(|_| {
            subtask.failure(None);
        })?;

    let result = config.verify_for_preview_env(&mut cfg_context);
    for warning in cfg_context.into_warnings() {
        subtask.warning(&warning);
    }
    result?;

    subtask.success(Some("configuration loaded"));

    Ok(config)
}

/// Variables a strict config load (`mirrord preview down`, `mirrord preview wake`) still takes
/// from the environment. They decide only how the CLI reaches the operator, never what the
/// command acts on, and under an operator login, which ignores the kubeconfig's TLS settings,
/// they are the only way to accept the operator's certificate.
const CONNECTION_ENVS: [&str; 1] = ["MIRRORD_ACCEPT_INVALID_CERTIFICATES"];

/// Adds each of [`CONNECTION_ENVS`] that `lookup` finds to `overrides`, unless the command set it.
fn keep_connection_envs(
    overrides: &mut HashMap<&OsStr, Cow<'_, OsStr>>,
    lookup: impl Fn(&str) -> Option<OsString>,
) {
    for name in CONNECTION_ENVS {
        if let Some(value) = lookup(name) {
            overrides
                .entry(OsStr::new(name))
                .or_insert(Cow::Owned(value));
        }
    }
}

#[derive(Clone, Copy)]
enum KeyMatcher<'a> {
    Simple(&'a str),
    Glob(&'a str),
    Any,
}

impl KeyMatcher<'_> {
    fn as_str(&self) -> &str {
        match self {
            Self::Simple(key) => key,
            Self::Glob(key) => key,
            Self::Any => "<any>",
        }
    }

    async fn list_matching_sessions(
        self,
        api: &Api<PreviewSession>,
    ) -> CliResult<Vec<PreviewSession>> {
        let sessions = match self {
            Self::Simple(key) => {
                let key_label = EnvKey::to_hashed_label_value(key);

                // Older CLIs stored the raw key in this label, so when the raw key is a valid label
                // value we include both forms in a set selector. Invalid raw keys must not be
                // included in the selector: the API server rejects selectors
                // containing invalid label values instead of treating them as
                // non-matching values. Those keys can only match sessions
                // created by newer CLIs, since older CLIs could not create resources with invalid
                // label values in the first place.
                let label_selector = if EnvKey::is_valid_kubernetes_label_value(key) {
                    format!("{PREVIEW_SESSION_KEY_LABEL} in ({key},{key_label})")
                } else {
                    format!("{PREVIEW_SESSION_KEY_LABEL}={key_label}")
                };

                api.list(&ListParams {
                    label_selector: Some(label_selector),
                    ..Default::default()
                })
                .await
                .map(|sessions| sessions.items)
            }
            Self::Any => api
                .list(&ListParams::default())
                .await
                .map(|sessions| sessions.items),
            Self::Glob(glob) => {
                let pattern = Pattern::new(glob).map_err(|error| {
                    CliError::PreviewListFailed(format!("invalid key glob `{glob}`: {error}"))
                })?;

                api.list(&ListParams::default()).await.map(|sessions| {
                    sessions
                        .items
                        .into_iter()
                        .filter(|session| pattern.matches(&session.spec.key))
                        .collect()
                })
            }
        };

        sessions.map_err(|error| CliError::PreviewListFailed(error.to_string()))
    }
}

/// Resolves the configured secret mounts. The raw file contents go into `secret_values` keyed
/// `k0`, `k1`, ... for the operator's `previewsecretmounts` endpoint; the returned per-file
/// references (path + `Secret` key) go on the `PreviewSession` spec. The `Secret` name is in
/// neither - the operator derives it from the session name.
fn resolve_secret_mounts(
    mounts: Vec<ConfigMount>,
    secret_values: &mut BTreeMap<String, ByteString>,
) -> CliResult<Vec<PreviewSecretMountFile>> {
    let mut files = Vec::with_capacity(mounts.len());

    for (index, mount) in mounts.into_iter().enumerate() {
        let resolved = mount.resolve()?;
        let key = format!("k{index}");

        // `resolve` hands back verbatim UTF-8 for text and base64 for binary; the Secret needs the
        // raw bytes either way, and Kubernetes base64-encodes them again on the wire.
        let bytes = match resolved.r#type {
            Some(ConfigMountType::Binary) => BASE64_STANDARD
                .decode(resolved.payload.unwrap_or_default())
                .map_err(|error| {
                    CliError::PreviewSecretMountFailed(format!("decoding {key}: {error}"))
                })?,
            _ => resolved.payload.unwrap_or_default().into_bytes(),
        };

        secret_values.insert(key.clone(), ByteString(bytes));
        files.push(PreviewSecretMountFile {
            path: resolved.mount_at,
            secret_key: key,
        });
    }

    Ok(files)
}

/// Resolves the TLS delivery settings a preview honors. The operator makes the TLS connection
/// to the preview pod, so a local client certificate and its key are read here and stored in
/// `secret_values` for the session's Secret; the CR only names their keys. With
/// `client_cert_source: target` the files stay in the cluster and the CR carries their
/// in-container paths for the operator to read. Also returns a warning for every configured
/// setting a preview cannot honor.
fn resolve_tls_delivery(
    config: Option<&LocalTlsDelivery>,
    secret_values: &mut BTreeMap<String, ByteString>,
    operator: &MirrordOperatorSpec,
) -> CliResult<(Option<PreviewTlsDelivery>, Vec<String>)> {
    let Some(config) = config else {
        return Ok((None, Vec::new()));
    };

    // Previews deliver over TLS even when exec would ignore these fields for TCP.
    if config.client_cert.is_some() != config.client_key.is_some() {
        return Err(ConfigError::Conflict(
            ".feature.network.incoming.tls_delivery.client_cert and \
             .feature.network.incoming.tls_delivery.client_key must be set together"
                .to_owned(),
        )
        .into());
    }
    // Exec skips a target source with no files under `protocol: tcp`, because it
    // never opens TLS. A preview still does, and would otherwise start with no
    // client certificate for the operator to present.
    if config.client_cert_source == TlsClientCertSource::Target && config.client_cert.is_none() {
        return Err(ConfigError::Conflict(
            ".feature.network.incoming.tls_delivery.client_cert_source is `target` \
             but .feature.network.incoming.tls_delivery.client_cert and \
             .feature.network.incoming.tls_delivery.client_key are not set"
                .to_owned(),
        )
        .into());
    }
    if config.client_cert.is_some() || config.server_name.is_some() {
        operator.require_feature(NewOperatorFeature::PreviewTlsDelivery)?;
    }
    if config.client_cert_source == TlsClientCertSource::Target {
        operator.require_feature(NewOperatorFeature::PreviewTlsClientAuthFromTarget)?;
    }

    let mut warnings = Vec::new();
    if config.protocol == TlsDeliveryProtocol::Tcp {
        warnings.push(
            "`feature.network.incoming.tls_delivery.protocol: tcp` does not apply to previews: \
            the operator always delivers stolen TLS traffic to the preview pod over TLS"
                .to_owned(),
        );
    }
    if config.trust_roots.is_some() || config.server_cert.is_some() {
        warnings.push(
            "`feature.network.incoming.tls_delivery.trust_roots` and `server_cert` do not apply \
            to previews: the operator does not verify the preview pod's certificate"
                .to_owned(),
        );
    }
    if config.client_identities.is_empty().not() {
        warnings.push(
            "`feature.network.incoming.tls_delivery.client_identities` does not apply to \
            previews: the operator presents only `client_cert` to the preview pod"
                .to_owned(),
        );
    }

    let mut client_auth = None;
    let mut client_auth_from_target = None;
    match (
        config.client_cert.as_deref(),
        config.client_key.as_deref(),
        config.client_cert_source,
    ) {
        (Some(cert), Some(key), TlsClientCertSource::Local) => {
            secret_values.insert(
                PreviewTlsClientAuth::CERT_SECRET_KEY.to_owned(),
                ByteString(read_tls_client_auth_file(cert)?),
            );
            secret_values.insert(
                PreviewTlsClientAuth::KEY_SECRET_KEY.to_owned(),
                ByteString(read_tls_client_auth_file(key)?),
            );
            client_auth = Some(PreviewTlsClientAuth {
                cert_secret_key: PreviewTlsClientAuth::CERT_SECRET_KEY.to_owned(),
                key_secret_key: PreviewTlsClientAuth::KEY_SECRET_KEY.to_owned(),
            });
        }
        // Config paths come from JSON, so they are UTF-8 and the lossy conversion is exact.
        (Some(cert), Some(key), TlsClientCertSource::Target) => {
            client_auth_from_target = Some(PreviewTlsClientAuthFromTarget {
                cert_path: cert.to_string_lossy().into_owned(),
                key_path: key.to_string_lossy().into_owned(),
            });
        }
        // Pairing was checked above, including for TCP configuration.
        _ => {}
    }

    let tls_delivery = PreviewTlsDelivery {
        server_name: config.server_name.clone(),
        client_auth,
        client_auth_from_target,
    };
    // Nothing to honor: leave the CR identical to what older CLIs send.
    let tls_delivery = (tls_delivery != PreviewTlsDelivery::default()).then_some(tls_delivery);

    Ok((tls_delivery, warnings))
}

fn read_tls_client_auth_file(path: &Path) -> CliResult<Vec<u8>> {
    std::fs::read(path).map_err(|error| CliError::PreviewTlsClientAuthFile {
        path: path.to_path_buf(),
        error,
    })
}

/// Connects to the operator, validates the license and checks that the operator supports
/// preview environments and every feature in `required` that the command needs on top of them,
/// then returns the operator API and a `PreviewSession` API handle scoped to the appropriate
/// namespace(s).
async fn create_preview_api(
    config: &LayerConfig,
    all_namespaces: bool,
    required: &[NewOperatorFeature],
    progress: &ProgressTracker,
    analytics: &mut AnalyticsReporter,
) -> CliResult<(OperatorApi<NoClientCert>, Api<PreviewSession>)> {
    let mut subtask = progress.subtask("connecting to operator");

    let operator_api = OperatorApi::try_new(config, analytics, progress)
        .await?
        .ok_or_else(|| {
            subtask.failure(None);
            CliError::OperatorNotInstalled
        })?;

    operator_api.check_license_validity(progress)?;

    if let Err(error) = std::iter::once(NewOperatorFeature::PreviewEnv)
        .chain(required.iter().copied())
        .try_for_each(|feature| operator_api.operator().spec.require_feature(feature))
    {
        subtask.failure(None);
        if let OperatorApiError::LocalFeatureNotLicensed { feature, .. } = &error {
            report_local_feature_gate(operator_api, *feature, config, progress, analytics).await;
        }
        return Err(error.into());
    }

    let client = operator_api
        .preview_session_client()
        .inspect_err(|_| subtask.failure(None))?;

    subtask.success(Some("connected to operator"));

    let api = if all_namespaces {
        Api::all(client)
    } else {
        Api::namespaced(client, &preview_namespace(&operator_api, config))
    };

    Ok((operator_api, api))
}

/// Refuses what a preview reads from the cluster itself while `operator_api` reaches the operator
/// through an SSO login, whose URL serves only the operator's API: the live objects that
/// manifest files are compared with, and the branch databases, whose resources the operator does
/// not serve yet. Runs before an existing session is replaced, so the running preview stays.
fn refuse_under_login(
    operator_api: &OperatorApi<NoClientCert>,
    layer_config: &LayerConfig,
    sources: &ManifestSources,
) -> CliResult<()> {
    let Some(url) = operator_api.login_url() else {
        return Ok(());
    };
    let feature = if sources.is_empty().not() {
        "manifest files (`--resource`, `--chart`)"
    } else if layer_config.feature.db_branches.is_empty().not() {
        "database branches (`feature.db_branches`)"
    } else {
        return Ok(());
    };
    Err(CliError::PreviewNeedsKubeconfig {
        feature,
        url: url.to_owned(),
    })
}

/// Resolves the namespace a preview session and its resources live in.
///
/// First match wins:
/// - the operator's own namespace (management-only / centralized operators)
/// - the target's namespace from the mirrord config
/// - the kubeconfig default namespace
fn preview_namespace(operator_api: &OperatorApi<NoClientCert>, config: &LayerConfig) -> String {
    operator_api
        .operator()
        .spec
        .operator_namespace
        .as_deref()
        .or(config.target.namespace.as_deref())
        .unwrap_or_else(|| operator_api.client().default_namespace())
        .to_owned()
}

/// Reads the preview's pod output through the operator's `logs` subresource.
///
/// The single read path for every failure: the operator answers from the tail it stored when
/// it gave up on the session, or tails the pods live when it has not stored one yet. Reading
/// the CR's own `failureLogs` instead would race the operator, which stores that tail on a
/// later reconcile than the one that marks the session failed.
///
/// Best-effort by design: this runs while a start is already failing, so an operator without
/// the route, a lost connection, or pods that are simply gone all resolve to no logs rather
/// than replacing the failure the user actually needs to see.
async fn fetch_preview_logs(
    client: &Client,
    namespace: &str,
    session_name: &str,
) -> Result<Vec<PreviewPodLogs>, kube::Error> {
    Api::<PreviewEnv>::namespaced(client.clone(), namespace)
        .get_subresource("logs", session_name)
        .await
        .map(|view: PreviewEnv| view.status.map(|status| status.logs).unwrap_or_default())
}

/// Temporal queue ids `config` asks to mirror. Preview start has no queue split view, so `*`
/// stays `*` and the warning names that instead of the operator-resolved queue.
fn temporal_mirror_requested(config: &SplitQueuesConfig) -> Vec<String> {
    config
        .of_kind(QueueKind::Temporal)
        .filter(|split| split.queue_mode == QueueMode::Mirror)
        .map(|split| split.queue_id.to_owned())
        .collect()
}

/// The best-effort form, for the paths that are already reporting a different failure.
///
/// A start that is going to fail anyway must not have its own error replaced by one about
/// reading logs, so an unreachable route, a lost connection, or pods that are simply gone all
/// resolve to no logs here. `mirrord preview logs` does NOT use this: there, a failed read is
/// the only thing worth saying.
async fn fetch_preview_logs_best_effort(
    client: &Client,
    namespace: &str,
    session_name: &str,
) -> Vec<PreviewPodLogs> {
    fetch_preview_logs(client, namespace, session_name)
        .await
        .inspect_err(|error| tracing::debug!(%error, "failed to read preview pod logs"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mirrord_config::{
        feature::network::incoming::tls_delivery::LocalClientIdentity,
        target::deployment::DeploymentTarget,
    };
    use mirrord_operator::crd::{
        SessionAuthMethod,
        preview::{PreviewSessionOwner, PreviewSyncConfig, PreviewSyncEntry},
    };
    use rstest::rstest;

    use super::*;

    /// A preview without a target sends nothing only a pod could use: `mirrord up` turns
    /// `auto_queue_splitting` on whenever the operator advertises `PreviewAutoQueueSplitting`,
    /// and that flag goes with the queue splits, otherwise the operator would split queues by
    /// default for a preview with no pod to consume them. The env, replicas and labels the
    /// config check reports as ignored go too, so the CR matches what the user was told.
    #[test]
    fn targetless_preview_never_asks_for_auto_queue_splitting() {
        let mut layer_config = LayerConfig::resolve(&mut ConfigContext::default().strict_env(true))
            .expect("the default config is valid");
        layer_config.feature.kafka_branch = true;
        layer_config.feature.preview.image = Some("myapp:v2".to_owned());
        layer_config.feature.preview.replicas = 3;
        layer_config.feature.env.r#override =
            Some(HashMap::from([("A".to_owned(), "b".to_owned())]));
        let mut auto_queue_splitting = true;

        drop_pod_settings(&mut layer_config, &mut auto_queue_splitting);

        assert!(!auto_queue_splitting);
        assert!(!layer_config.feature.kafka_branch);
        assert_eq!(layer_config.feature.preview.image, None);
        assert!(!layer_config.feature.split_queues.is_set());
        assert!(layer_config.feature.preview.secret_mounts.is_empty());
        assert!(layer_config.feature.preview.config_mounts.is_empty());
        // What the CR gets from each of them.
        assert_eq!(
            PreviewEnvVarsConfig::from_config(&layer_config.feature.env).expect("no env file"),
            None
        );
        assert_eq!(
            layer_config.feature.preview.replicas,
            PreviewSessionSpec::default_replicas()
        );
        assert_eq!(
            PreviewLabelFilter::from_config(&layer_config.feature.preview.labels),
            None
        );
    }

    /// `preview diff -t targetless --resource m.yaml` takes the placeholder from
    /// `resolve_config_target`, and the placeholder names no workload to compare the manifests
    /// with, so it is refused with the same error `start` gives, instead of being looked up as a
    /// `Targetless` named `""` on the API server.
    #[test]
    fn manifests_are_refused_without_a_target() {
        for target in [
            SessionTarget::targetless(),
            targetless_session_target(Some("orders-db")),
        ] {
            let error = resources_target(&target).expect_err("no workload to compare with");
            assert_eq!(error.to_string(), manifests_need_a_target().to_string());
        }
    }

    /// The placeholder stands for the config, not for its branch set: `preview start -k K` with
    /// a pg branch, then again with pg and redis, replaces the first session instead of leaving
    /// it running until its TTL with the same pg branch. A `mirrord preview up` service has its
    /// own placeholder, so two services without a target coexist under one key while a service
    /// with a changed branch set replaces only itself.
    #[test]
    fn targetless_placeholder_stands_for_the_config_not_its_branches() {
        let start = targetless_session_target(None);
        let orders = targetless_session_target(Some("orders-db"));
        let cache = targetless_session_target(Some("cache-db"));

        assert!(start.is_targetless() && orders.is_targetless() && cache.is_targetless());
        assert_eq!(start, SessionTarget::targetless());
        assert_eq!(start, targetless_session_target(None));
        assert_eq!(orders, targetless_session_target(Some("orders-db")));
        assert_ne!(orders, cache);
        assert_ne!(orders, start);
    }

    /// `preview stop -t targetless` (or a config with `target: "targetless"`) names no `mirrord
    /// preview up` service, so it means every preview without a target under the key, while
    /// `-t targetless/<service>` means only that service's, and a workload target still matches
    /// only its own sessions.
    #[test]
    fn a_bare_targetless_target_matches_every_session_without_a_target() {
        let mut session = session(
            &sync_spec(),
            PreviewSessionPhase::Ready,
            "2026-10-30T01:00:00Z",
        );
        let workload = session.spec.target.clone();
        session.spec.target = targetless_session_target(Some("orders-db"));

        assert_eq!(session.spec.target.to_string(), "targetless/orders-db");
        assert_eq!(
            split_targetless_service("targetless/orders-db"),
            ("targetless", Some("orders-db"))
        );
        assert_eq!(split_targetless_service("targetless"), ("targetless", None));
        assert_eq!(
            split_targetless_service("deployment/orders"),
            ("deployment/orders", None)
        );
        assert!(session_has_target(&session, &SessionTarget::targetless()));
        assert!(session_has_target(&session, &session.spec.target.clone()));
        assert!(!session_has_target(
            &session,
            &targetless_session_target(Some("cache-db"))
        ));
        assert!(!session_has_target(&session, &workload));

        session.spec.target = workload.clone();
        assert!(!session_has_target(&session, &SessionTarget::targetless()));
        assert!(session_has_target(&session, &workload));
    }

    /// A sync session of the key `pr-123` with `spec`'s settings, in `phase`, whose TTL runs out
    /// at `expires_at`.
    fn session(
        spec: &PreviewSessionSpec,
        phase: PreviewSessionPhase,
        expires_at: &str,
    ) -> PreviewSession {
        let mut session = PreviewSession::new("deployment-app-pr-123-a1b2c3d4", spec.clone());
        session.status = Some(
            serde_json::from_value(serde_json::json!({
                "phase": phase,
                "startedAt": "2026-10-30T00:00:00Z",
                "expiresAt": expires_at,
                "sync": { "image": "app:v1" },
            }))
            .unwrap(),
        );
        session
    }

    fn sync_spec() -> PreviewSessionSpec {
        serde_json::from_value(serde_json::json!({
            "image": "",
            "key": "pr-123",
            "target": {
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": "app",
                "container": "app",
            },
            "ttlSecs": 3600,
            "sync": {
                "entries": [{ "remote": "/app" }],
                "run": { "command": ["npm", "run", "dev"] },
            },
        }))
        .unwrap()
    }

    /// A sync session is reused only when it is the one live session under the key and target,
    /// has the same settings and has enough of its TTL left, so that a run with changed settings,
    /// or a session that is gone, failed, ambiguous or about to expire, gets a fresh session. A
    /// session without an image of its own must also run the image that the target names now, or
    /// a rerun after the target moved to a new image would keep the old one. The host that a
    /// session is shared on isn't a setting of the run, so it doesn't keep a rerun from reusing
    /// the session. With secret mounts, the operator can't tell whether the session's Secret
    /// holds the current files, so the session is replaced.
    #[test]
    fn only_a_live_session_with_the_same_settings_is_reused() {
        let spec = sync_spec();
        let now: Timestamp = "2026-10-30T00:30:00Z".parse().unwrap();
        let in_an_hour = "2026-10-30T01:30:00Z";
        let ready = session(&spec, PreviewSessionPhase::Ready, in_an_hour);
        let reusable = |sessions: &[PreviewSession], secret_mounts| {
            reusable_session(sessions, &spec, Some("app:v1"), secret_mounts, now).is_some()
        };

        assert!(reusable(std::slice::from_ref(&ready), false));
        assert!(reusable(
            &[session(&spec, PreviewSessionPhase::Idle, in_an_hour)],
            false
        ));
        assert!(reusable(std::slice::from_ref(&ready), true).not());

        // The target moved to another image, or its image is unknown, or the operator hasn't
        // written which image the session runs yet.
        for target_image in [Some("app:v2"), None] {
            assert!(
                reusable_session(
                    std::slice::from_ref(&ready),
                    &spec,
                    target_image,
                    false,
                    now
                )
                .is_none()
            );
        }
        assert!(
            reusable(
                &[PreviewSession::new(
                    "deployment-app-pr-123-a1b2c3d4",
                    spec.clone()
                )],
                false
            )
            .not()
        );
        assert!(
            reusable(
                &[session(&spec, PreviewSessionPhase::Failed, in_an_hour)],
                false
            )
            .not()
        );
        assert!(reusable(&[ready.clone(), ready.clone()], false).not());
        assert!(reusable(&[], false).not());

        let mut deleting = ready.clone();
        deleting.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(now));
        assert!(reusable(&[deleting], false).not());

        // The operator writes the host that it shares a session on into the status, and a
        // session that replaced another one carries the replaced session's host in its spec,
        // while the spec of a rerun asks for none.
        let mut shared = ready.clone();
        if let Some(status) = shared.status.as_mut() {
            status.share_host = Some("pr-123-abc.preview.example.com".to_owned());
        }
        assert!(reusable(std::slice::from_ref(&shared), false));
        shared.spec.share_host = Some("pr-123-abc.preview.example.com".to_owned());
        assert!(reusable(&[shared], false));

        // The operator's preview session route records who created the session; the CLI's spec
        // never names an owner, so the record keeps no rerun from reusing the session.
        let mut owned = ready.clone();
        owned.spec.owner = Some(PreviewSessionOwner {
            username: "dev@example.com".to_owned(),
            groups: vec!["developers".to_owned()],
            extra: Default::default(),
            auth_method: Some(SessionAuthMethod::Sso),
        });
        assert!(reusable(&[owned], false));

        let mut changed = sync_spec();
        changed.ttl_secs = 7200;
        assert!(
            reusable(
                &[session(&changed, PreviewSessionPhase::Ready, in_an_hour)],
                false
            )
            .not()
        );

        for expires_at in ["2026-10-30T00:00:00Z", "2026-10-30T00:32:00Z"] {
            assert!(
                reusable(
                    &[session(&spec, PreviewSessionPhase::Ready, expires_at)],
                    false
                )
                .not()
            );
        }
    }

    /// `mirrord preview down` and `wake` read no mirrord config from the environment, but still
    /// accept the operator's certificate when `MIRRORD_ACCEPT_INVALID_CERTIFICATES` says so: under
    /// an operator login nothing else can. A value the command set itself wins, and no other
    /// variable comes through.
    #[test]
    fn strict_loads_keep_only_the_connection_envs() {
        let env = |name: &str| {
            matches!(
                name,
                "MIRRORD_ACCEPT_INVALID_CERTIFICATES" | "MIRRORD_TARGET"
            )
            .then(|| OsString::from("true"))
        };

        let mut overrides = HashMap::new();
        keep_connection_envs(&mut overrides, env);
        assert_eq!(
            overrides.get(OsStr::new("MIRRORD_ACCEPT_INVALID_CERTIFICATES")),
            Some(&Cow::Owned(OsString::from("true")))
        );
        assert!(!overrides.contains_key(OsStr::new("MIRRORD_TARGET")));

        let mut set_by_command = HashMap::from([(
            OsStr::new("MIRRORD_ACCEPT_INVALID_CERTIFICATES"),
            Cow::Borrowed(OsStr::new("false")),
        )]);
        keep_connection_envs(&mut set_by_command, env);
        assert_eq!(
            set_by_command.get(OsStr::new("MIRRORD_ACCEPT_INVALID_CERTIFICATES")),
            Some(&Cow::Borrowed(OsStr::new("false")))
        );
    }

    /// The creation timeout of a session with `sync` measures time without progress: it doesn't
    /// run while the preview pod is busy, such as while `prepare` runs, and each report of progress
    /// starts it again.
    #[tokio::test(start_paused = true)]
    async fn the_creation_timeout_counts_time_without_progress() {
        let timeout = Duration::from_secs(60);
        let mut deadline = ProgressDeadline::new(timeout);
        let expires_within = async |deadline: &ProgressDeadline, within: Duration| {
            tokio::time::timeout(within, deadline.expired())
                .await
                .is_ok()
        };

        tokio::time::advance(Duration::from_secs(50)).await;
        deadline.on_activity(&sync::SyncActivity {
            busy: true,
            progress: 1,
            ..Default::default()
        });
        // A long `prepare`: no timeout at all while it runs.
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(
            expires_within(&deadline, Duration::from_secs(600))
                .await
                .not()
        );

        deadline.on_activity(&sync::SyncActivity {
            busy: false,
            progress: 2,
            ..Default::default()
        });
        assert!(
            expires_within(&deadline, Duration::from_secs(59))
                .await
                .not()
        );
        deadline.on_progress();
        assert!(
            expires_within(&deadline, Duration::from_secs(59))
                .await
                .not()
        );
        assert!(expires_within(&deadline, Duration::from_secs(61)).await);
    }

    /// The operator rebuilds the config target from the session target. A label target with no
    /// container must come back with no container, so each matching pod picks its own instead
    /// of all pods being required to have a container the user never named.
    #[test]
    fn label_target_without_container_reaches_the_operator_unchanged() {
        let label_target = LabelTarget {
            labels: BTreeMap::from([("app".to_owned(), "checkout".to_owned())]),
            container: None,
        };

        assert_eq!(
            label_session_target(&label_target).into_config(),
            Some(Target::Label(label_target))
        );
    }

    fn operator(supports_tls: bool) -> MirrordOperatorSpec {
        if supports_tls {
            operator_with(&[NewOperatorFeature::PreviewTlsDelivery])
        } else {
            operator_with(&[])
        }
    }

    /// The strict default filter goes only to operators that still pause the preview with it. An
    /// older one, on any cluster, gets the documented filter, whose text it compares with the
    /// local session's.
    #[rstest]
    #[case::old_operator("3.249.0", None, None, OLD_DEFAULT_FILTER)]
    #[case::new_operator("3.250.0", None, None, STRICT_DEFAULT_FILTER)]
    #[case::new_clusters("3.250.0", Some(vec![Some("3.250.0")]), None, STRICT_DEFAULT_FILTER)]
    #[case::one_old_cluster(
        "3.250.0",
        Some(vec![Some("3.250.0"), Some("3.249.0")]),
        None,
        OLD_DEFAULT_FILTER
    )]
    #[case::unreachable_cluster("3.250.0", Some(vec![None]), None, OLD_DEFAULT_FILTER)]
    #[case::clusters_not_checked_yet("3.250.0", Some(vec![]), None, OLD_DEFAULT_FILTER)]
    #[case::own_filter_old_operator("3.249.0", None, Some("^x-user: me$"), "^x-user: me$")]
    #[case::own_filter_new_operator("3.250.0", None, Some("^x-user: me$"), "^x-user: me$")]
    fn default_filter_depends_on_the_operator_version(
        #[case] operator_version: &str,
        #[case] clusters: Option<Vec<Option<&str>>>,
        #[case] own_filter: Option<&str>,
        #[case] expected: &str,
    ) {
        let mut spec = operator_with(if clusters.is_some() {
            &[NewOperatorFeature::MultiClusterPrimary]
        } else {
            &[]
        });
        spec.operator_version = operator_version.parse().unwrap();
        let mut operator = MirrordOperatorCrd::new("operator", spec);
        operator.status = clusters.map(|clusters| {
            let clusters = clusters
                .iter()
                .enumerate()
                .map(|(index, version)| {
                    let (result, details) = match version {
                        Some(version) => {
                            ("connected", serde_json::json!({"operatorVersion": version}))
                        }
                        None => ("error", serde_json::json!({"message": "timed out"})),
                    };
                    serde_json::json!({
                        "name": format!("cluster-{index}"),
                        "lastCheck": "2026-01-01T00:00:00.000000Z",
                        result: details,
                    })
                })
                .collect::<Vec<_>>();
            serde_json::from_value(serde_json::json!({
                "sessions": [],
                "connected_clusters": clusters,
            }))
            .unwrap()
        });
        let mut config = LayerConfig::resolve(&mut ConfigContext::default()).unwrap();
        config.key = EnvKey::Provided("pr-1".to_owned());
        config.feature.network.incoming.mode = IncomingMode::Steal;
        config.feature.network.incoming.http_filter.header_filter =
            own_filter.map(ToOwned::to_owned);

        let filter = preview_incoming(&config, &operator)
            .and_then(|incoming| incoming.http_filter)
            .expect("a steal preview always has a filter");
        let filter: HttpFilterConfig = serde_json::from_str(&filter).unwrap();

        assert_eq!(filter.header_filter.as_deref(), Some(expected));
    }

    /// The default filters of a preview with the key `pr-1`.
    const OLD_DEFAULT_FILTER: &str = "^baggage: .*mirrord-session=pr-1.*$";
    const STRICT_DEFAULT_FILTER: &str = r"^baggage: (?:.*,)?\s*mirrord-session=pr-1\s*(?:$|[,;])";

    /// An operator supporting previews plus the given features.
    fn operator_with(extra_features: &[NewOperatorFeature]) -> MirrordOperatorSpec {
        let mut features = vec![NewOperatorFeature::PreviewEnv];
        features.extend_from_slice(extra_features);
        serde_json::from_value(serde_json::json!({
            "operator_version": "3.211.0",
            "default_namespace": "default",
            "supported_features": features,
            "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
        }))
        .unwrap()
    }

    fn config_with_sources(
        spec_resources: &[&str],
        helm: Option<PreviewHelmConfig>,
    ) -> LayerConfig {
        let mut config = LayerConfig::resolve(&mut ConfigContext::default()).unwrap();
        config.feature.preview.spec_resources = spec_resources.iter().map(PathBuf::from).collect();
        config.feature.preview.helm = helm;
        config.target.path = Some(Target::Deployment(DeploymentTarget {
            deployment: "app".to_owned(),
            container: None,
        }));
        config
    }

    /// `--chart` with its `--values` and `--release-name` stands in for the config's `helm`
    /// block as a whole, like `--resource` does for `spec_resources`, and each source is
    /// replaced on its own: a `--chart` on the command line keeps the config's manifest files.
    #[test]
    fn command_line_sources_replace_the_config_per_source() {
        let config_helm = PreviewHelmConfig {
            chart: PathBuf::from("./config-chart"),
            values: vec![PathBuf::from("./config-values.yaml")],
            release_name: Some("config-release".to_owned()),
        };

        let mut config = config_with_sources(&["./k8s/"], Some(config_helm.clone()));
        let sources = manifest_sources(ManifestSourceArgs::default(), &mut config);
        assert_eq!(
            sources,
            ManifestSources {
                paths: vec![PathBuf::from("./k8s/")],
                chart: Some(PreviewHelmConfig {
                    chart: PathBuf::from("./config-chart"),
                    values: vec![PathBuf::from("./config-values.yaml")],
                    release_name: Some("config-release".to_owned()),
                }),
            }
        );
        assert_eq!(sources.label(), "./k8s/, ./config-chart");
        assert!(config.feature.preview.spec_resources.is_empty());
        assert_eq!(config.feature.preview.helm, None);

        let mut config = config_with_sources(&["./k8s/"], Some(config_helm));
        let sources = manifest_sources(
            ManifestSourceArgs {
                resources: vec![],
                chart: Some(PathBuf::from("./pr-chart")),
                values: vec![],
                release_name: None,
            },
            &mut config,
        );
        assert_eq!(
            sources,
            ManifestSources {
                paths: vec![PathBuf::from("./k8s/")],
                chart: Some(PreviewHelmConfig {
                    chart: PathBuf::from("./pr-chart"),
                    values: vec![],
                    release_name: None,
                }),
            }
        );
        assert_eq!(
            chart_release_name(sources.chart.as_ref().unwrap(), &config),
            Some("app")
        );
    }

    /// An operator without `PreviewSpecResources` would have the API server prune
    /// `spec.specResources` from the session and run the live spec, silently ignoring the
    /// user's files. The CLI refuses instead.
    #[test]
    fn old_operator_refuses_resource_instead_of_ignoring_it() {
        let error = require_spec_resources_support(&operator(false)).unwrap_err();
        assert!(
            matches!(&error, CliError::FeatureNotSupportedInOperatorError { feature, .. } if *feature == NewOperatorFeature::PreviewSpecResources.to_string()),
            "{error}"
        );

        let mut supported: MirrordOperatorSpec = serde_json::from_value(serde_json::json!({
            "operator_version": "3.213.0",
            "default_namespace": "default",
            "supported_features": [NewOperatorFeature::PreviewEnv, NewOperatorFeature::PreviewSpecResources],
            "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
        }))
        .unwrap();
        assert!(require_spec_resources_support(&supported).is_ok());

        supported.operator_namespace = Some("mirrord".to_owned());
        assert!(matches!(
            require_spec_resources_support(&supported),
            Err(CliError::PreviewResourcesManagementOnly)
        ));
    }

    /// `check_sync` refuses each setting that its doc lists, before the cluster changes.
    #[test]
    fn sync_is_refused_where_it_cannot_work() {
        let local = tempfile::tempdir().unwrap();
        let sync = |local: PathBuf| sync::ServiceSync {
            entries: vec![SyncEntry {
                local,
                remote: "/app".to_owned(),
                ignore: Vec::new(),
            }],
            config: PreviewSyncConfig {
                entries: vec![PreviewSyncEntry {
                    remote: "/app".to_owned(),
                }],
                run: None,
                prepare: None,
            },
        };
        let existing_dir = sync(local.path().to_owned());
        let supported = operator_with(&[NewOperatorFeature::PreviewCodeSync]);

        assert!(check_sync(&existing_dir, &supported).is_ok());

        let error = check_sync(&existing_dir, &operator(false)).unwrap_err();
        assert!(
            matches!(&error, CliError::FeatureNotSupportedInOperatorError { feature, .. } if *feature == NewOperatorFeature::PreviewCodeSync.to_string()),
            "{error}"
        );

        let old_primary = operator_with(&[
            NewOperatorFeature::PreviewCodeSync,
            NewOperatorFeature::MultiClusterPrimary,
        ]);
        assert!(matches!(
            check_sync(&existing_dir, &old_primary),
            Err(CliError::PreviewSyncMultiCluster)
        ));

        let primary = operator_with(&[
            NewOperatorFeature::PreviewCodeSync,
            NewOperatorFeature::MultiClusterPrimary,
            NewOperatorFeature::PreviewCodeSyncMultiCluster,
        ]);
        assert!(check_sync(&existing_dir, &primary).is_ok());

        assert!(matches!(
            check_sync(&sync(local.path().join("missing")), &supported),
            Err(CliError::PreviewSyncLocalNotADirectory(_))
        ));
    }

    #[test]
    fn old_operator_rejects_tls_before_reading_credentials() {
        for config in [
            LocalTlsDelivery {
                client_cert: Some(PathBuf::from("/missing.pem")),
                client_key: Some(PathBuf::from("/missing.key")),
                ..Default::default()
            },
            LocalTlsDelivery {
                server_name: Some("app.example".to_owned()),
                ..Default::default()
            },
        ] {
            let mut values = BTreeMap::new();
            let error =
                resolve_tls_delivery(Some(&config), &mut values, &operator(false)).unwrap_err();
            assert!(
                matches!(error, CliError::FeatureNotSupportedInOperatorError { feature, .. } if feature == NewOperatorFeature::PreviewTlsDelivery.to_string())
            );
            assert!(values.is_empty());
        }
    }

    #[test]
    fn old_operator_accepts_preview_without_tls_overrides() {
        for config in [
            None,
            Some(LocalTlsDelivery::default()),
            Some(LocalTlsDelivery {
                protocol: TlsDeliveryProtocol::Tcp,
                ..Default::default()
            }),
        ] {
            let mut values = BTreeMap::new();
            let (delivery, _) =
                resolve_tls_delivery(config.as_ref(), &mut values, &operator(false)).unwrap();
            assert!(delivery.is_none());
            assert!(values.is_empty());
        }
    }

    #[test]
    fn preview_rejects_incomplete_credentials_even_with_tcp() {
        for protocol in [TlsDeliveryProtocol::Tcp, TlsDeliveryProtocol::Tls] {
            for cert_only in [true, false] {
                let config = LocalTlsDelivery {
                    protocol: protocol.clone(),
                    client_cert: cert_only.then(|| PathBuf::from("/missing.pem")),
                    client_key: (!cert_only).then(|| PathBuf::from("/missing.key")),
                    ..Default::default()
                };
                let mut values = BTreeMap::new();
                assert!(matches!(
                    resolve_tls_delivery(Some(&config), &mut values, &operator(true)),
                    Err(CliError::ConfigError(ConfigError::Conflict(_)))
                ));
                assert!(values.is_empty());
            }
        }
    }

    /// `protocol: tcp` makes exec ignore TLS settings, but a preview still delivers over TLS.
    /// `client_cert_source: target` with no paths must be rejected here, otherwise the preview
    /// starts and the pod rejects every stolen request for lack of a client certificate.
    #[test]
    fn preview_rejects_target_source_without_paths_even_with_tcp() {
        for protocol in [TlsDeliveryProtocol::Tcp, TlsDeliveryProtocol::Tls] {
            let config = LocalTlsDelivery {
                protocol,
                client_cert_source: TlsClientCertSource::Target,
                ..Default::default()
            };
            let mut values = BTreeMap::new();
            let error = resolve_tls_delivery(Some(&config), &mut values, &operator(true))
                .expect_err("target source without files must be rejected");
            assert!(
                matches!(error, CliError::ConfigError(ConfigError::Conflict(ref message)) if message.contains("client_cert_source")),
                "{error}",
            );
            assert!(values.is_empty());
        }
    }

    /// A preview delivers stolen TLS requests from the operator, which has no access to the
    /// user's files. The client certificate configured in `tls_delivery` must therefore be
    /// read by the CLI into the session's Secret, with the CR naming only the keys.
    #[test]
    fn client_cert_files_go_to_the_secret_and_keys_to_the_cr() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("client.pem");
        let key = dir.path().join("client.key");
        std::fs::write(&cert, b"CERT PEM").unwrap();
        std::fs::write(&key, b"KEY PEM").unwrap();

        let config = LocalTlsDelivery {
            client_cert: Some(cert),
            client_key: Some(key),
            server_name: Some("app.example".to_owned()),
            ..Default::default()
        };
        let mut secret_values = BTreeMap::new();
        let (tls_delivery, warnings) =
            resolve_tls_delivery(Some(&config), &mut secret_values, &operator(true)).unwrap();

        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            tls_delivery,
            Some(PreviewTlsDelivery {
                server_name: Some("app.example".to_owned()),
                client_auth: Some(PreviewTlsClientAuth {
                    cert_secret_key: "tls-client-cert".to_owned(),
                    key_secret_key: "tls-client-key".to_owned(),
                }),
                client_auth_from_target: None,
            })
        );
        assert_eq!(
            secret_values.get("tls-client-cert"),
            Some(&ByteString(b"CERT PEM".to_vec()))
        );
        assert_eq!(
            secret_values.get("tls-client-key"),
            Some(&ByteString(b"KEY PEM".to_vec()))
        );
    }

    /// With `client_cert_source: target` the paths name files in the target's container, so
    /// the CLI must not try to read them (they do not exist locally) and nothing goes into the
    /// Secret; the CR carries the paths for the operator.
    #[test]
    fn target_source_puts_paths_on_the_cr_and_reads_nothing() {
        let config = LocalTlsDelivery {
            client_cert_source: TlsClientCertSource::Target,
            client_cert: Some(PathBuf::from("/etc/tls/client.crt")),
            client_key: Some(PathBuf::from("/etc/tls/client.key")),
            ..Default::default()
        };
        let mut secret_values = BTreeMap::new();
        let (tls_delivery, warnings) = resolve_tls_delivery(
            Some(&config),
            &mut secret_values,
            &operator_with(&[
                NewOperatorFeature::PreviewTlsDelivery,
                NewOperatorFeature::PreviewTlsClientAuthFromTarget,
            ]),
        )
        .unwrap();

        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            tls_delivery,
            Some(PreviewTlsDelivery {
                server_name: None,
                client_auth: None,
                client_auth_from_target: Some(PreviewTlsClientAuthFromTarget {
                    cert_path: "/etc/tls/client.crt".to_owned(),
                    key_path: "/etc/tls/client.key".to_owned(),
                }),
            })
        );
        assert!(secret_values.is_empty());
    }

    /// An operator without the feature prunes `clientAuthFromTarget` from the CR and the
    /// preview pod rejects every stolen request with a TLS alert, so the CLI refuses up front.
    #[test]
    fn operator_without_target_source_support_is_rejected() {
        let config = LocalTlsDelivery {
            client_cert_source: TlsClientCertSource::Target,
            client_cert: Some(PathBuf::from("/etc/tls/client.crt")),
            client_key: Some(PathBuf::from("/etc/tls/client.key")),
            ..Default::default()
        };
        let mut secret_values = BTreeMap::new();
        let error =
            resolve_tls_delivery(Some(&config), &mut secret_values, &operator(true)).unwrap_err();

        assert!(
            matches!(error, CliError::FeatureNotSupportedInOperatorError { feature, .. } if feature == NewOperatorFeature::PreviewTlsClientAuthFromTarget.to_string())
        );
        assert!(secret_values.is_empty());
    }

    /// Settings a preview cannot honor are reported instead of silently ignored, and a config
    /// with nothing to honor leaves the CR as older CLIs send it.
    #[test]
    fn unsupported_settings_warn_and_produce_no_delivery_block() {
        let config = LocalTlsDelivery {
            protocol: TlsDeliveryProtocol::Tcp,
            trust_roots: Some(vec![PathBuf::from("/roots")]),
            client_identities: vec![LocalClientIdentity {
                cert: PathBuf::from("/client.pem"),
                key: PathBuf::from("/client.key"),
            }],
            ..Default::default()
        };
        let mut secret_values = BTreeMap::new();
        let (tls_delivery, warnings) =
            resolve_tls_delivery(Some(&config), &mut secret_values, &operator(true)).unwrap();

        assert_eq!(tls_delivery, None);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(secret_values.is_empty());
    }

    #[test]
    fn missing_client_cert_file_is_reported_with_its_path() {
        let config = LocalTlsDelivery {
            client_cert: Some(PathBuf::from("/definitely/missing.pem")),
            client_key: Some(PathBuf::from("/definitely/missing.key")),
            ..Default::default()
        };
        let mut secret_values = BTreeMap::new();
        let error =
            resolve_tls_delivery(Some(&config), &mut secret_values, &operator(true)).unwrap_err();

        assert!(
            matches!(&error, CliError::PreviewTlsClientAuthFile { path, .. } if path == Path::new("/definitely/missing.pem")),
            "{error}",
        );
    }

    /// Preview start never polls the queue split view, so a Temporal `mirror` request has to
    /// be found on the config itself. A Kafka `*` does not count.
    #[test]
    fn temporal_mirror_requested_names_temporal_entries_only() {
        use mirrord_config::feature::split_queues::{QueueSplit, SplitQueuesConfig};

        let config = SplitQueuesConfig::from_splits([
            QueueSplit {
                queue_mode: QueueMode::Mirror,
                ..QueueSplit::new("tasks", QueueKind::Temporal)
            },
            QueueSplit {
                queue_mode: QueueMode::Mirror,
                ..QueueSplit::new("*", QueueKind::Kafka)
            },
            QueueSplit::new("other", QueueKind::Temporal),
        ]);
        assert_eq!(temporal_mirror_requested(&config), ["tasks"]);
    }

    /// A `--timeout` of `mirrord preview start` or `mirrord preview wake`, or a preview's
    /// `wake_timeout_secs`, too long for a deadline waits as long as a command ever waits, rather
    /// than overflowing, from the start and after each progress.
    #[test]
    fn a_huge_timeout_waits_the_longest() {
        let before = tokio::time::Instant::now();

        assert!(deadline_after(Duration::from_secs(u64::MAX)) >= before + MAX_WAIT);

        let mut deadline = ProgressDeadline::new(Duration::MAX);
        assert!(deadline.at.is_some_and(|at| at >= before + MAX_WAIT));
        deadline.on_progress();
        deadline.on_activity(&sync::SyncActivity {
            progress: 1,
            ..Default::default()
        });
        assert!(deadline.at.is_some_and(|at| at >= before + MAX_WAIT));
    }
}
