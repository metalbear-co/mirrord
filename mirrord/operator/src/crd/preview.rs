//! CRD types for preview environments.
//!
//! The CLI creates a [`PreviewSession`] resource in the cluster, and the operator reconciles
//! it by spawning a preview pod and routing traffic to it. The CR's status subresource
//! tracks the session lifecycle (`Initializing` → `Waiting` → `Ready` / `Idle` / `Failed`),
//! which the CLI watches to report progress back to the user.

use std::{collections::BTreeMap, fmt, ops::Not, time::Duration};

use k8s_openapi::{
    apimachinery::pkg::apis::meta::v1::{Condition, MicroTime},
    jiff::Timestamp,
};
use kube::{
    Api, Client, CustomResource,
    api::{Patch, PatchParams},
};
use mirrord_config::feature::preview::PreviewLabelsConfig;
use mirrord_config::{
    feature::{
        env::EnvConfig,
        network::incoming::{IncomingConfig, IncomingMode, http_filter::HttpFilterConfig},
        preview::{ConfigMount, ConfigMountType, PreviewTtl},
        split_queues::{QueueId, QueueKind, QueueMode, QueueSplit, SplitQueuesConfig},
    },
    target::Target,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::crd::queue_filter::{MessageFilter, QueueType, message_filter_crd_schema};

pub mod sync_config;
pub mod view;
pub use sync_config::{
    PreviewSyncConfig, PreviewSyncConfigError, PreviewSyncEntry, PreviewSyncPrepare,
    PreviewSyncRestart, PreviewSyncRun,
};
use uuid::Uuid;

use super::{SessionAuthMethod, db_branching::core::ConnectionSource, session::SessionTarget};
use crate::client::connect_params::BranchDbNames;
use crate::sync::{AppReport, PrepareReport, SidecarState};

/// This resource represents a preview environment created by the `mirrord preview start` command.
#[derive(CustomResource, Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[kube(
    group = "preview.mirrord.metalbear.co",
    group_resolver = "crate::types::keyed_group",
    version = "v1alpha",
    kind = "PreviewSession",
    category = "mirrord",
    root = "PreviewSession",
    status = "PreviewSessionStatus",
    namespaced,
    printcolumn = r#"{"name":"Phase", "type":"string", "description":"Lifecycle phase of the preview session.", "jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Ready", "type":"string", "description":"Whether the resource is ready to use.", "jsonPath":".status.conditions[?(@.type==\"Ready\")].status"}"#,
    printcolumn = r#"{"name":"Started", "type":"date", "description":"When the operator started processing this session.", "jsonPath":".status.startedAt", "priority":1}"#,
    printcolumn = r#"{"name":"Expires", "type":"string", "description":"When the session is scheduled to be cleaned up.", "jsonPath":".status.expiresAt", "priority":1}"#,
    printcolumn = r#"{"name":"Idle", "type":"date", "description":"When the session was scaled to zero.", "jsonPath":".status.idleSince", "priority":1}"#,
    printcolumn = r#"{"name":"Share Host", "type":"string", "description":"Host the preview is shared on.", "jsonPath":".status.shareHost"}"#,
    printcolumn = r#"{"name":"Service Share Host", "type":"string", "description":"Per-service host the preview is shared on.", "jsonPath":".status.serviceShareHost", "priority":1}"#,
    printcolumn = r#"{"name":"Failure", "type":"string", "description":"Why the session failed.", "jsonPath":".status.failureMessage", "priority":1}"#,
    printcolumn = r#"{"name":"Age", "type":"date", "description":"Time since the resource was created.", "jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSessionSpec {
    /// User's container image to run in the preview pod. An empty image keeps the target's
    /// image. The CLI sends an empty image only for a session with `sync`.
    pub image: String,

    /// Environment key used to group related preview pods and for traffic filtering.
    pub key: String,

    /// Target to copy pod configuration from (deployment, pod, statefulset, etc.).
    /// The preview pod will be a copy of the target's pod spec with the user's image.
    ///
    /// A pod-set target (label selector) takes traffic from every matching pod, whichever
    /// workloads own them. The pod spec is copied from one of the matching pods, and an empty
    /// `container` lets the operator pick the container in each pod on its own.
    pub target: SessionTarget,

    /// How long (in seconds) this session is allowed to live.
    /// Values >= `u32::MAX` are treated as infinite.
    pub ttl_secs: u64,

    /// Number of replicas created by the deployment.
    #[serde(default = "PreviewSessionSpec::default_replicas")]
    pub replicas: i32,

    /// Autoscaling of the preview's Deployment, copied from the target's
    /// `HorizontalPodAutoscaler` within these bounds.
    ///
    /// `None` (also what older CLIs send) runs `replicas` pods and never creates an autoscaler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoscale: Option<PreviewAutoscaleConfig>,

    /// Incoming traffic configuration for the preview environment.
    ///
    /// Specifies which ports to steal/mirror traffic from and optional HTTP filters.
    /// This configuration is extracted from the user's mirrord config.
    /// When `None`, incoming traffic is not intercepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming: Option<PreviewIncomingConfig>,

    /// Queue splitting configuration for this preview session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_splitting: Option<PreviewQueueSplittingConfig>,

    /// Database branching configuration for this preview session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_branching: Option<PreviewDbBranchingConfig>,

    /// User-configured environment variable settings for this preview session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<PreviewEnvVarsConfig>,

    /// Filters applied to labels inherited from the target pod template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<PreviewLabelFilter>,

    /// File-based config mount settings for this preview session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_mounts: Vec<PreviewEnvConfigMount>,

    /// File-based secret mount settings for this preview session.
    ///
    /// Unlike `config_mounts`, the file contents are never stored here. The CLI sends them to the
    /// operator, which creates a single Kubernetes `Secret` for the session; this spec carries
    /// only where each key mounts. The contents live solely in the `Secret`, so access can be
    /// controlled independently via RBAC. The `Secret`'s name is not stored either - both the
    /// operator's creating endpoint and the reconciler that mounts it derive it from the
    /// session name (see [`secret_mounts_secret_name`]), exactly like `config_mounts` names
    /// its `ConfigMap`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_mounts: Vec<PreviewSecretMountFile>,

    /// Idle-mode configuration for this preview session.
    ///
    /// When set, the operator may run the session with zero preview pods while keeping the
    /// traffic listener and queue splits alive; incoming traffic scales the pods back up.
    /// `None` disables both starting idle and automatic idle scale-down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<PreviewIdleConfig>,

    /// CronJob-target settings, only meaningful when `target` is a CronJob.
    ///
    /// `None` (also what older CLIs send) inherits everything from the source CronJob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cronjob: Option<PreviewCronJobConfig>,

    /// Parts of the preview taken from the user's manifest files (`mirrord preview start
    /// --resource`) instead of the live cluster, because they differ from what is live.
    ///
    /// `None` (also what older CLIs send) builds the preview from the target's live spec. The
    /// CLI only creates a session with this field against an operator that advertises
    /// `PreviewSpecResources`: an older CRD schema prunes it, which would silently drop the
    /// user's files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_resources: Option<PreviewSpecResources>,

    /// Share host of the session this one replaces.
    ///
    /// `mirrord preview start` and `mirrord preview up` copy the replaced session's
    /// `status.shareHost` here when starting a new session for the same key and target (typically
    /// a new image), so posted links stay the same across pushes. The operator honours this host
    /// only when it is a global (`<key>`) or per-service (`<service>--<key>`) host it could have
    /// minted for this service and key under its own share domain. A carried global host also
    /// derives the paired per-service host (sharing its random suffix, and dropping only the
    /// global host if another live session already holds it); a carried per-service host
    /// preserves only that per-service host and never claims the key's global host. An absent
    /// (what older CLIs send) or rejected host goes through normal minting:
    /// `<service>--<key>-<random>` by default, or `<service>--<key>` with
    /// `shareIngress.stableSlugs` (plus the global host on the key's first shareable session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_host: Option<String>,

    /// The `queue_splitting` are the splits `mirrord preview up` and `mirrord preview sync` add
    /// by default (`"*"` for every broker), not ones the user asked for. The operator drops those
    /// it can't serve, like a broker whose splitting is off, instead of failing the session, as
    /// it does for `mirrord up` sessions. Sent only to operators advertising
    /// `PreviewAutoQueueSplitting`; `false`, left out of the resource as older CLIs do, means every
    /// split was asked for.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub auto_queue_splitting: bool,

    /// Code sync settings. When set, the CLI syncs its local tree into the preview pod. `image`
    /// may then be empty, and the preview runs the target's image with the synced code. Sent
    /// only to operators advertising `PreviewCodeSync`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<PreviewSyncConfig>,

    /// Who created the session, written from the request's identity: by the operator's
    /// `previewsessions` route (`operator.metalbear.co/v1alpha1`), and for a session created
    /// straight through the Kubernetes API, as older CLIs do, by the operator's admission webhook.
    /// The webhook replaces the owner a request names, unless the caller may `create`
    /// `mirrordclustersessions` cluster-wide (the operator, a multi-cluster primary or a cluster
    /// admin): such a caller keeps the owner it names, on create and on update.
    ///
    /// The operator checks the target and the ConfigMaps and Secrets the preview's pods use
    /// against this user's RBAC, and refuses a session without one. Only this user may post the
    /// session's secret mounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PreviewSessionOwner>,
}

/// The `group/version` the operator serves `previewsessions` under: a pass-through to the
/// [`PreviewSession`] resource that checks the caller's RBAC on it and writes
/// [`PreviewSessionSpec::owner`]. A CLI logged in through SSO reaches only this API group, and
/// every CLI uses it when the operator advertises `PreviewSessionRoutes`.
pub const PREVIEW_SESSIONS_ROUTE_GROUP_VERSION: &str = "operator.metalbear.co/v1alpha1";

/// Rewrites a request path of the [`PreviewSession`] resource to the same request on the
/// operator's preview session route, or returns `None` for any other path.
///
/// `/apis/<preview group>/<version>[/namespaces/<ns>]/previewsessions[/<name>]` becomes
/// `/apis/operator.metalbear.co/v1alpha1[/namespaces/<ns>]/previewsessions[/<name>]`. The query
/// string is not part of `path` and is kept by the caller.
pub fn preview_sessions_route_path(path: &str) -> Option<String> {
    let resource_prefix = format!(
        "/apis/{}/{}/",
        <PreviewSession as kube::Resource>::group(&()),
        <PreviewSession as kube::Resource>::version(&())
    );
    let rest = path.strip_prefix(&resource_prefix)?;
    let plural = <PreviewSession as kube::Resource>::plural(&());
    let names_the_resource = rest
        .split('/')
        .enumerate()
        .any(|(index, part)| part == plural && (index == 0 || index == 2));
    names_the_resource.then(|| format!("/apis/{PREVIEW_SESSIONS_ROUTE_GROUP_VERSION}/{rest}"))
}

/// The user a [`PreviewSession`] was created by, as the operator's preview session route or its
/// admission webhook saw them.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSessionOwner {
    /// The Kubernetes username RBAC knows the creator by.
    pub username: String,

    /// The creator's Kubernetes groups, which RBAC bindings can name too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,

    /// The extra attributes the API server authenticated the creator with, such as the scopes of
    /// a scoped token. Access reviews about the creator carry them, so an authorizer that reads
    /// them answers as it would for the creator's own requests.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Vec<String>>,

    /// How the creator proved who they are. `None` when the operator could not tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<SessionAuthMethod>,
}

/// The user's versions of the target and the ConfigMaps and Secrets its pod uses.
///
/// Only objects that differ from the live cluster (or do not exist there) travel here. Live
/// objects are never modified: the operator creates preview-scoped copies of these ConfigMaps
/// and Secrets, owned by the session so they go away with it, and points the preview pod at
/// the copies. The real workload keeps using the originals.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSpecResources {
    /// The user's pod template for the target, as a JSON `PodTemplateSpec`.
    ///
    /// An opaque string for the same reason as [`PreviewIncomingConfig::http_filter`]: typing
    /// it would embed the whole Kubernetes pod template schema in this CRD and freeze it.
    /// `None` when the files do not define the target, or define it the same as the live one;
    /// the preview pod then uses the target's live template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_template: Option<String>,

    /// ConfigMaps the pod template refers to whose contents differ from the live ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_maps: Vec<PreviewSpecConfigMap>,

    /// Secrets the pod template refers to whose contents differ from the live ones. The
    /// contents are not stored here, see [`PreviewSpecSecret`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<PreviewSpecSecret>,
}

/// A ConfigMap from the user's files, by the name the pod template refers to it with.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSpecConfigMap {
    /// Name the pod template uses. The ConfigMap with this name in the cluster (if any) is
    /// left untouched.
    pub name: String,

    /// The ConfigMap's `data`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, String>,

    /// The ConfigMap's `binaryData`, base64-encoded as in the manifest.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub binary_data: BTreeMap<String, String>,
}

/// A Secret from the user's files, by the name the pod template refers to it with.
///
/// Like `secret_mounts`, the values never travel on the CR: the CLI stores them in the session's
/// secret mounts `Secret` (see [`secret_mounts_secret_name`]) and this names the keys holding
/// them, so reading the session never reveals them.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSpecSecret {
    /// Name the pod template uses. The Secret with this name in the cluster (if any) is left
    /// untouched.
    pub name: String,

    /// The Secret's `type` (`Opaque` when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,

    /// Each data key of the user's Secret, mapped to the key in the session's secret mounts
    /// `Secret` holding its value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, String>,
}

impl PreviewSpecSecret {
    /// Key in the session's secret mounts `Secret` for the `key_index`-th data key of the
    /// `secret_index`-th spec Secret.
    ///
    /// Indexes rather than the user's key names keep it a valid Secret key of bounded length
    /// whatever the user's keys are, and the `s` prefix keeps it apart from the `k<n>` keys
    /// secret mounts use and the TLS client auth keys.
    pub fn session_secret_key(secret_index: usize, key_index: usize) -> String {
        format!("s{secret_index}-{key_index}")
    }
}

/// Settings for previews whose target is a CronJob.
///
/// The preview is an isolated CronJob copied from the source, running the session's image
/// with the same env, DB branch, and mount overrides other previews get. The operator
/// triggers it once right after creating it (unless `trigger_on_start` is `false`), and it
/// then follows its schedule until the session ends.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewCronJobConfig {
    /// Cron schedule for the preview CronJob, in Kubernetes CronJob syntax. `None` inherits
    /// the source CronJob's `spec.schedule`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,

    /// Whether the operator runs the preview CronJob once right after creating it, regardless
    /// of the schedule. `None` (also what older CLIs send) means yes; `Some(false)` leaves the
    /// preview to its schedule alone, for jobs whose run window matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_on_start: Option<bool>,
}

/// Idle-mode configuration for preview environments.
///
/// An idle session keeps its `PreviewSession` CR, traffic steal subscription, queue split
/// session, and database branches alive, but its backing `Deployment` is scaled to zero.
/// The first stolen request or routed queue message wakes it back up.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewIdleConfig {
    /// Start the session with zero preview pods. The first matching request or queue message
    /// boots them.
    #[serde(default)]
    pub start_idle: bool,

    /// Scale the preview pods to zero after this many seconds without stolen/mirrored traffic
    /// or routed queue messages. `None` means the session never idles automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_after_secs: Option<u64>,

    /// How long a waking session holds incoming requests while waiting for a preview pod to
    /// become ready, before letting them fail. `None` means the operator's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_timeout_secs: Option<u64>,
}

impl PreviewIdleConfig {
    /// The shortest wake timeout the operator honors: with none, it would flush held requests
    /// toward a podless `Service` at once. The CLI refuses a zero `wake_timeout_secs`, but a
    /// direct CR client on a stale installed schema can still submit one.
    pub const MIN_WAKE_TIMEOUT: Duration = Duration::from_secs(1);

    /// The longest wake timeout the operator honors: a deadline that far off can't be told from
    /// none, and a longer one may not fit in an `Instant`, which the operator counts it from.
    pub const MAX_WAKE_TIMEOUT: Duration = Duration::from_secs(30 * 365 * 24 * 60 * 60);

    /// How long a waking preview holds traffic while its pods boot: `wake_timeout_secs`, as the
    /// session sets it, or `operator_default` without it, between [`Self::MIN_WAKE_TIMEOUT`] and
    /// [`Self::MAX_WAKE_TIMEOUT`]. The operator and `mirrord preview wake` both read it here.
    pub fn wake_timeout(wake_timeout_secs: Option<u64>, operator_default: Duration) -> Duration {
        wake_timeout_secs
            .map_or(operator_default, Duration::from_secs)
            .clamp(Self::MIN_WAKE_TIMEOUT, Self::MAX_WAKE_TIMEOUT)
    }
}

/// Autoscaling configuration for preview environments.
///
/// The operator copies the target's `HorizontalPodAutoscaler` (metrics, thresholds and scaling
/// behavior) onto the preview's Deployment, bounded by `min_replicas` and `max_replicas`, and
/// deletes the copy with the session. An idle session is still scaled to zero, which disables the
/// copied autoscaler until the session wakes at `min_replicas`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewAutoscaleConfig {
    /// The fewest preview pods while the session isn't idle. `None` means 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_replicas: Option<i32>,

    /// The most preview pods. `None` means the target autoscaler's maximum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_replicas: Option<i32>,

    /// What the operator does with a target that has no autoscaler: `Some(true)` runs the
    /// session with `replicas` pods and no autoscaler of its own, which is what `mirrord up`
    /// asks for when `autoscale` comes from `common` and not from the service itself. `None`
    /// (also what older CLIs send) or `Some(false)` fails the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_autoscaler_optional: Option<bool>,
}

impl PreviewAutoscaleConfig {
    /// The fewest preview pods while the session isn't idle.
    pub fn min_replicas(&self) -> i32 {
        self.min_replicas.unwrap_or(1)
    }

    /// Whether a target without an autoscaler fails the session.
    pub fn target_autoscaler_required(&self) -> bool {
        self.target_autoscaler_optional != Some(true)
    }
}

/// The autoscaling of a preview session, as the operator resolved it from the target.
///
/// Reported on every session that runs preview pods, with or without `spec.autoscale`, so the CLI
/// can tell a user whose target autoscales that the preview doesn't.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewAutoscalingStatus {
    /// The bounds of the target's own autoscaler. `None` when the target has none, or when the
    /// operator couldn't look it up.
    ///
    /// Serialized as `null` rather than skipped, like `preview`, so that a status merge patch
    /// clears the range a previous task run reported.
    #[serde(default)]
    pub target: Option<PreviewReplicaRange>,

    /// The bounds of the autoscaler the operator created for the preview. `None` when the
    /// session runs a fixed number of pods: without `spec.autoscale`, or with it when the target
    /// has no autoscaler and `spec.autoscale` tolerates that.
    #[serde(default)]
    pub preview: Option<PreviewReplicaRange>,
}

/// The replica bounds of a `HorizontalPodAutoscaler`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewReplicaRange {
    pub min_replicas: i32,
    pub max_replicas: i32,
}

impl fmt::Display for PreviewReplicaRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{} pods", self.min_replicas, self.max_replicas)
    }
}

impl PreviewSessionSpec {
    pub fn default_replicas() -> i32 {
        1
    }

    /// Convert the [`SessionTarget`] into a [`mirrord_config::target::Target`].
    ///
    /// `None` when the stored target has no config form: a resource kind this build does not
    /// know, or a pod-set selector that uses `matchExpressions` or has no `matchLabels`. Such a
    /// session was written by a different client or by hand; callers fail it with a message
    /// naming the supported shape instead of guessing a target.
    pub fn config_target(&self) -> Option<Target> {
        self.target.clone().into_config()
    }

    /// Returns `true` when `ttl_secs` should be treated as infinite.
    pub fn has_infinite_ttl(&self) -> bool {
        self.ttl_secs >= PreviewTtl::INFINITE_TTL_SECS
    }

    /// Returns `true` when `ttl_secs` should _not_ be treated as infinite.
    pub fn has_ttl(&self) -> bool {
        self.ttl_secs < PreviewTtl::INFINITE_TTL_SECS
    }

    /// Whether the CLI stores anything in this session's secret mounts `Secret` (see
    /// [`secret_mounts_secret_name`]): secret mount files, the TLS client certificate, or the
    /// values of Secrets from `--resource` manifests. Everything that reads or copies that
    /// `Secret` asks this one question, so a new use of it cannot be missed by one of them.
    pub fn uses_session_secret(&self) -> bool {
        let tls_client_auth = self
            .incoming
            .as_ref()
            .and_then(|incoming| incoming.tls_delivery.as_ref())
            .and_then(|delivery| delivery.client_auth.as_ref())
            .is_some();
        // A spec Secret with no values stores nothing, so the CLI uploads no Secret for it.
        let spec_secrets = self.spec_resources.as_ref().is_some_and(|resources| {
            resources
                .secrets
                .iter()
                .any(|secret| !secret.keys.is_empty())
        });

        !self.secret_mounts.is_empty() || tls_client_auth || spec_secrets
    }
}

impl PreviewSession {
    /// Creates a resource name structured like `{target}-{key}-{uuid}`.
    ///
    /// The target and key keep the name readable and provide useful information, while the short
    /// UUID suffix avoids collisions. The target and key share the available bytes evenly, but a
    /// short section donates its unused bytes to the other section.
    ///
    /// `PreviewSession` resources use DNS label names, which are limited to 63 bytes and must
    /// only contain lowercase alphanumeric characters and dashes.
    ///
    /// See: <https://kubernetes.io/docs/concepts/overview/working-with-objects/names/#dns-label-names>
    pub fn make_resource_name(config_target: &Target, key: String) -> String {
        fn sanitize(value: String) -> String {
            value
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() {
                        ch.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect()
        }

        let mut target = sanitize(config_target.to_string());
        let mut key = sanitize(key);
        let uuid_short = &Uuid::new_v4().simple().to_string()[..8];

        let available_bytes = 63 - (uuid_short.len() + "-".len() * 2);
        let mut target_len = available_bytes / 2;
        let mut key_len = available_bytes - target_len;

        if target.len() < target_len {
            key_len += target_len - target.len();
            target_len = target.len();
        }

        if key.len() < key_len {
            target_len += key_len - key.len();
            key_len = key.len();
        }

        target.truncate(target_len);
        key.truncate(key_len);

        format!("{target}-{key}-{uuid_short}")
    }

    pub fn runtime_secs(&self) -> u32 {
        self.status
            .as_ref()
            .and_then(|status| {
                Duration::try_from(Timestamp::now().duration_since(status.started_at.0)).ok()
            })
            .map(|runtime| runtime.as_secs().try_into().unwrap_or(u32::MAX))
            .unwrap_or_default()
    }
}

/// Status of a preview session resource.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSessionStatus {
    /// Current lifecycle phase of the session.
    pub phase: PreviewSessionPhase,

    /// Timestamp of when the operator started processing this session.
    pub started_at: MicroTime,

    /// Human-readable description of why the session failed.
    ///
    /// Only set when `phase` is `Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_message: Option<String>,

    /// Timestamp of when the session entered the `Failed` phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<MicroTime>,

    /// What the preview's pods printed before the session failed.
    ///
    /// Captured by the operator at the moment it gives up on the pods, because failing a
    /// session scales its deployment to zero and the pods - and their logs - go with it.
    /// Empty when the pods produced nothing, when they could not be read, or when the
    /// session failed before any pod existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_logs: Vec<PreviewPodLogs>,

    /// Timestamp when the session's TTL expires.
    ///
    /// Set when the session enters the `Ready` phase for finite TTL sessions.
    /// Computed as `now + ttl_secs` at the moment the operator starts the TTL countdown.
    /// `None` for infinite TTL, during earlier phases, or when running against an older
    /// operator that does not set this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<MicroTime>,

    /// Public host at which this preview is reachable through `mirrord-share-ingress`.
    ///
    /// Minted by the operator as `<slug>.<shareDomain>` when the operator is configured with a
    /// share domain, whatever the session's HTTP filter. On the key's first shareable session this
    /// holds the global host (`<key>.<shareDomain>` or `<key>-<random>.<shareDomain>`), so older
    /// clients and `mirrord-share-ingress` instances keep routing the key-level link; on every
    /// later session under that key it holds the same per-service host as
    /// [`Self::service_share_host`]. A session with a custom filter also routes requests that
    /// carry the `baggage: mirrord-session=<key>` header share-ingress injects, so its own filter
    /// keeps working while the share link reaches the preview. `None` when share-ingress is not
    /// configured, or when running against an older operator that does not set this field.
    /// Operators before 3.198.0 mint no share host for sessions with a custom HTTP filter.
    ///
    /// For example, for key `pr-123` on `preview.example.com` with first session `web` and second
    /// session `api`, depending on `shareIngress.stableSlugs`:
    ///
    /// - `stableSlugs: true`, first session (`web`): `pr-123.preview.example.com` (paired with
    ///   `serviceShareHost` `web--pr-123.preview.example.com`).
    /// - `stableSlugs: true`, second session (`api`): `api--pr-123.preview.example.com` (same as
    ///   `serviceShareHost`).
    /// - `stableSlugs: false`, first session (`web`): `pr-123-a1b2c3.preview.example.com` (paired
    ///   with `serviceShareHost` `web--pr-123-a1b2c3.preview.example.com`, sharing the same
    ///   6-character suffix).
    /// - `stableSlugs: false`, second session (`api`): `api--pr-123-d4e5f6.preview.example.com`
    ///   (same as `serviceShareHost`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_host: Option<String>,

    /// Per-service public host at which this preview is reachable through `mirrord-share-ingress`.
    ///
    /// Minted as `<service>--<key>.<shareDomain>` (with `shareIngress.stableSlugs`) or
    /// `<service>--<key>-<random>.<shareDomain>` whenever the operator mints a share host for the
    /// session. On the key's first shareable session it pairs with the global host in
    /// [`Self::share_host`] (sharing the same random suffix when `stableSlugs` is off); on later
    /// sessions under that key both fields hold this per-service host. `None` when share-ingress
    /// is not configured, for sessions that receive no share host, or on sessions stamped by an
    /// operator that predates per-service hosts; callers reading the per-service URL fall back to
    /// [`Self::share_host`].
    ///
    /// For example, for key `pr-123` on `preview.example.com` with first session `web` and second
    /// session `api`, depending on `shareIngress.stableSlugs`:
    ///
    /// - `stableSlugs: true`, first session (`web`): `web--pr-123.preview.example.com` (paired
    ///   with `shareHost` `pr-123.preview.example.com`).
    /// - `stableSlugs: true`, second session (`api`): `api--pr-123.preview.example.com` (same as
    ///   `shareHost`).
    /// - `stableSlugs: false`, first session (`web`): `web--pr-123-a1b2c3.preview.example.com`
    ///   (paired with `shareHost` `pr-123-a1b2c3.preview.example.com`, sharing the same
    ///   6-character suffix).
    /// - `stableSlugs: false`, second session (`api`): `api--pr-123-d4e5f6.preview.example.com`
    ///   (same as `shareHost`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_share_host: Option<String>,

    /// Port that `mirrord-share-ingress` forwards share-link requests to, on the Service
    /// named after the target workload.
    ///
    /// The session steals on container ports, which the Service may expose under different
    /// ports (`80` to a container's `8080`), so the operator resolves the Service port whose
    /// `targetPort` is a stolen port, or the stolen port itself for a headless Service, each time
    /// it starts the session's task. A task that finds no such port keeps the one an earlier task
    /// found. `None` without a `share_host`, when that Service never had such a port, or when
    /// running against an older operator that does not set this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_port: Option<u16>,

    /// Whether `mirrord-share-ingress` sends `share_host` requests to the operator, which injects
    /// them into the preview, instead of to the Service named after the target workload, where the
    /// preview has to steal them.
    ///
    /// The operator writes it with the phase that makes the preview reachable, so share-ingress
    /// never routes to a preview whose path it doesn't know. It is `false` while a `mirrord exec`
    /// session pauses the preview, because the link then has to reach that session through the
    /// Service. `None` also means the Service, as with an older operator that does not set this
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_via_operator: Option<bool>,

    /// Timestamp of when the session last entered the `Idle` phase.
    ///
    /// Set when the preview pods are scaled to zero due to inactivity (or the session started
    /// idle), and cleared when the session becomes `Ready` again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_since: Option<MicroTime>,

    /// How the session's pods scale, resolved from the target when the session's task starts.
    ///
    /// `None` for a session that runs no preview pods (targetless, split-only, CronJob), before
    /// the task resolved it, or when running against an older operator that does not set this
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoscaling: Option<PreviewAutoscalingStatus>,

    /// Standard conditions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["type"]))]
    pub conditions: Vec<Condition>,

    /// The state of code sync, for a session with `spec.sync`.
    ///
    /// `None` for a session without `spec.sync`, or when running against an older operator that
    /// does not set this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<PreviewSyncStatus>,
}

impl PreviewSessionStatus {
    /// Host for this session's preview URL: [`Self::service_share_host`] when minted, falling back
    /// to [`Self::share_host`] for sessions without `service_share_host`.
    ///
    /// For example, for key `pr-123` on `preview.example.com` with first session `web` and second
    /// session `api`:
    ///
    /// - First session (`web`, `share_host` is `pr-123.preview.example.com`, `service_share_host`
    ///   is `web--pr-123.preview.example.com`): returns `Some("web--pr-123.preview.example.com")`
    ///   (or `Some("web--pr-123-a1b2c3.preview.example.com")` when `shareIngress.stableSlugs` is
    ///   `false`).
    /// - Second session (`api`, both fields are `api--pr-123.preview.example.com`): returns
    ///   `Some("api--pr-123.preview.example.com")`.
    /// - Older operator (`share_host` is `pr-123-a1b2c3.preview.example.com`, `service_share_host`
    ///   is `None`): returns `Some("pr-123-a1b2c3.preview.example.com")`.
    /// - Share-ingress disabled (both fields are `None`): returns `None`.
    pub fn primary_share_host(&self) -> Option<&str> {
        self.service_share_host
            .as_deref()
            .or(self.share_host.as_deref())
    }

    /// Key-level global share host when this session holds it alongside a distinct
    /// [`Self::service_share_host`].
    ///
    /// For example, for key `pr-123` on `preview.example.com` with first session `web` and second
    /// session `api`:
    ///
    /// - First session (`web`, `share_host` is `pr-123.preview.example.com`, `service_share_host`
    ///   is `web--pr-123.preview.example.com`): returns `Some("pr-123.preview.example.com")` (or
    ///   `Some("pr-123-a1b2c3.preview.example.com")` when `shareIngress.stableSlugs` is `false`).
    /// - Second session (`api`, both fields are `api--pr-123.preview.example.com`): returns
    ///   `None`.
    /// - Older operator (`service_share_host` is `None`): returns `None`, because
    ///   [`Self::primary_share_host`] already returns the sole host.
    pub fn global_share_host(&self) -> Option<&str> {
        self.share_host.as_deref().filter(|global| {
            self.service_share_host
                .as_deref()
                .is_some_and(|service| service != *global)
        })
    }
}

/// The state of code sync in a preview session.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSyncStatus {
    /// The kind of volume that holds the session's synced code. The operator picks it on the
    /// session's first run and keeps it for the session's life, because the session's Deployment
    /// keeps the code volume of its first pod template. Set on every status that the operator
    /// writes, and optional only so that a later status update can leave it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<PreviewCodeStorageKind>,

    /// Why the session never scales to zero, although `spec.idle` asks for it. Code on an
    /// `emptyDir` is deleted with the pod, so a session that scaled to zero would start again
    /// without its code. `None` when nothing keeps the session from following `spec.idle`, which
    /// includes a session without `spec.idle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_disabled: Option<String>,

    /// Why the preview's pods in the other workload clusters can't get the synced code from this
    /// pod, such as a target with `hostNetwork`, so the preview runs its pods on the Default
    /// cluster only. Written by the operator of the Default cluster's pod of a multi-cluster
    /// preview, and synced to the Primary with the rest of the status. `None` when nothing keeps
    /// them from it, which includes a status that an operator older than this field wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas_disabled: Option<String>,

    /// The image that the preview pod runs the app in: the session's own image, or, for a
    /// session without one, the target's image when the operator built the pod. `mirrord preview
    /// sync` reuses a session without an image only while the target still names this one. Set
    /// with `storage`, and optional only so that a later status update can leave it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,

    /// What the sync sidecar in the preview pod is doing, or `disconnected` while no sidecar is
    /// connected to the operator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar: Option<PreviewSyncSidecarState>,

    /// Why the sync sidecar failed, while `sidecar` is `failed`.
    ///
    /// This and the supervisor's fields are written as `null` when they are `None`, because the
    /// status is written with a merge patch, which keeps a field that the patch leaves out, and
    /// they must go once the sidecar that reported them is gone.
    #[serde(default)]
    pub sidecar_error: Option<String>,

    /// Whether a `mirrord preview sync` is connected to the operator to sync code into the
    /// preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_attached: Option<bool>,

    /// The generation of the last sync that the code volume holds. Each sync that the sidecar
    /// applies adds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,

    /// When the sidecar last applied a sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<MicroTime>,

    /// The last run of `prepare.command` in the preview pod, while a sidecar that relays the
    /// supervisor's report is connected.
    #[serde(default)]
    pub prepare: Option<PrepareReport>,

    /// The app, the process of `run.command` in the preview pod, while a sidecar that relays the
    /// supervisor's report is connected. `None` without `run`, because the container then runs
    /// its own command and no supervisor reports on it.
    #[serde(default)]
    pub app: Option<AppReport>,
}

/// What the sync sidecar of a preview session is doing, as [`PreviewSyncStatus::sidecar`]
/// reports it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PreviewSyncSidecarState {
    /// No sidecar of the preview is connected to the operator, for example while the pod starts
    /// or while the session is idle.
    Disconnected,

    /// The sidecar waits for the sidecar and the supervisor of an earlier pod to release the
    /// code volume.
    WaitingForVolume,

    /// The sidecar copies the image's files to the code volume.
    Seeding,

    /// The code volume holds no sync yet.
    AwaitingFirstPush,

    /// The code volume holds the sync of [`PreviewSyncStatus::generation`].
    Synced,

    /// The sidecar can't go on, for the reason in [`PreviewSyncStatus::sidecar_error`].
    Failed,

    /// For future compatibility.
    #[serde(other)]
    Unknown,
}

impl From<&SidecarState> for PreviewSyncSidecarState {
    fn from(state: &SidecarState) -> Self {
        match state {
            SidecarState::Disconnected => Self::Disconnected,
            SidecarState::WaitingForVolume => Self::WaitingForVolume,
            SidecarState::Seeding => Self::Seeding,
            SidecarState::AwaitingFirstPush => Self::AwaitingFirstPush,
            SidecarState::Synced { .. } => Self::Synced,
            SidecarState::Failed { .. } => Self::Failed,
        }
    }
}

/// The kind of volume that holds the synced code of a preview session. A session keeps the kind
/// of its first run. `pvc` keeps the code while the session is scaled to zero, and with `emptyDir`
/// the code is deleted with the pod, so the session never scales to zero.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PreviewCodeStorageKind {
    /// A PersistentVolumeClaim per session, which keeps the code while the session is scaled to
    /// zero and when its pod is replaced.
    Pvc,

    /// An `emptyDir` in the pod. The code is deleted with the pod, so the session never scales to
    /// zero, and a replaced pod waits for another sync.
    EmptyDir,

    /// For future compatibility.
    #[serde(other)]
    Unknown,
}

/// The tail of one preview container's output.
///
/// A preview may run several replicas, and a failing one is often the only pod with anything
/// to say, so pods are reported separately rather than concatenated into a single blob.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PreviewPodLogs {
    /// Which workload cluster the pod ran in. `None` on single-cluster operators, where there
    /// is only one place it could have been.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    pub pod: String,
    pub container: String,
    /// Oldest line first. Whole lines are dropped from the front when the tail exceeds the
    /// operator's size cap, so the end - where a crash lands - always survives.
    pub logs: String,
}

/// Phase of a preview session's lifecycle.
///
/// The session transitions linearly through `Initializing` → `Waiting` → `Ready`.
/// Sessions with idle mode enabled may additionally move between `Ready`, `Idle`, and
/// `Waiting` (while waking) any number of times. `Paused` is entered and left only by
/// explicit request. Any phase may transition to `Failed` on error.
#[derive(
    Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq, strum_macros::Display,
)]
pub enum PreviewSessionPhase {
    /// Operator is setting up — the preview pod has not been created yet.
    Initializing,
    /// Preview pod has been created, waiting for it to become ready.
    Waiting,
    /// Preview pod is running and traffic routing is active.
    Ready,
    /// Session has encountered an unrecoverable error.
    Failed,
    /// Preview pods are scaled to zero, but the session keeps listening for traffic.
    /// Incoming traffic wakes the session (back through `Waiting` to `Ready`).
    Idle,
    /// Preview pods are scaled to zero because someone paused the session. Unlike `Idle`,
    /// traffic does not wake it: it stays here until it is explicitly resumed.
    Paused,
    /// For future compatibility.
    #[serde(other)]
    Unknown,
}

/// `status` sub-resource update for a preview session CR.
///
/// Only fields that are set are included in the merge patch, allowing partial updates
/// without replacing the full status object.
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PreviewStatusUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<PreviewSessionPhase>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<MicroTime>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_message: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<MicroTime>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_logs: Option<Vec<PreviewPodLogs>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<MicroTime>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_host: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_share_host: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_port: Option<u16>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_via_operator: Option<bool>,

    /// Double `Option` so the merge patch can distinguish "leave unchanged" (outer `None`,
    /// skipped) from "clear the field" (`Some(None)`, serialized as an explicit `null`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_since: Option<Option<MicroTime>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub autoscaling: Option<PreviewAutoscalingStatus>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync: Option<PreviewSyncStatus>,
}

impl PreviewStatusUpdate {
    /// Patches the status sub-resource with a merge patch.
    pub async fn patch(
        self,
        client: &Client,
        name: &str,
        namespace: &str,
    ) -> Result<(), kube::Error> {
        let api = Api::<PreviewSession>::namespaced(client.clone(), namespace);
        let data = json!({ "status": self });

        api.patch_status(name, &PatchParams::default(), &Patch::Merge(data))
            .await?;

        Ok(())
    }
}

/// Incoming traffic configuration for preview environments.
///
/// Extracted from the user's mirrord config by the CLI and included in the CR.
/// The operator uses this configuration to set up traffic stealing/mirroring from
/// the original target to the preview pod.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewIncomingConfig {
    /// Explicit list of ports to steal/mirror. When `None`, the operator discovers ports from
    /// the preview pod's container port declarations.
    ///
    /// Mutually exclusive with `ignore_ports`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<u16>>,

    /// Ports to ignore while preview traffic interception is enabled.
    ///
    /// Mutually exclusive with `ports`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore_ports: Vec<u16>,

    /// Whether to steal (`true`) or mirror (`false`) traffic from the target.
    pub steal: bool,

    /// JSON-serialized `HttpFilterConfig`. Stored as an opaque string to avoid coupling
    /// the CRD schema to `HttpFilterConfig`, which is too large to manually duplicate here
    /// and could break backwards compatibility if stored directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_filter: Option<String>,

    /// How the operator delivers stolen TLS traffic to the preview pod.
    ///
    /// `None` is the default: TLS, no verification of the pod's certificate, no client
    /// certificate. Only ever `Some` for TLS-stolen ports; plain HTTP delivery ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_delivery: Option<PreviewTlsDelivery>,
}

/// The parts of the user's `feature.network.incoming.tls_delivery` that apply to a preview.
///
/// The operator, not the CLI, makes the TLS connection to the preview pod, so paths on the
/// user's machine mean nothing here: the CLI reads the client certificate files and stores
/// their contents in the session's secret mounts `Secret` (see [`secret_mounts_secret_name`]),
/// and this only names the keys. Alternatively the certificate can live in the target's
/// container, in which case this names the in-container paths and the operator reads them
/// itself. `protocol`, `trust_roots` and `server_cert` have no preview counterpart: delivery
/// is always TLS and the pod's certificate is never verified.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewTlsDelivery {
    /// Server name (SNI) to send to the preview pod's TLS server.
    ///
    /// When unset, the original client's SNI is used, then the request URL's host, then
    /// `localhost`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,

    /// Client certificate the operator presents to the preview pod, for applications that
    /// require one (mutual TLS). Without it the preview pod's TLS server rejects every stolen
    /// request with a `BadCertificate` alert, which surfaces as a 502.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_auth: Option<PreviewTlsClientAuth>,

    /// Client certificate the operator reads from a running pod of the target and presents to
    /// the preview pod, for targets whose own process already holds the identity the preview
    /// pod expects. Nothing leaves the cluster. Ignored when `client_auth` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_auth_from_target: Option<PreviewTlsClientAuthFromTarget>,
}

/// Paths inside the target's container of the client certificate and its key.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewTlsClientAuthFromTarget {
    /// Path of the PEM certificate chain.
    pub cert_path: String,

    /// Path of the PEM private key.
    pub key_path: String,
}

/// Keys in the session's secret mounts `Secret` holding the client certificate and its key.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewTlsClientAuth {
    /// Key whose value is the PEM certificate chain.
    pub cert_secret_key: String,

    /// Key whose value is the PEM private key.
    pub key_secret_key: String,
}

impl PreviewTlsClientAuth {
    /// Secret key the CLI stores the certificate chain under. Secret mount files use `k<n>`
    /// keys, so these never collide with them.
    pub const CERT_SECRET_KEY: &str = "tls-client-cert";

    /// Secret key the CLI stores the private key under.
    pub const KEY_SECRET_KEY: &str = "tls-client-key";
}

impl PreviewIncomingConfig {
    /// Converts from the user's incoming config. Returns `None` when the mode is `Off`.
    pub fn from_config(value: &IncomingConfig, key: &str) -> Option<Self> {
        let steal = matches!(value.mode, IncomingMode::Steal);

        let http_filter = if steal && !value.http_filter.is_filter_set() {
            Some(Self::default_http_filter(key))
        } else {
            if value.http_filter.is_filter_set() {
                Some(value.http_filter.clone())
            } else {
                None
            }
        };

        match value.mode {
            IncomingMode::Off => None,
            IncomingMode::Mirror | IncomingMode::Steal => Some(Self {
                ports: value.ports.clone(),
                ignore_ports: value.ignore_ports.iter().copied().collect(),
                steal,
                http_filter: http_filter
                    .map(|http_filter| serde_json::to_string(&http_filter))
                    .transpose()
                    .expect("HttpFilterConfig serialization cannot fail"),
                // Filled in by the CLI once the client certificate is stored in the
                // session's Secret, see `PreviewTlsDelivery`.
                tls_delivery: None,
            }),
        }
    }

    /// The filter for operators that need a local session's documented filter to be this same text
    /// to pause the preview for it. For newer ones the CLI sets a filter that keeps longer keys
    /// out, see [`MirrordOperatorCrd::pauses_preview_by_key`](super::MirrordOperatorCrd).
    fn default_http_filter(key: &str) -> HttpFilterConfig {
        HttpFilterConfig {
            header_filter: Some(format!("^baggage: .*mirrord-session={key}.*$")),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use mirrord_config::{
        feature::split_queues::{MessageFilterConfig, QueueKind, QueueSplit, SplitQueuesConfig},
        target::label::LabelTarget,
    };

    use super::*;
    use crate::crd::session::KubeResourceTarget;

    /// A session stored before `owner` existed, as older CLIs and operators write it, still
    /// parses, with no owner, and a session the route stamped keeps its owner on the way back.
    #[test]
    fn sessions_without_an_owner_still_parse() {
        let stored = serde_json::json!({
            "image": "app:v2",
            "key": "pr-7",
            "target": {
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": "app",
                "container": "app",
            },
            "ttlSecs": 3600,
            "replicas": 1,
        });
        let spec: PreviewSessionSpec = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(spec.owner, None);
        assert_eq!(
            serde_json::to_value(&spec).unwrap().get("owner"),
            None,
            "a session without an owner is written back without the field"
        );

        let mut stamped = stored;
        stamped
            .as_object_mut()
            .expect("the stored spec is an object")
            .insert(
                "owner".to_owned(),
                serde_json::json!({
                    "username": "dev@example.com",
                    "groups": ["developers"],
                    "authMethod": "sso",
                    "addedLater": true,
                }),
            );
        let spec: PreviewSessionSpec = serde_json::from_value(stamped).unwrap();
        let owner = spec.owner.expect("the stamped owner parses");
        assert_eq!(owner.auth_method, Some(SessionAuthMethod::Sso));
        assert_eq!(owner.groups, vec!["developers".to_owned()]);
    }

    /// The operator writes the status with a merge patch, which keeps a field that the patch
    /// leaves out, so a sync status without the supervisor's report writes `prepare` and `app` as
    /// `null`, which clears the ones that the status holds.
    #[test]
    fn a_sync_status_without_a_report_clears_the_stored_one() {
        let status = serde_json::to_value(PreviewSyncStatus::default()).unwrap();

        assert_eq!(status.get("prepare"), Some(&serde_json::Value::Null));
        assert_eq!(status.get("app"), Some(&serde_json::Value::Null));
    }

    /// Legacy entries keep riding the per-broker maps older operators read; composed entries go
    /// to the `queues` list only, so no entry is sent twice and an older operator never sees half
    /// of a composed one.
    #[test]
    fn composed_split_queues_go_to_the_queues_list_only() {
        let config = SplitQueuesConfig::from_splits([
            QueueSplit {
                message_filter: Some([("client".to_owned(), "^a$".to_owned())].into()),
                jq_filter: Some(".x".to_owned()),
                ..QueueSplit::new("legacy", QueueKind::Sqs)
            },
            QueueSplit {
                filter: Some(MessageFilterConfig::Metadata {
                    metadata: "^client: b$".to_owned(),
                }),
                jq_filter: Some(".y".to_owned()),
                ..QueueSplit::new("composed", QueueKind::Kafka)
            },
        ]);

        let preview = PreviewQueueSplittingConfig::from_config(&config, false).unwrap();

        assert_eq!(preview.sqs_queue_filters.len(), 1);
        assert_eq!(
            preview
                .sqs_queue_filters
                .get("legacy")
                .and_then(|f| f.jq_filter.as_deref()),
            Some(".x")
        );
        assert!(preview.kafka_queue_filters.is_empty());
        assert!(preview.kafka_queue_jq_filters.is_empty());
        assert_eq!(
            preview.queues,
            vec![PreviewSplitQueue {
                queue_id: "composed".to_owned(),
                queue_type: QueueType::Kafka,
                filter: MessageFilter::Metadata {
                    pattern: "^client: b$".to_owned()
                },
                jq_filter: Some(".y".to_owned()),
                mode: QueueMode::Steal,
            }]
        );
    }

    #[test]
    fn steal_without_explicit_filter_defaults_to_baggage_header() {
        let incoming = PreviewIncomingConfig::from_config(
            &IncomingConfig {
                mode: IncomingMode::Steal,
                ..Default::default()
            },
            "pr-123",
        )
        .expect("steal mode should produce a preview incoming config");

        let filter: HttpFilterConfig = serde_json::from_str(
            incoming
                .http_filter
                .as_deref()
                .expect("default filter should be serialized into the preview session"),
        )
        .expect("default filter should deserialize");

        assert_eq!(
            filter.header_filter.as_deref(),
            Some("^baggage: .*mirrord-session=pr-123.*$"),
        );
    }

    #[test]
    fn explicit_filter_is_preserved() {
        let incoming = PreviewIncomingConfig::from_config(
            &IncomingConfig {
                mode: IncomingMode::Steal,
                http_filter: HttpFilterConfig {
                    path_filter: Some("^/preview$".to_owned()),
                    ..Default::default()
                },
                ..Default::default()
            },
            "pr-123",
        )
        .expect("steal mode should produce a preview incoming config");

        let filter: HttpFilterConfig = serde_json::from_str(
            incoming
                .http_filter
                .as_deref()
                .expect("explicit filter should be serialized into the preview session"),
        )
        .expect("explicit filter should deserialize");

        assert_eq!(filter.path_filter.as_deref(), Some("^/preview$"));
        assert_eq!(filter.header_filter, None);
    }

    #[test]
    fn spec_without_idle_deserializes() {
        let spec: PreviewSessionSpec = serde_json::from_value(json!({
            "image": "nginx",
            "key": "pr-123",
            "target": {
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": "app",
                "container": "app",
            },
            "ttlSecs": 3600,
        }))
        .expect("spec created by an older CLI should deserialize");

        assert_eq!(spec.idle, None);
    }

    /// Sessions created before label targets existed store a single Kubernetes resource under
    /// `target`. They stay in the cluster across operator upgrades, so they must keep reading as
    /// that same resource and must serialize back to the same JSON.
    #[test]
    fn single_resource_target_keeps_its_wire_shape() {
        let target = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "name": "app",
            "container": "app",
        });
        let spec: PreviewSessionSpec = serde_json::from_value(json!({
            "image": "nginx",
            "key": "pr-123",
            "target": target,
            "ttlSecs": 3600,
        }))
        .expect("spec with a single resource target should deserialize");

        assert_eq!(
            spec.target,
            SessionTarget::KubeResource(KubeResourceTarget {
                api_version: "apps/v1".to_owned(),
                kind: "Deployment".to_owned(),
                name: "app".to_owned(),
                container: "app".to_owned(),
            })
        );
        assert_eq!(
            serde_json::to_value(&spec.target).expect("target should serialize"),
            target
        );
    }

    /// A label target with no container round-trips back into the same config target, so the
    /// operator resolves exactly the selector the user wrote and picks containers per pod.
    #[test]
    fn label_target_round_trips_to_config() {
        let spec: PreviewSessionSpec = serde_json::from_value(json!({
            "image": "nginx",
            "key": "pr-123",
            "target": {
                "labelSelector": { "matchLabels": { "app": "checkout", "tier": "web" } },
                "container": "",
            },
            "ttlSecs": 3600,
        }))
        .expect("spec with a label target should deserialize");

        assert_eq!(
            spec.config_target(),
            Some(Target::Label(LabelTarget {
                labels: BTreeMap::from([
                    ("app".to_owned(), "checkout".to_owned()),
                    ("tier".to_owned(), "web".to_owned()),
                ]),
                container: None,
            }))
        );
    }

    #[test]
    fn spec_without_spec_resources_deserializes_and_serializes_unchanged() {
        let old = json!({
            "image": "nginx",
            "key": "pr-123",
            "target": {
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": "app",
                "container": "app",
            },
            "ttlSecs": 3600,
            "replicas": 1,
        });
        let spec: PreviewSessionSpec =
            serde_json::from_value(old.clone()).expect("spec from an older CLI should deserialize");

        assert_eq!(spec.spec_resources, None);
        assert_eq!(spec.share_host, None);
        assert_eq!(serde_json::to_value(&spec).unwrap(), old);
    }

    /// The carried-over host travels as `spec.shareHost`, the same spelling as the status field
    /// it is copied from, so a CR written by hand reads naturally next to `kubectl get` output.
    #[test]
    fn share_host_round_trips_in_camel_case() {
        let json = json!({
            "image": "nginx",
            "key": "pr-123",
            "target": {
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": "app",
                "container": "app",
            },
            "ttlSecs": 3600,
            "replicas": 1,
            "shareHost": "pr-123-abc123.preview.example.com",
        });
        let spec: PreviewSessionSpec = serde_json::from_value(json.clone()).unwrap();

        assert_eq!(
            spec.share_host.as_deref(),
            Some("pr-123-abc123.preview.example.com")
        );
        assert_eq!(serde_json::to_value(&spec).unwrap(), json);
    }

    #[test]
    fn spec_resources_round_trip() {
        let resources = PreviewSpecResources {
            pod_template: Some(r#"{"spec":{"containers":[]}}"#.to_owned()),
            config_maps: vec![PreviewSpecConfigMap {
                name: "app-config".to_owned(),
                data: BTreeMap::from([("LEVEL".to_owned(), "debug".to_owned())]),
                binary_data: BTreeMap::new(),
            }],
            secrets: vec![PreviewSpecSecret {
                name: "app-secret".to_owned(),
                r#type: None,
                keys: BTreeMap::from([(
                    "password".to_owned(),
                    PreviewSpecSecret::session_secret_key(0, 0),
                )]),
            }],
        };

        let value = serde_json::to_value(&resources).unwrap();
        assert_eq!(
            value,
            json!({
                "podTemplate": r#"{"spec":{"containers":[]}}"#,
                "configMaps": [{"name": "app-config", "data": {"LEVEL": "debug"}}],
                "secrets": [{"name": "app-secret", "keys": {"password": "s0-0"}}],
            })
        );
        assert_eq!(
            serde_json::from_value::<PreviewSpecResources>(value).unwrap(),
            resources
        );
    }

    /// Secrets from `--resource` manifests ride in the session Secret like secret mounts, so
    /// everything that copies that Secret between clusters must see it as in use.
    #[test]
    fn spec_resource_secrets_use_the_session_secret() {
        let mut spec: PreviewSessionSpec = serde_json::from_value(json!({
            "image": "nginx",
            "key": "pr-123",
            "target": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "app", "container": "app"},
            "ttlSecs": 3600,
        }))
        .unwrap();
        assert!(!spec.uses_session_secret());

        spec.spec_resources = Some(PreviewSpecResources {
            config_maps: vec![PreviewSpecConfigMap::default()],
            ..Default::default()
        });
        assert!(!spec.uses_session_secret());

        spec.spec_resources = Some(PreviewSpecResources {
            secrets: vec![PreviewSpecSecret::default()],
            ..Default::default()
        });
        assert!(
            !spec.uses_session_secret(),
            "a Secret without values stores nothing in the session Secret"
        );

        spec.spec_resources = Some(PreviewSpecResources {
            secrets: vec![PreviewSpecSecret {
                keys: BTreeMap::from([("password".to_owned(), "s0-0".to_owned())]),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(spec.uses_session_secret());
    }

    #[test]
    fn idle_config_round_trips() {
        let idle = PreviewIdleConfig {
            start_idle: true,
            sleep_after_secs: Some(300),
            wake_timeout_secs: None,
        };

        let value = serde_json::to_value(&idle).expect("idle config should serialize");
        assert_eq!(value, json!({ "startIdle": true, "sleepAfterSecs": 300 }));

        let restored: PreviewIdleConfig =
            serde_json::from_value(value).expect("idle config should deserialize");
        assert_eq!(restored, idle);
    }

    /// A preview without a wake timeout of its own waits as long as its operator's default, and
    /// none waits less or more than the operator honors, so `mirrord preview wake` waits as long
    /// as the slowest preview may take, and no longer, and a deadline counted from it fits.
    #[test]
    fn wake_timeout_falls_back_to_the_operator_default_and_is_clamped() {
        let operator_default = Duration::from_secs(90);

        assert_eq!(
            PreviewIdleConfig::wake_timeout(None, operator_default),
            operator_default
        );
        assert_eq!(
            PreviewIdleConfig::wake_timeout(Some(300), operator_default),
            Duration::from_secs(300)
        );
        assert_eq!(
            PreviewIdleConfig::wake_timeout(Some(0), operator_default),
            PreviewIdleConfig::MIN_WAKE_TIMEOUT
        );
        assert_eq!(
            PreviewIdleConfig::wake_timeout(None, Duration::ZERO),
            PreviewIdleConfig::MIN_WAKE_TIMEOUT
        );
        assert_eq!(
            PreviewIdleConfig::wake_timeout(Some(u64::MAX), operator_default),
            PreviewIdleConfig::MAX_WAKE_TIMEOUT
        );
    }

    #[test]
    fn unknown_phase_deserializes_as_unknown() {
        let phase: PreviewSessionPhase = serde_json::from_value(json!("SomeFuturePhase"))
            .expect("unknown phases should fall back to Unknown");
        assert_eq!(phase, PreviewSessionPhase::Unknown);
    }

    #[test]
    fn idle_since_update_distinguishes_clear_from_unchanged() {
        let unchanged = serde_json::to_value(PreviewStatusUpdate::default())
            .expect("status update should serialize");
        assert_eq!(unchanged, json!({}));

        let cleared = serde_json::to_value(PreviewStatusUpdate {
            idle_since: Some(None),
            ..Default::default()
        })
        .expect("status update should serialize");
        assert_eq!(cleared, json!({ "idleSince": null }));
    }

    /// Sessions stored without `serviceShareHost` must keep deserializing with
    /// `service_share_host == None` and re-serialize without adding the field, while statuses with
    /// both hosts round-trip in camelCase.
    #[test]
    fn service_share_host_wire_compatibility() {
        let legacy = json!({
            "phase": "Ready",
            "startedAt": "2026-10-30T00:00:00.000000Z",
            "shareHost": "pr-123-abc123.preview.example.com",
        });
        let legacy_status: PreviewSessionStatus =
            serde_json::from_value(legacy.clone()).expect("legacy status should deserialize");

        assert_eq!(
            legacy_status.share_host.as_deref(),
            Some("pr-123-abc123.preview.example.com")
        );
        assert_eq!(legacy_status.service_share_host, None);
        assert_eq!(
            serde_json::to_value(&legacy_status).expect("legacy status should serialize"),
            legacy
        );

        let paired = json!({
            "phase": "Ready",
            "startedAt": "2026-10-30T00:00:00.000000Z",
            "shareHost": "pr-123-abc123.preview.example.com",
            "serviceShareHost": "web--pr-123-abc123.preview.example.com",
        });
        let paired_status: PreviewSessionStatus =
            serde_json::from_value(paired.clone()).expect("paired status should deserialize");

        assert_eq!(
            paired_status.share_host.as_deref(),
            Some("pr-123-abc123.preview.example.com")
        );
        assert_eq!(
            paired_status.service_share_host.as_deref(),
            Some("web--pr-123-abc123.preview.example.com")
        );
        assert_eq!(
            serde_json::to_value(&paired_status).expect("paired status should serialize"),
            paired
        );
    }

    /// `primary_share_host` prefers `service_share_host` and falls back to `share_host` for
    /// sessions without `service_share_host`; `global_share_host` returns `share_host` only when
    /// it differs from a present `service_share_host`.
    #[test]
    fn preview_session_status_share_host_accessors() {
        let make = |share_host: Option<&str>, service_share_host: Option<&str>| {
            let mut status: PreviewSessionStatus = serde_json::from_value(json!({
                "phase": "Ready",
                "startedAt": "2026-10-30T00:00:00.000000Z",
            }))
            .expect("base status should deserialize");
            status.share_host = share_host.map(ToOwned::to_owned);
            status.service_share_host = service_share_host.map(ToOwned::to_owned);
            status
        };

        let none = make(None, None);
        assert_eq!(none.primary_share_host(), None);
        assert_eq!(none.global_share_host(), None);

        let without_service = make(Some("pr-123-abc123.preview.example.com"), None);
        assert_eq!(
            without_service.primary_share_host(),
            Some("pr-123-abc123.preview.example.com")
        );
        assert_eq!(without_service.global_share_host(), None);

        let service_only = make(None, Some("web--pr-123.preview.example.com"));
        assert_eq!(
            service_only.primary_share_host(),
            Some("web--pr-123.preview.example.com")
        );
        assert_eq!(service_only.global_share_host(), None);

        let later_service = make(
            Some("api--pr-123.preview.example.com"),
            Some("api--pr-123.preview.example.com"),
        );
        assert_eq!(
            later_service.primary_share_host(),
            Some("api--pr-123.preview.example.com")
        );
        assert_eq!(later_service.global_share_host(), None);

        let first_service = make(
            Some("pr-123.preview.example.com"),
            Some("web--pr-123.preview.example.com"),
        );
        assert_eq!(
            first_service.primary_share_host(),
            Some("web--pr-123.preview.example.com")
        );
        assert_eq!(
            first_service.global_share_host(),
            Some("pr-123.preview.example.com")
        );
    }

    /// Merge patches must omit `serviceShareHost` when unset so subsequent status updates never
    /// overwrite an already-stamped host, and serialize it in camelCase when set.
    #[test]
    fn service_share_host_status_update_merge_patch() {
        let omitted = serde_json::to_value(PreviewStatusUpdate::default())
            .expect("empty status update should serialize");
        assert_eq!(omitted.get("serviceShareHost"), None);

        let stamped = serde_json::to_value(PreviewStatusUpdate {
            share_host: Some("pr-123.preview.example.com".to_owned()),
            service_share_host: Some("web--pr-123.preview.example.com".to_owned()),
            ..Default::default()
        })
        .expect("stamped status update should serialize");
        assert_eq!(
            stamped,
            json!({
                "shareHost": "pr-123.preview.example.com",
                "serviceShareHost": "web--pr-123.preview.example.com",
            })
        );
    }
}

/// Queue splitting configuration for preview environments.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewQueueSplittingConfig {
    /// SQS queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sqs_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// Kafka queue splitting filters, keyed by topic ID.
    ///
    /// Each value maps header names to regex patterns that messages must match.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kafka_queue_filters: BTreeMap<QueueId, BTreeMap<String, String>>,

    /// Kafka queue splitting jq filters, keyed by topic ID.
    ///
    /// Kept separate from `kafka_queue_filters` because that field predates jq support for Kafka
    /// and stores bare header maps, so its value type can't grow a jq field without breaking
    /// stored resources.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kafka_queue_jq_filters: BTreeMap<QueueId, String>,

    /// RabbitMQ queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rmq_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// GCP Pub/Sub queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gcp_pubsub_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// Azure Service Bus queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub azure_service_bus_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// Redis Pub/Sub queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub redis_pubsub_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// Temporal queue splitting filters, keyed by task queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub temporal_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// BullMQ queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bullmq_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// NATS queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nats_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// Core NATS pub/sub queue splitting filters, keyed by queue ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nats_pubsub_queue_filters: BTreeMap<QueueId, PreviewQueueFilter>,

    /// Per-queue split mode keyed by queue id. Broker-agnostic; a queue id absent here defaults to
    /// `steal`. Only non-default (`mirror`) entries are stored.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub queue_modes: BTreeMap<QueueId, QueueMode>,

    /// Queues requested with the composable `filter` shape, for every broker.
    ///
    /// Wire invariant: an operator that predates this field reads only the per-broker
    /// `<broker>QueueFilters` maps (and `kafkaQueueJqFilters`), which can carry nothing but the
    /// `message_filter` map and collapse duplicate ids. So a legacy entry lives in its broker's
    /// map and nowhere else, and a composed entry lives in this list and nowhere else. The CLI
    /// refuses to create a session with this field against an operator that does not advertise
    /// `QueueSplittingWithComposedFilters`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queues: Vec<PreviewSplitQueue>,

    /// Run the session's Kafka queues against the key's branch broker.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub kafka_branch: bool,
}

/// One queue of a preview session requested with the composable `filter` shape.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSplitQueue {
    /// Queue id from the user's config, `*` for every queue of the broker.
    pub queue_id: QueueId,
    /// The broker, in the wire's own enum (the config's `queue_type` names).
    pub queue_type: QueueType,
    /// The composed filter tree.
    #[schemars(schema_with = "message_filter_crd_schema")]
    pub filter: MessageFilter,
    /// A jq filter the message must also pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jq_filter: Option<String>,
    /// Steal (default) or mirror matched messages.
    #[serde(default, skip_serializing_if = "QueueMode::is_steal")]
    pub mode: QueueMode,
}

impl PreviewQueueSplittingConfig {
    /// Converts from the user's split queues config. Returns `None` when no queues are configured
    /// and `kafka_branch` is off.
    ///
    /// Legacy `message_filter` entries fill the per-broker maps older operators read; entries
    /// using the composable `filter` shape go to [`Self::queues`].
    pub fn from_config(value: &SplitQueuesConfig, kafka_branch: bool) -> Option<Self> {
        let legacy = |kind| collect_queue_filters(value.of_kind(kind));

        let kafka_queue_filters = value
            .of_kind(QueueKind::Kafka)
            .filter(|split| !split.has_composed_filter())
            .filter_map(|split| Some((split.queue_id.clone(), split.message_filter.clone()?)))
            .collect();
        let kafka_queue_jq_filters = value
            .of_kind(QueueKind::Kafka)
            .filter(|split| !split.has_composed_filter())
            .filter_map(|split| Some((split.queue_id.clone(), split.jq_filter.clone()?)))
            .collect();

        let queue_modes = value
            .queue_modes()
            .map(|(id, mode)| (id.to_owned(), mode))
            .collect();

        let queues = value
            .splits()
            .iter()
            .filter_map(|split| {
                Some(PreviewSplitQueue {
                    queue_id: split.queue_id.clone(),
                    queue_type: split.queue_type.into(),
                    filter: split.filter.as_ref()?.into(),
                    jq_filter: split.jq_filter.clone(),
                    mode: split.queue_mode,
                })
            })
            .collect();

        let config = Self {
            sqs_queue_filters: legacy(QueueKind::Sqs),
            kafka_queue_filters,
            kafka_queue_jq_filters,
            rmq_queue_filters: legacy(QueueKind::Rmq),
            gcp_pubsub_queue_filters: legacy(QueueKind::GcpPubSub),
            azure_service_bus_queue_filters: legacy(QueueKind::AzureServiceBus),
            redis_pubsub_queue_filters: legacy(QueueKind::RedisPubSub),
            temporal_queue_filters: legacy(QueueKind::Temporal),
            bullmq_queue_filters: legacy(QueueKind::BullMq),
            nats_queue_filters: legacy(QueueKind::Nats),
            nats_pubsub_queue_filters: legacy(QueueKind::NatsPubSub),
            queue_modes,
            queues,
            kafka_branch,
        };

        if config == Self::default() {
            None
        } else {
            Some(config)
        }
    }
}

/// Per-queue filter configuration for preview sessions.
/// Used by SQS, RabbitMQ, GCP Pub/Sub, Azure Service Bus, Redis Pub/Sub, and Temporal.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewQueueFilter {
    /// Message attribute/header filter: a mapping from attribute names to regex patterns.
    /// Only messages whose attributes match all patterns will be delivered
    /// to the preview environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_filter: Option<BTreeMap<String, String>>,

    /// A jq filter expression applied to message content.
    /// If the jq program outputs `true`, the message is considered as matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jq_filter: Option<String>,
}

/// The legacy per-broker map: every entry of the broker that is not using the composable
/// `filter` shape, keyed by queue id. Composed entries travel in
/// `PreviewQueueSplittingConfig::queues`.
fn collect_queue_filters<'a>(
    splits: impl Iterator<Item = &'a QueueSplit>,
) -> BTreeMap<QueueId, PreviewQueueFilter> {
    splits
        .filter(|split| !split.has_composed_filter())
        .filter(|split| split.message_filter.is_some() || split.jq_filter.is_some())
        .map(|split| {
            (
                split.queue_id.clone(),
                PreviewQueueFilter {
                    message_filter: split.message_filter.clone(),
                    jq_filter: split.jq_filter.clone(),
                },
            )
        })
        .collect()
}

/// Database branching configuration for preview environments.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewDbBranchingConfig {
    /// MySQL branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mysql_branch_names: Vec<String>,

    /// MariaDB branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mariadb_branch_names: Vec<String>,

    /// PostgreSQL branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pg_branch_names: Vec<String>,

    /// DynamoDB branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dynamodb_branch_names: Vec<String>,

    /// MongoDB branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mongodb_branch_names: Vec<String>,

    /// MSSQL branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mssql_branch_names: Vec<String>,

    /// Redis branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redis_branch_names: Vec<String>,

    /// Spanner branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spanner_branch_names: Vec<String>,
    /// ClickHouse branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clickhouse_branch_names: Vec<String>,

    /// CockroachDB branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cockroachdb_branch_names: Vec<String>,

    /// S3 branch bucket names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub s3_branch_names: Vec<String>,

    /// turbopuffer branch namespace names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turbopuffer_branch_names: Vec<String>,

    /// Generic branch database names to use for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generic_branch_names: Vec<String>,

    /// This session's own connection mapping for the branches it reuses, keyed by branch
    /// resource name.
    ///
    /// A branch's `spec.connectionSource` names the env vars of the workload that created it.
    /// Another workload sharing the branch `id` reads its connection from differently named
    /// vars (`AUDIT_DB_HOST` where the creator has `DB_HOST`), so the operator builds this
    /// session's overrides from the mapping here instead of the branch spec. Branches this
    /// session created are absent: their spec already is this mapping.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub connection_sources: BTreeMap<String, ConnectionSource>,
}

impl PreviewDbBranchingConfig {
    /// Every branch name this preview references, across ALL dialects - the single source of
    /// truth for "which branches does this preview use". Callers that hand-picked the fields
    /// silently dropped newly added dialects, and on multicluster replicas the dropped
    /// database's connection env then kept its original value, pointing at the SOURCE
    /// database.
    ///
    /// The struct is unpacked field by field on purpose: adding a dialect then fails to
    /// compile here until its names are listed, instead of silently going missing.
    pub fn all_branch_names(&self) -> impl Iterator<Item = &str> {
        let Self {
            mysql_branch_names,
            mariadb_branch_names,
            pg_branch_names,
            dynamodb_branch_names,
            mongodb_branch_names,
            mssql_branch_names,
            redis_branch_names,
            spanner_branch_names,
            clickhouse_branch_names,
            cockroachdb_branch_names,
            s3_branch_names,
            turbopuffer_branch_names,
            generic_branch_names,
            connection_sources: _,
        } = self;

        [
            mysql_branch_names.iter(),
            mariadb_branch_names.iter(),
            pg_branch_names.iter(),
            dynamodb_branch_names.iter(),
            mongodb_branch_names.iter(),
            mssql_branch_names.iter(),
            redis_branch_names.iter(),
            spanner_branch_names.iter(),
            clickhouse_branch_names.iter(),
            cockroachdb_branch_names.iter(),
            s3_branch_names.iter(),
            turbopuffer_branch_names.iter(),
            generic_branch_names.iter(),
        ]
        .into_iter()
        .flatten()
        .map(String::as_str)
    }

    /// Returns `None` when all branch name lists are empty.
    ///
    /// [`BranchDbNames`] is unpacked field by field on purpose: a dialect added there then fails
    /// to compile here until it is carried into the preview, instead of silently going missing.
    pub fn from_db_names(branch_db_names: BranchDbNames) -> Option<Self> {
        if branch_db_names.is_empty() {
            return None;
        }

        let BranchDbNames {
            pg,
            mysql,
            mariadb,
            dynamodb,
            mongodb,
            mssql,
            redis,
            spanner,
            clickhouse,
            cockroachdb,
            generic,
            s3,
            turbopuffer,
            connection_sources,
        } = branch_db_names;

        Some(Self {
            mysql_branch_names: mysql,
            mariadb_branch_names: mariadb,
            pg_branch_names: pg,
            dynamodb_branch_names: dynamodb,
            mongodb_branch_names: mongodb,
            mssql_branch_names: mssql,
            redis_branch_names: redis,
            spanner_branch_names: spanner,
            clickhouse_branch_names: clickhouse,
            cockroachdb_branch_names: cockroachdb,
            s3_branch_names: s3,
            turbopuffer_branch_names: turbopuffer,
            generic_branch_names: generic,
            connection_sources,
        })
    }
}

/// User-configured environment variable settings for preview environments.
///
/// Since preview environments have no layer (no local process), the CLI resolves the supported
/// subset of `feature.env` into the CR so the operator can apply it directly to the pod spec
/// before creation.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewEnvVarsConfig {
    /// Glob patterns selecting which env vars to keep from the target pod spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,

    /// Glob patterns selecting which env vars to remove from the target pod spec.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,

    /// Env vars to set or replace in the target container.
    ///
    /// The CLI folds `feature.env.env_file` into this map before creating the CR, then applies
    /// explicit `feature.env.override` values on top.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, String>,
}

impl PreviewEnvVarsConfig {
    /// Converts from the user's env config. Returns `None` when all fields are empty.
    pub fn from_config(value: &EnvConfig) -> Result<Option<Self>, dotenvy::Error> {
        let mut overrides = BTreeMap::new();

        if let Some(file) = &value.env_file {
            for entry in dotenvy::from_path_iter(file)? {
                let (k, v) = entry?;
                overrides.insert(k, v);
            }
        }

        if let Some(user_overrides) = value.r#override.clone() {
            overrides.extend(user_overrides);
        }

        let include = value.include.clone().map(Vec::from);
        let exclude = value.exclude.clone().map(Vec::from).unwrap_or_default();

        if include.is_none() && exclude.is_empty() && overrides.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Self {
                include,
                exclude,
                overrides,
            }))
        }
    }
}

/// User-configured filters for labels inherited by preview environments.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewLabelFilter {
    /// Glob patterns selecting which target label keys to keep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,

    /// Glob patterns selecting which target label keys to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

impl PreviewLabelFilter {
    /// Converts from the user's preview label config. Returns `None` when no filters are set.
    pub fn from_config(value: &PreviewLabelsConfig) -> Option<Self> {
        let include = value.include.clone().map(Vec::from);
        let exclude = value.exclude.clone().map(Vec::from).unwrap_or_default();

        if include.is_none() && exclude.is_empty() {
            None
        } else {
            Some(Self { include, exclude })
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewEnvConfigMount {
    /// Path where the file should be mounted.
    pub path: String,

    /// `text` or `binary`
    pub r#type: PreviewEnvConfigMountType,

    /// Payload of the mount.
    pub data: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PreviewEnvConfigMountType {
    /// Specifies that `data` should be dumped into the file as-is.
    Text,

    /// Specifies that `data` is base64-encoded and should be decoded
    /// before being dumped into the file.
    Binary,
}

impl From<ConfigMount> for PreviewEnvConfigMount {
    /// Assumes `value` has been passed through [`ConfigMount::resolve`], which
    /// guarantees `data` and `r#type` are both `Some` and `from_file` is `None`.
    fn from(value: ConfigMount) -> Self {
        let ConfigMount {
            mount_at: path,
            r#type,
            payload: data,
            from_file: _,
        } = value;
        Self {
            path,
            r#type: r#type
                .expect("ConfigMount must be resolved before conversion")
                .into(),
            data: data.expect("ConfigMount must be resolved before conversion"),
        }
    }
}

impl From<ConfigMountType> for PreviewEnvConfigMountType {
    fn from(value: ConfigMountType) -> Self {
        match value {
            ConfigMountType::Text => Self::Text,
            ConfigMountType::Binary => Self::Binary,
        }
    }
}

/// One file to project from the session's secret mounts `Secret` into the preview pod. The `Secret`
/// itself holds every file's contents under these keys; the CLI sends those contents to the
/// operator (never on the CR), so access can be RBAC-controlled independently of the session.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSecretMountFile {
    /// Absolute path inside the preview pod's container where the file should appear.
    pub path: String,

    /// Key within the `Secret` whose value is this file's contents.
    pub secret_key: String,
}

/// Name of the Kubernetes `Secret` backing a session's `secret_mounts`, derived from the session
/// name. The operator's creating endpoint and the reconciler that mounts it both call this, so they
/// agree on the name without it being stored on the CR - the same approach `config_mounts` uses for
/// its `ConfigMap`.
pub fn secret_mounts_secret_name(session_name: &str) -> String {
    format!("{session_name}-secrets")
}
