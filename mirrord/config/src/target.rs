use std::{borrow::Cow, collections::BTreeMap, fmt, str::FromStr, sync::LazyLock};

use cron_job::CronJobTarget;
use mirrord_analytics::CollectAnalytics;
use replica_set::ReplicaSetTarget;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize, Serializer};
use strum_macros::{EnumDiscriminants, EnumString};

use self::{
    deployment::DeploymentTarget, job::JobTarget, pod::PodTarget, rollout::RolloutTarget,
    serverless::ServerlessTarget, service::ServiceTarget, stateful_set::StatefulSetTarget,
};
use crate::{
    config::{
        ConfigContext, ConfigError, FromMirrordConfig, MirrordConfig, Result,
        from_env::{FromEnv, FromEnvWithError},
        source::MirrordConfigSource,
    },
    feature::FeatureConfig,
    util::string_or_struct_option,
};

pub mod cron_job;
pub mod deployment;
pub mod job;
pub mod label;
pub mod pod;
pub mod replica_set;
pub mod rollout;
pub mod serverless;
pub mod service;
pub mod stateful_set;

#[derive(Deserialize, Serialize, PartialEq, Eq, Clone, JsonSchema)]
#[serde(untagged, rename_all = "lowercase", deny_unknown_fields)]
#[schemars(
    description = "The Kubernetes workload mirrord runs against: a target path such as \
    `deployment/my-app` or `pod/my-pod/container/my-container`, `targetless`, or an object with \
    the `path` (as a string or a mapping such as `{ \"deployment\": \"my-app\" }`) and the \
    `namespace` to look for it in."
)]
pub enum TargetFileConfig {
    // Generated when the value of the `target` field is a string, or when there is no target.
    // we need default else target value will be required in some scenarios.
    Simple(
        #[serde(
            default,
            deserialize_with = "string_or_struct_option",
            serialize_with = "serialize_target_file_path"
        )]
        #[schemars(schema_with = "make_simple_target_custom_schema")]
        Option<Target>,
    ),
    Advanced {
        /// <!--${internal}-->
        /// Path is optional so that it can also be specified via env var instead of via conf file,
        /// but it is not optional in a resulting [`TargetConfig`] object - either there is a path,
        /// or the target configuration is `None`.
        #[serde(
            default,
            deserialize_with = "string_or_struct_option",
            serialize_with = "serialize_target_file_path",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(schema_with = "make_simple_target_custom_schema")]
        path: Option<Target>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        /// Selects the tasks of a serverless target by the tags of their AWS Batch jobs: a mapping
        /// of tag names to regexes, all of which a task's tags must match. Needs `operator: true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("x-mirrord-plan" = crate::plan::Plan::Enterprise))]
        tag_filter: Option<BTreeMap<String, String>>,
        /// Selects the tasks of a serverless target with a jq program run on
        /// `{"tags": {"<name>": "<value>", ...}}`, the tags of each task's AWS Batch job. A task
        /// matches when the program outputs `true`. Needs `operator: true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("x-mirrord-plan" = crate::plan::Plan::Enterprise))]
        jq_filter: Option<String>,
    },
}

impl fmt::Debug for TargetFileConfig {
    /// Leaves the filters out, as [`TargetConfig`]'s does. `LayerFileConfig` prints its target
    /// with this.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Simple(path) => formatter.debug_tuple("Simple").field(path).finish(),
            Self::Advanced {
                path,
                namespace,
                tag_filter,
                jq_filter,
            } => formatter
                .debug_struct("Advanced")
                .field("path", path)
                .field("namespace", namespace)
                .field("tag_filter", &tag_filter.as_ref().map(|_| "[REDACTED]"))
                .field("jq_filter", &jq_filter.as_ref().map(|_| "[REDACTED]"))
                .finish(),
        }
    }
}

fn serialize_target_file_path<S>(target: &Option<Target>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match target {
        Some(Target::Targetless) => serializer.serialize_str("targetless"),
        Some(target) => target.serialize(serializer),
        None => serializer.serialize_none(),
    }
}

/// Schema for an `Option<Target>` that is deserialized with [`string_or_struct_option`], so it
/// also accepts a target path string like `deployment/my-app`.
pub fn make_simple_target_custom_schema(generator: &mut SchemaGenerator) -> Schema {
    // generate the schema for the Option<Target> like usual, then just push a string type to the
    // any_of.
    let mut schema = <Option<Target>>::json_schema(generator);
    let schema_obj = schema.ensure_object();

    if let Some(serde_json::Value::Array(any_ofs)) = schema_obj.get_mut("anyOf") {
        // There's a small gap here for the string to be _anything_, not just k8s objects.
        any_ofs.push(serde_json::json!({ "type": "string" }));
    }

    schema
}

/// Specifies the target and namespace to target.
///
/// The JSON configuration supports:
/// | Target type | JSON object equivalent |
/// |---|---|
/// | targetless | `{ "target": "targetless" }` |
/// | pod | `{ "target": { "pod": "pod-name", "container": "container-name" } }` |
/// | deployment | `{ "target": { "deployment": "deployment-name", "container": "container-name" } }` |
/// | rollout | `{ "target": { "rollout": "rollout-name", "container": "container-name" } }` |
/// | job | `{ "target": { "job": "job-name", "container": "container-name" } }` |
/// | cronjob | `{ "target": { "cron_job": "cronjob-name", "container": "container-name" } }` |
/// | statefulset | `{ "target": { "stateful_set": "statefulset-name", "container": "container-name" } }` |
/// | service | `{ "target": { "service": "service-name", "container": "container-name" } }` |
/// | label | `{ "target": { "labels": { "key": "value" }, "container": "container-name" } }` |
/// | serverless | `{ "target": { "serverless": "service-name", "container": "replica-id" } }` |
///
/// Please note that:
///
/// - `job`, `cronjob`, `statefulset` and `service` targets require the mirrord Operator
/// - `job` and `cronjob` targets use the [`copy_target`](#feature-copy_target) feature, which
///   mirrord enables automatically for them
///
/// Recommended object setup:
///
/// ```json
/// {
///  "target": {
///    "path": {
///      "pod": "bear-pod"
///    }
///  }
/// }
/// ```
///
/// Equivalent shortened setup with a target:
///
///```json
/// {
///  "target": "pod/bear-pod"
/// }
/// ```
///
/// The setup above will result in a session targeting the `bear-pod` Kubernetes pod
/// in the user's default namespace. A target container will be chosen by mirrord.
///
/// Recommended object setup with a target container:
///
/// ```json
/// {
///  "target": {
///    "path": {
///      "pod": "bear-pod",
///      "container": "bear-pod-container"
///    }
///  }
/// }
/// ```
///
/// Shortened setup with a target container:
///
/// ```json
/// {
///   "target": "pod/bear-pod/container/bear-pod-container"
/// }
/// ```
///
/// The setup above will result in a session targeting the `bear-pod-container` container
/// in the `bear-pod` Kubernetes pod in the user's default namespace.
///
/// Complete object setup with a target container:
///
/// ```json
/// {
///  "target": {
///    "path": {
///      "pod": "bear-pod",
///      "container": "bear-pod-container"
///    },
///    "namespace": "bear-pod-namespace"
///  }
/// }
/// ```
///
/// The setup above will result in a session targeting the `bear-pod-container` container
/// in the `bear-pod` Kubernetes pod in the `bear-pod-namespace` namespace.
///
/// Setup with a namespace for a targetless run:
///
/// ```json
/// {
///   "target": {
///     "path": "targetless",
///     "namespace": "bear-namespace"
///   }
/// }
/// ```
///
/// The setup above will result in a session without any target.
/// Remote outgoing traffic and DNS will be done from the `bear-namespace` namespace.
#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Hash, Default)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    /// ### target.path {#target-path}
    ///
    /// Specifies the resource to target, can be a Kubernetes resource or mirrord Serverless one.
    ///
    /// If not given, defaults to `targetless`.
    ///
    /// Note: targeting services and whole workloads is available only in mirrord for Teams.
    /// If you target a workload without the mirrord Operator, it will choose a random pod replica
    /// to work with.
    ///
    /// Supports:
    ///
    /// | Target type | Requires | JSON equivalent |
    /// |---|---|---|
    /// | targetless | — | `"targetless"` |
    /// | pod | — | `{ "pod": "pod-name", "container": "container-name" }` |
    /// | deployment | — | `{ "deployment": "deployment-name", "container": "container-name" }` |
    /// | rollout | — | `{ "rollout": "rollout-name", "container": "container-name" }` |
    /// | job | mirrord Operator; auto-enables [`copy_target`](#feature-copy_target) | `{ "job": "job-name", "container": "container-name" }` |
    /// | cronjob | mirrord Operator; auto-enables [`copy_target`](#feature-copy_target) | `{ "cron_job": "cronjob-name", "container": "container-name" }` |
    /// | statefulset | mirrord Operator | `{ "stateful_set": "statefulset-name", "container": "container-name" }` |
    /// | service | mirrord Operator | `{ "service": "service-name", "container": "container-name" }` |
    /// | replicaset | mirrord Operator | `{ "replica_set": "replicaset-name", "container": "container-name" }` |
    /// | label | mirrord Operator | `{ "labels": { "app": "api", "tier": "web" }, "container": "api" }` |
    /// | serverless | mirrord Cloud | `{ "serverless": "service-name", "container": "replica-id" }` |
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Target>,

    /// ### target.namespace {#target-namespace}
    ///
    /// Namespace where the target lives.
    ///
    /// For targetless runs, this the namespace in which remote networking is done.
    ///
    /// For Serverless runs, can be used as the environment name in mirrord Cloud
    ///
    /// Defaults to the Kubernetes user's default namespace (defined in Kubernetes context).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,

    /// ### target.tag_filter {#target-tag_filter}
    ///
    /// Selects the tasks a [serverless](#target-path) session attaches to by the tags of their AWS
    /// Batch jobs: a mapping of tag names to regexes. A task matches when its job has every named
    /// tag, each with a value its regex matches.
    ///
    /// mirrord waits for a matching task when none runs yet. The session then attaches to every
    /// matching task, including tasks that start later, and ends when no matching task has been
    /// connected to it for 60 seconds (the default). A task whose tags the operator could not
    /// read never matches.
    ///
    /// With an operator before 3.244.0, or with the operator's Helm value
    /// `operator.sessionsManagerMultiReplicaRouting: false`, the session attaches only to the
    /// matching task with the lowest replica id and stays on it, reconnects included: when that
    /// task ends, the session ends with it.
    ///
    /// ```json
    /// {
    ///   "operator": true,
    ///   "target": {
    ///     "path": "serverless/report-generator",
    ///     "tag_filter": { "company_id": "^1234$" }
    ///   }
    /// }
    /// ```
    ///
    /// Combined with [`target.jq_filter`](#target-jq_filter), a task must match both. An empty
    /// mapping matches every task, so it is accepted only together with `jq_filter`.
    ///
    /// Needs `operator: true`, and an operator that hosts the sessions-manager and selects tasks
    /// by their tags. The operator reads the tags with `batch:DescribeJobs` on its own role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_filter: Option<BTreeMap<String, String>>,

    /// ### target.jq_filter {#target-jq_filter}
    ///
    /// Selects the tasks a [serverless](#target-path) session attaches to with a jq program, run
    /// on the tags of each task's AWS Batch job, as `{"tags": {"<name>": "<value>", ...}}`. A task
    /// matches when the program outputs `true`.
    ///
    /// ```json
    /// {
    ///   "operator": true,
    ///   "target": {
    ///     "path": "serverless/report-generator",
    ///     "jq_filter": ".tags.company_id == \"1234\" and .tags.priority != \"low\""
    ///   }
    /// }
    /// ```
    ///
    /// Combined with [`target.tag_filter`](#target-tag_filter), a task must match both. Otherwise
    /// behaves as `tag_filter` does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jq_filter: Option<String>,
}

impl fmt::Debug for TargetConfig {
    /// Leaves the filters out: they describe the customer's workload, and the whole config is
    /// logged by the intproxy and the extproxy.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TargetConfig")
            .field("path", &self.path)
            .field("namespace", &self.namespace)
            .field(
                "tag_filter",
                &self.tag_filter.as_ref().map(|_| "[REDACTED]"),
            )
            .field("jq_filter", &self.jq_filter.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Default for TargetFileConfig {
    fn default() -> Self {
        TargetFileConfig::Simple(None)
    }
}

impl FromMirrordConfig for TargetConfig {
    type Generator = TargetFileConfig;
}

impl TargetConfig {
    /// `true` when the session runs without a target: no `path`, or `path: "targetless"`.
    pub fn is_targetless(&self) -> bool {
        matches!(self.path, None | Some(Target::Targetless))
    }

    /// `true` when the session selects its serverless task by the task's tags, with
    /// [`Self::tag_filter`] or [`Self::jq_filter`].
    pub fn has_task_selector(&self) -> bool {
        self.tag_filter.is_some() || self.jq_filter.is_some()
    }
}

impl TargetFileConfig {
    /// Get the target path from the env var, `Ok(None)` if not set, `Err` if invalid value.
    fn get_target_path_from_env(context: &mut ConfigContext) -> Result<Option<Target>> {
        FromEnvWithError::new("MIRRORD_IMPERSONATED_TARGET")
            .source_value(context)
            .transpose()
    }

    /// Get the target namespace from the env var, `Ok(None)` if not set, `Err` if invalid value.
    fn get_target_namespace_from_env(context: &mut ConfigContext) -> Result<Option<String>> {
        FromEnv::new("MIRRORD_TARGET_NAMESPACE")
            .source_value(context)
            .transpose()
    }
}

impl MirrordConfig for TargetFileConfig {
    type Generated = TargetConfig;

    /// Generate the final config object, out of the configuration parsed from a configuration file,
    /// factoring in environment variables (which are also set by the front end - CLI/IDE-plugin).
    fn generate_config(self, context: &mut ConfigContext) -> Result<Self::Generated> {
        let (path_from_conf_file, namespace_from_conf_file, tag_filter, jq_filter) = match self {
            TargetFileConfig::Simple(path) => (path, None, None, None),
            TargetFileConfig::Advanced {
                path,
                namespace,
                tag_filter,
                jq_filter,
            } => (path, namespace, tag_filter, jq_filter),
        };

        // Env overrides configuration if both there.
        let path = Self::get_target_path_from_env(context)?.or(path_from_conf_file);
        let namespace = Self::get_target_namespace_from_env(context)?.or(namespace_from_conf_file);
        Ok(TargetConfig {
            path,
            namespace,
            tag_filter,
            jq_filter,
        })
    }
}

/// Parses the segments after a target path's type prefix: the target's name and an optional
/// `container/{name}` pair. Implementations stop there, and [`Target::from_str`] rejects any
/// segment left over, so every kind gets the same end-of-path check. The exception is
/// [`ServerlessTarget`], which takes the rest of the path as its replica id.
trait FromSplit {
    fn from_split(split: &mut std::str::Split<char>) -> Result<Self>
    where
        Self: Sized;
}

/// The forms a target path can take, listed in [`FAIL_PARSE_DEPLOYMENT_OR_POD`] and by tools that
/// explain an invalid one without the rest of that guide.
pub const TARGET_PATH_FORMATS: &[&str] = &[
    "targetless",
    "pod/{pod-name}[/container/{container-name}]",
    "deployment/{deployment-name}[/container/{container-name}]",
    "deploy/{deployment-name}[/container/{container-name}]",
    "rollout/{rollout-name}[/container/{container-name}]",
    "job/{job-name}[/container/{container-name}]",
    "cronjob/{cronjob-name}[/container/{container-name}]",
    "statefulset/{statefulset-name}[/container/{container-name}]",
    "service/{service-name}[/container/{container-name}]",
    "replicaset/{replicaset-name}[/container/{container-name}]",
    "label/{key}={value}[,{key}={value}...][/container/{container-name}]",
    "serverless/{service-name}[/container/{container-name}]",
];

/// The error message for a target path that doesn't parse, which tells the user how to fix the
/// target they gave to `mirrord exec` and friends.
pub static FAIL_PARSE_DEPLOYMENT_OR_POD: LazyLock<String> = LazyLock::new(|| {
    let formats: String = TARGET_PATH_FORMATS
        .iter()
        .map(|format| format!("    >> `{format}`;\n"))
        .collect();
    format!(
        r#"
mirrord-layer failed to parse the provided target!

- Valid format:
{formats}
- Note:
    >> specifying container name is optional, defaults to a container chosen by mirrord
    >> targeting a workload without the mirrord Operator results in a session targeting a random pod replica

- Suggestions:
    >> check for typos in the provided target.
    >> check if the provided target exists in the cluster using `kubectl get/describe` commands.
    >> check if the provided target is in the correct namespace.
"#
    )
});

/// <!--${internal}-->
/// ## path
///
/// Specifies the running pod (or deployment) to mirror.
///
/// Supports:
/// - `targetless`
/// - `pod/{pod-name}[/container/{container-name}]`;
/// - `deployment/{deployment-name}[/container/{container-name}]`;
/// - `rollout/{rollout-name}[/container/{container-name}]`;
/// - `job/{job-name}[/container/{container-name}]`;
/// - `cronjob/{cronjob-name}[/container/{container-name}]`;
/// - `statefulset/{statefulset-name}[/container/{container-name}]`;
/// - `service/{service-name}[/container/{container-name}]`;
/// - `replicaset/{replicaset-name}[/container/{container-name}]`;
/// - `serverless/{service-name}[/container/{replica-id}]`;
///
/// Used to derive `TargetType` via the strum crate
#[warn(clippy::wildcard_enum_match_arm)]
#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Hash, Debug, EnumDiscriminants)]
#[serde(untagged, deny_unknown_fields)]
#[strum_discriminants(derive(EnumString, Serialize, Deserialize))]
#[strum_discriminants(name(TargetType))]
#[strum_discriminants(strum(serialize_all = "lowercase"))]
#[strum_discriminants(serde(rename_all = "lowercase"))]
pub enum Target {
    /// <!--${internal}-->
    /// [Deployment](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/).
    Deployment(deployment::DeploymentTarget),

    /// <!--${internal}-->
    /// [Pod](https://kubernetes.io/docs/concepts/workloads/pods/).
    Pod(pod::PodTarget),

    /// <!--${internal}-->
    /// [Argo Rollout](https://argoproj.github.io/argo-rollouts/#how-does-it-work).
    Rollout(rollout::RolloutTarget),

    /// <!--${internal}-->
    /// [Job](https://kubernetes.io/docs/concepts/workloads/controllers/job/).
    ///
    /// Uses the `copy_target` feature, which mirrord enables automatically for this target.
    Job(job::JobTarget),

    /// <!--${internal}-->
    /// [CronJob](https://kubernetes.io/docs/concepts/workloads/controllers/cron-jobs/).
    ///
    /// Uses the `copy_target` feature, which mirrord enables automatically for this target.
    CronJob(cron_job::CronJobTarget),

    /// <!--${internal}-->
    /// [StatefulSet](https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/).
    StatefulSet(stateful_set::StatefulSetTarget),

    /// <!--${internal}-->
    /// [Service](https://kubernetes.io/docs/concepts/services-networking/service/).
    Service(service::ServiceTarget),

    /// <!--${internal}-->
    /// [ReplicaSet](https://kubernetes.io/docs/concepts/workloads/controllers/replicaset/).
    ReplicaSet(replica_set::ReplicaSetTarget),

    /// Select every pod in the target namespace that has all configured labels.
    ///
    /// Only supported with the mirrord Operator.
    Label(label::LabelTarget),

    /// <!--${internal}-->
    /// Spawn a new pod.
    Targetless,

    /// <!--${internal}-->
    /// Connect to a Serverless service over mirrord Cloud
    Serverless(serverless::ServerlessTarget),
}

impl JsonSchema for Target {
    fn schema_name() -> Cow<'static, str> {
        "Target".into()
    }

    fn json_schema(schema_gen: &mut SchemaGenerator) -> Schema {
        let one_of = vec![
            schema_gen
                .subschema_for::<deployment::DeploymentTarget>()
                .to_value(),
            schema_gen.subschema_for::<pod::PodTarget>().to_value(),
            schema_gen
                .subschema_for::<rollout::RolloutTarget>()
                .to_value(),
            schema_gen.subschema_for::<job::JobTarget>().to_value(),
            schema_gen
                .subschema_for::<cron_job::CronJobTarget>()
                .to_value(),
            schema_gen
                .subschema_for::<stateful_set::StatefulSetTarget>()
                .to_value(),
            schema_gen
                .subschema_for::<service::ServiceTarget>()
                .to_value(),
            schema_gen
                .subschema_for::<replica_set::ReplicaSetTarget>()
                .to_value(),
            schema_gen.subschema_for::<label::LabelTarget>().to_value(),
            schema_gen
                .subschema_for::<serverless::ServerlessTarget>()
                .to_value(),
            serde_json::json!({ "enum": ["targetless"], "x-mirrord-plan": crate::plan::Plan::Oss }),
        ];

        let mut schema = schemars::json_schema!({});
        schema.insert("oneOf".to_owned(), serde_json::Value::Array(one_of));
        schema
    }
}

impl FromStr for Target {
    type Err = ConfigError;

    fn from_str(target: &str) -> Result<Target> {
        if target == "targetless" {
            return Ok(Target::Targetless);
        }
        let mut split = target.split('/');
        let parsed = match split.next() {
            Some("deployment") | Some("deploy") => {
                deployment::DeploymentTarget::from_split(&mut split).map(Target::Deployment)
            }
            Some("rollout") => rollout::RolloutTarget::from_split(&mut split).map(Target::Rollout),
            Some("pod") => pod::PodTarget::from_split(&mut split).map(Target::Pod),
            Some("job") => job::JobTarget::from_split(&mut split).map(Target::Job),
            Some("cronjob") => cron_job::CronJobTarget::from_split(&mut split).map(Target::CronJob),
            Some("statefulset") => {
                stateful_set::StatefulSetTarget::from_split(&mut split).map(Target::StatefulSet)
            }
            Some("service") => service::ServiceTarget::from_split(&mut split).map(Target::Service),
            Some("replicaset") => {
                replica_set::ReplicaSetTarget::from_split(&mut split).map(Target::ReplicaSet)
            }
            // Label keys can contain `/` (`app.kubernetes.io/name`), so `LabelTarget` parses the
            // whole path, including its end, and skips the leftover-segment check below.
            Some("label") => return target.parse::<label::LabelTarget>().map(Target::Label),
            Some("serverless") => {
                serverless::ServerlessTarget::from_split(&mut split).map(Target::Serverless)
            }
            _ => Err(ConfigError::InvalidTargetPath(format!(
                "Provided target: {target} is unsupported. Did you remember to add a prefix, e.g. pod/{target}? \n{}",
                *FAIL_PARSE_DEPLOYMENT_OR_POD
            ))),
        }?;

        if split.next().is_some() {
            Err(ConfigError::InvalidTargetPath(
                FAIL_PARSE_DEPLOYMENT_OR_POD.to_owned(),
            ))
        } else {
            Ok(parsed)
        }
    }
}

impl Target {
    /// `true` if this [`Target`] can only be reached through the copy target feature.
    ///
    /// [`Target::Job`] and [`Target::CronJob`] have no long-running pod for the agent to attach
    /// to, so mirrord copies them into a dedicated pod instead. When one of these targets is used,
    /// copy target is enabled automatically even if the user did not set it explicitly.
    pub fn requires_copy(&self) -> bool {
        matches!(self, Target::Job(_) | Target::CronJob(_))
    }

    /// Set the container on this target. No-op for [`Target::Targetless`] and
    /// [`Target::Serverless`]
    pub fn set_container(&mut self, container: String) {
        match self {
            Target::Deployment(t) => t.container = Some(container),
            Target::Pod(t) => t.container = Some(container),
            Target::Rollout(t) => t.container = Some(container),
            Target::StatefulSet(t) => t.container = Some(container),
            Target::Service(t) => t.container = Some(container),
            Target::ReplicaSet(t) => t.container = Some(container),
            Target::Job(t) => t.container = Some(container),
            Target::CronJob(t) => t.container = Some(container),
            Target::Label(t) => t.container = Some(container),
            Target::Targetless | Target::Serverless(_) => {}
        }
    }

    /// `true` if this [`Target`] is only supported when the operator is enabled.
    pub fn requires_operator(&self) -> bool {
        matches!(
            self,
            Target::Job(_)
                | Target::CronJob(_)
                | Target::StatefulSet(_)
                | Target::Service(_)
                | Target::ReplicaSet(_)
                | Target::Label(_)
        )
    }
}

impl fmt::Display for TargetType {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let stringified = match self {
            TargetType::Targetless => "targetless",
            TargetType::Pod => "pod",
            TargetType::Deployment => "deployment",
            TargetType::Rollout => "rollout",
            TargetType::Job => "job",
            TargetType::CronJob => "cronjob",
            TargetType::StatefulSet => "statefulset",
            TargetType::Service => "service",
            TargetType::ReplicaSet => "replicaset",
            TargetType::Label => "label",
            TargetType::Serverless => "serverless",
        };

        f.write_str(stringified)
    }
}

impl TargetType {
    pub fn all() -> impl Iterator<Item = Self> {
        [
            Self::Targetless,
            Self::Pod,
            Self::Deployment,
            Self::Rollout,
            Self::Job,
            Self::CronJob,
            Self::StatefulSet,
            Self::Service,
            Self::ReplicaSet,
            Self::Serverless,
        ]
        .into_iter()
    }

    pub fn compatible_with(&self, config: &FeatureConfig) -> bool {
        match self {
            Self::Targetless | Self::Rollout => !config.copy_target.enabled,
            Self::Pod => !(config.copy_target.enabled && config.copy_target.scale_down),
            Self::Service => !config.copy_target.enabled,
            Self::Label => !config.copy_target.enabled,
            // Job and CronJob require copy target, which mirrord enables automatically for them.
            Self::Deployment | Self::StatefulSet | Self::ReplicaSet | Self::Job | Self::CronJob => {
                true
            }
            Self::Serverless => false,
        }
    }
}

/// Trait used to convert different aspects of a [`Target`] into a string.
///
/// It's mainly implemented using the `impl_target_display` macro, except for [`Target`]
/// and `TargetHandle`, which manually implement this.
pub trait TargetDisplay {
    /// The string version of a [`Target`]'s type, e.g. `Pod` -> `"pod"`, `StatefulSet` ->
    /// `"statefulset"`.
    fn type_(&self) -> &str;

    /// The `name` of a [`Target`], e.g. `"pod-of-beans"`.
    fn name(&self) -> &str;

    /// The optional name of a [`Target`]'s container, e.g. `"can-of-beans"`.
    fn container(&self) -> Option<&String>;
}

/// Implements the [`TargetDisplay`] and [`fmt::Display`] traits for a target type.
macro_rules! impl_target_display {
    ($struct_name:ident, $target_type:ident, $target_type_display:literal) => {
        impl TargetDisplay for $struct_name {
            fn type_(&self) -> &str {
                $target_type_display
            }

            fn name(&self) -> &str {
                self.$target_type.as_str()
            }

            fn container(&self) -> Option<&String> {
                self.container.as_ref()
            }
        }

        impl fmt::Display for $struct_name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(
                    f,
                    "{}/{}{}",
                    self.type_(),
                    self.name(),
                    self.container()
                        .map(|name| format!("/container/{name}"))
                        .unwrap_or_default()
                )
            }
        }
    };
}

impl_target_display!(PodTarget, pod, "pod");
impl_target_display!(DeploymentTarget, deployment, "deployment");
impl_target_display!(RolloutTarget, rollout, "rollout");
impl_target_display!(JobTarget, job, "job");
impl_target_display!(CronJobTarget, cron_job, "cronjob");
impl_target_display!(StatefulSetTarget, stateful_set, "statefulset");
impl_target_display!(ServiceTarget, service, "service");
impl_target_display!(ReplicaSetTarget, replica_set, "replicaset");
impl_target_display!(ServerlessTarget, serverless, "serverless");

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Targetless => write!(f, "targetless"),
            Target::Pod(target) => target.fmt(f),
            Target::Deployment(target) => target.fmt(f),
            Target::Rollout(target) => target.fmt(f),
            Target::Job(target) => target.fmt(f),
            Target::CronJob(target) => target.fmt(f),
            Target::StatefulSet(target) => target.fmt(f),
            Target::Service(target) => target.fmt(f),
            Target::ReplicaSet(target) => target.fmt(f),
            Target::Label(target) => target.fmt(f),
            Target::Serverless(target) => target.fmt(f),
        }
    }
}

impl TargetDisplay for Target {
    fn type_(&self) -> &str {
        match self {
            Target::Targetless => "targetless",
            Target::Deployment(target) => target.type_(),
            Target::Pod(target) => target.type_(),
            Target::Rollout(target) => target.type_(),
            Target::Job(target) => target.type_(),
            Target::CronJob(target) => target.type_(),
            Target::StatefulSet(target) => target.type_(),
            Target::Service(target) => target.type_(),
            Target::ReplicaSet(target) => target.type_(),
            Target::Label(target) => target.type_(),
            Target::Serverless(target) => target.type_(),
        }
    }

    fn name(&self) -> &str {
        match self {
            Target::Targetless => "targetless",
            Target::Deployment(target) => target.name(),
            Target::Pod(target) => target.name(),
            Target::Rollout(target) => target.name(),
            Target::Job(target) => target.name(),
            Target::CronJob(target) => target.name(),
            Target::StatefulSet(target) => target.name(),
            Target::Service(target) => target.name(),
            Target::ReplicaSet(target) => target.name(),
            Target::Label(target) => target.name(),
            Target::Serverless(target) => target.name(),
        }
    }

    fn container(&self) -> Option<&String> {
        match self {
            Target::Targetless => None,
            Target::Deployment(target) => target.container(),
            Target::Pod(target) => target.container(),
            Target::Rollout(target) => target.container(),
            Target::Job(target) => target.container(),
            Target::CronJob(target) => target.container(),
            Target::StatefulSet(target) => target.container(),
            Target::Service(target) => target.container(),
            Target::ReplicaSet(target) => target.container(),
            Target::Label(target) => target.container(),
            Target::Serverless(target) => target.container(),
        }
    }
}

bitflags::bitflags! {
    #[repr(C)]
    #[derive(Debug, PartialEq, Eq)]
    pub struct TargetAnalyticFlags: u32 {
        const NAMESPACE = 1;
        const POD = 2;
        const DEPLOYMENT = 4;
        const CONTAINER = 8;
        const ROLLOUT = 16;
        const JOB = 32;
        const CRON_JOB = 64;
        const STATEFUL_SET = 128;
        const SERVICE = 256;
        const REPLICA_SET = 512;
        const LABEL = 1024;
        const SERVERLESS = 2048;
    }
}

impl CollectAnalytics for &TargetConfig {
    fn collect_analytics(&self, analytics: &mut mirrord_analytics::Analytics) {
        let mut flags = TargetAnalyticFlags::empty();
        if self.namespace.is_some() {
            flags |= TargetAnalyticFlags::NAMESPACE;
        }
        if let Some(path) = &self.path {
            match path {
                Target::Pod(target) => {
                    flags |= TargetAnalyticFlags::POD;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::Deployment(target) => {
                    flags |= TargetAnalyticFlags::DEPLOYMENT;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::Rollout(target) => {
                    flags |= TargetAnalyticFlags::ROLLOUT;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::Job(target) => {
                    flags |= TargetAnalyticFlags::JOB;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::CronJob(target) => {
                    flags |= TargetAnalyticFlags::CRON_JOB;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::StatefulSet(target) => {
                    flags |= TargetAnalyticFlags::STATEFUL_SET;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::Service(target) => {
                    flags |= TargetAnalyticFlags::SERVICE;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::ReplicaSet(target) => {
                    flags |= TargetAnalyticFlags::REPLICA_SET;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::Label(target) => {
                    flags |= TargetAnalyticFlags::LABEL;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::Serverless(target) => {
                    flags |= TargetAnalyticFlags::SERVERLESS;
                    if target.container.is_some() {
                        flags |= TargetAnalyticFlags::CONTAINER;
                    }
                }
                Target::Targetless => {
                    // Targetless is essentially 0, so no need to set any flags.
                }
            }
        }
        analytics.add("target_mode", flags.bits())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rstest::rstest;

    use super::*;
    use crate::config::{ConfigContext, MirrordConfig};

    #[rstest]
    #[case(None, None,
        TargetConfig {
            path: None,
            namespace: None,
            ..Default::default()
        }
    )] // Nothing specified - no target config (targetless mode).
    #[case(
        None,
        Some("ns"),
        TargetConfig{
            path: None,
            namespace: Some("ns".to_owned()),
            ..Default::default()
        }
    )] // Namespace without target - error.
    #[case(
        Some("pod/foo"),
        None,
        TargetConfig{
            path: Some(Target::Pod(PodTarget {pod: "foo".to_owned(), container: None})),
            namespace: None,
            ..Default::default()
        }
    )] // Only pod specified
    #[case(
        Some("pod/foo/container/bar"),
        None,
        TargetConfig{
            path: Some(Target::Pod(PodTarget {
                pod: "foo".to_owned(),
                container: Some("bar".to_owned())
            })),
            namespace: None,
            ..Default::default()
        }
    )] // Pod and container specified.
    #[case(
        Some("pod/foo"),
        Some("baz"),
        TargetConfig{
            path: Some(Target::Pod(PodTarget {pod: "foo".to_owned(), container: None})),
            namespace: Some("baz".to_owned()),
            ..Default::default()
        }
    )] // Pod and namespace specified.
    #[case(
        Some("rollout/foo"),
        None,
        TargetConfig{
            path: Some(Target::Rollout(RolloutTarget {
                rollout: "foo".to_owned(),
                container: None
            })),
            namespace: None,
            ..Default::default()
        }
    )] // Rollout specified.
    #[case(
        Some("label/app=biskupin,tier=web/container/zamek-w-besiekierach"),
        None,
        TargetConfig {
            path: Some(Target::Label(label::LabelTarget {
                labels: BTreeMap::from([
                    ("app".to_owned(), "biskupin".to_owned()),
                    ("tier".to_owned(), "web".to_owned()),
                ]),
                container: Some("zamek-w-besiekierach".to_owned()),
            })),
            namespace: None,
            ..Default::default()
        }
    )] // Labels and container specified.
    fn default(
        #[case] path_env: Option<&str>,
        #[case] namespace_env: Option<&str>,
        #[case] expected_target_config: TargetConfig,
    ) {
        let mut cfg_context = ConfigContext::default()
            .override_env_opt("MIRRORD_IMPERSONATED_TARGET", path_env)
            .override_env_opt("MIRRORD_TARGET_NAMESPACE", namespace_env)
            .strict_env(true);
        let generated_target_config = TargetFileConfig::default()
            .generate_config(&mut cfg_context)
            .unwrap();

        assert_eq!(expected_target_config, generated_target_config);
    }

    /// Test parsing the configuration when the env vars are not set.
    #[rstest]
    // advanced variant, namespace only.
    #[case(
        r#"{ "namespace": "my-test-namespace" }"#,
        TargetConfig {
            path: None,
            namespace: Some("my-test-namespace".to_owned()),
            ..Default::default()
        }
    )]
    // simple variant of file config - path string, not an object.
    #[case(
        r#""pod/my-cool-pod""#,
        TargetConfig{
            path: Some(Target::Pod(PodTarget {pod: "my-cool-pod".to_owned(), container: None})),
            namespace: None,
            ..Default::default()
        }
    )]
    // advanced variant of file config.
    #[case(
        r#"{ "path": "pod/my-cool-pod" }"#,
        TargetConfig{
            path: Some(Target::Pod(PodTarget {pod: "my-cool-pod".to_owned(), container: None})),
            namespace: None,
            ..Default::default()
        }
    )]
    // advanced variant of file config, with object as path.
    #[case(
        r#"{
            "path": {
                "pod": "my-cool-pod"
            }
        }"#,
        TargetConfig{
            path: Some(Target::Pod(PodTarget {pod: "my-cool-pod".to_owned(), container: None})),
            namespace: None,
            ..Default::default()
        }
    )]
    // advanced variant of file config with a label target.
    #[case(
        r#"{
            "path": {
                "labels": {
                    "argocd.argoproj.io/instance": "biskupin"
                },
                "container": "php"
            }
        }"#,
        TargetConfig {
            path: Some(Target::Label(label::LabelTarget {
                labels: BTreeMap::from([(
                    "argocd.argoproj.io/instance".to_owned(),
                    "biskupin".to_owned(),
                )]),
                container: Some("php".to_owned()),
            })),
            namespace: None,
            ..Default::default()
        }
    )]
    fn parse_target_config_from_json(
        #[case] config_json_string: &str,
        #[case] mut expected_target_config: TargetConfig,
    ) {
        // First test without env vars.
        let mut cfg_context = ConfigContext::default().strict_env(true);
        let target_file_config: TargetFileConfig =
            serde_json::from_str(config_json_string).unwrap();
        let target_config: TargetConfig = target_file_config
            .generate_config(&mut cfg_context)
            .unwrap();
        assert_eq!(target_config, expected_target_config);

        // Now test that the namespace is set (overridden) by the env var.
        let namespace = "override-namespace";
        expected_target_config.namespace = Some(namespace.to_owned());
        let mut cfg_context = ConfigContext::default()
            .override_env("MIRRORD_TARGET_NAMESPACE", namespace)
            .strict_env(true);
        let target_file_config: TargetFileConfig =
            serde_json::from_str(config_json_string).unwrap();
        let target_config: TargetConfig = target_file_config
            .generate_config(&mut cfg_context)
            .unwrap();
        assert_eq!(target_config, expected_target_config);
    }

    #[test]
    fn targetless_json_roundtrips_as_null() {
        let serialized = serde_json::to_value(Target::Targetless).unwrap();

        assert_eq!(serialized, serde_json::Value::Null);
        assert_eq!(
            serde_json::from_value::<Target>(serialized).unwrap(),
            Target::Targetless
        );
    }

    #[test]
    fn advanced_file_target_serialization_uses_file_config_shape() {
        let targetless = TargetFileConfig::Advanced {
            path: Some(Target::Targetless),
            namespace: Some("bear-namespace".to_owned()),
            tag_filter: None,
            jq_filter: None,
        };
        let pod = TargetFileConfig::Advanced {
            path: Some(Target::Pod(PodTarget {
                pod: "bear-pod".to_owned(),
                container: None,
            })),
            namespace: None,
            tag_filter: None,
            jq_filter: None,
        };

        assert_eq!(
            serde_json::to_value(targetless).unwrap(),
            serde_json::json!({
                "path": "targetless",
                "namespace": "bear-namespace",
            })
        );
        assert_eq!(
            serde_json::to_value(pod).unwrap(),
            serde_json::json!({"path": {"pod": "bear-pod"}})
        );
    }

    #[test]
    fn label_target_string_roundtrips_and_requires_operator() {
        let target = Target::Label(label::LabelTarget {
            labels: BTreeMap::from([
                ("app".to_owned(), "biskupin".to_owned()),
                ("tier".to_owned(), "web".to_owned()),
            ]),
            container: Some("zamek-w-besiekierach".to_owned()),
        });

        assert!(target.requires_operator());
        assert_eq!(target.to_string().parse::<Target>().unwrap(), target);
        assert!(TargetType::all().all(|target_type| target_type != TargetType::Label));
    }

    #[rstest]
    #[case("pod/foo/container/bar/baz")]
    #[case("deployment/foo/container/bar/baz")]
    fn target_path_rejects_trailing_segments(#[case] path: &str) {
        assert!(matches!(
            Target::from_str(path),
            Err(ConfigError::InvalidTargetPath(_))
        ));
    }

    /// An ECS replica id is its task ARN, which contains `/`.
    #[test]
    fn serverless_target_path_keeps_a_replica_id_with_slashes() {
        let arn = "arn:aws:ecs:us-east-1:123456789012:task/my-cluster/0123abcd";
        let path = format!("serverless/orders/container/{arn}");
        let target = Target::from_str(&path).unwrap();

        assert_eq!(
            target,
            Target::Serverless(serverless::ServerlessTarget {
                serverless: "orders".to_owned(),
                container: Some(arn.to_owned()),
            })
        );
        assert_eq!(target.to_string(), path);
    }
}
