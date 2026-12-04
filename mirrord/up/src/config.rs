use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Not,
    path::{Path, PathBuf},
    sync::Arc,
};

use itertools::Itertools;
use miette::Diagnostic;
use mirrord_analytics::{Analytics, CollectAnalytics};
use mirrord_config::{
    LayerConfig, LayerFileConfig,
    config::{ConfigContext, ConfigError, EnvKey, MirrordConfig},
    feature::{
        FeatureFileConfig,
        copy_target::CopyTargetConfig,
        database_branches::{
            AllSplitConfigDbBranches, BranchCopyMode, DatabaseBranchesConfig, SplitConfigCopy,
            SplitConfigDbBranches, SplitConfigRequest, SplitConfigRequestWithCopy,
        },
        env::{EnvConfig, EnvFileConfig},
        network::incoming::{
            IncomingMode,
            http_filter::{HttpFilterConfig, HttpFilterFileConfig},
        },
        preview::{PreviewAutoscaleConfig, PreviewFileConfig},
        split_queues::{QueueKind, QueueMode, SplitQueuesConfig},
    },
    target::{Target, TargetType, deployment::DeploymentTarget},
};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, Unexpected, Visitor, value::MapAccessDeserializer},
};
use strum::VariantArray;
use strum_macros::{Display, IntoStaticStr, VariantArray};
use thiserror::Error;

use crate::{UpError, kube_context::UpKubeContext};

/// A built-in mode. Also the `incoming` of a custom mode: how the service handles incoming traffic.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    VariantArray,
    IntoStaticStr,
    Display,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ServiceMode {
    /// Incoming traffic is split between the local and the original service using HTTP filtering.
    ///
    /// Uses the service's `http_filter` if set. Otherwise, requests with a header matching the
    /// regex `baggage: .*mirrord-session={key}.*` go to the local service, where `{key}` is the
    /// session key.
    #[default]
    Split,

    /// The local service takes over *all* incoming traffic: the target workload is copied and the
    /// original is scaled down to zero.
    ///
    /// The service's `http_filter` is ignored, with a warning. The target must support
    /// `copy_target` with `scale_down`.
    #[schemars(extend("x-mirrord-plan" = mirrord_config::plan::Plan::Team))]
    Replace,

    /// Incoming traffic is mirrored to the local service, leaving traffic to the original service
    /// unaltered.
    ///
    /// Uses the service's `http_filter` if set. Otherwise, requests with a header matching the
    /// regex `baggage: .*mirrord-session={key}.*` are mirrored, where `{key}` is the session key.
    // The fallback filter is built in `ServiceConfig::assemble`.
    Mirror,
}

impl From<ServiceMode> for Arc<str> {
    fn from(mode: ServiceMode) -> Self {
        <&str>::from(mode).into()
    }
}

impl ServiceMode {
    /// The built-in mode named `name`, if there is one.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::VARIANTS
            .iter()
            .copied()
            .find(|mode| <&str>::from(mode) == name)
    }
}

#[allow(clippy::from_over_into)]
impl Into<IncomingMode> for ServiceMode {
    fn into(self) -> IncomingMode {
        match self {
            ServiceMode::Split | ServiceMode::Replace => IncomingMode::Steal,
            ServiceMode::Mirror => IncomingMode::Mirror,
        }
    }
}

/// How a custom mode splits the service's queues.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum QueueSplitMode {
    /// Messages matching the session are consumed by the local service only
    /// (`queue_mode: steal`).
    Split,

    /// Messages matching the session reach both the local and the original service
    /// (`queue_mode: mirror`).
    Mirror,
}

impl From<QueueSplitMode> for QueueMode {
    fn from(mode: QueueSplitMode) -> Self {
        match mode {
            QueueSplitMode::Split => QueueMode::Steal,
            QueueSplitMode::Mirror => QueueMode::Mirror,
        }
    }
}

/// Which DB branches a mode requests.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DbBranching {
    /// Branches of every database defined on the workload's `MirrordSplitConfig`, created empty.
    Empty,
    /// Like `empty`, with the source database's schema copied.
    Schema,
    /// Like `empty`, with the source database's schema and data copied.
    All,
    /// Branches of every database defined on the workload's `MirrordSplitConfig`, each copied
    /// with its own `copy.mode`.
    Inherit,
    /// No branches: the service runs against the source databases.
    Off,
}

/// A custom mode, defined under `modes` and selected by name with `default_mode` or
/// `mirrord up --mode`.
///
/// An entry named after a built-in mode (`split`, `replace`, `mirror`) may set only
/// `db_branching`, which then applies to that built-in mode for every service.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModeConfig {
    /// How incoming traffic is handled, as in the built-in mode of the same name. Defaults to
    /// `split`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming: Option<ServiceMode>,

    /// How the service's queues are split. When not set, every queue defined in the cluster is
    /// split like `incoming`: mirrored with `incoming: mirror`, stolen (`queue_mode: steal`)
    /// otherwise.
    ///
    /// Ignored with `incoming: replace`, which doesn't split queues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queues: Option<QueueSplitMode>,

    /// Which DB branches the service requests, from the `dbBranches` defined on the workload's
    /// `MirrordSplitConfig`: `empty`, `schema` or `all` to copy every one with that copy mode,
    /// `inherit` to copy each with its own, `off` for none. Applies whatever `incoming` is, and
    /// is ignored with a message when the target isn't a single workload.
    ///
    /// When not set, a mode whose `incoming` is `split` or `mirror` requests the same branches as
    /// `inherit` when the target is a single workload, but runs against the source databases
    /// instead of failing when the operator can't branch or there is nothing to branch. With
    /// `incoming: replace` it requests none. A service that sets `db_branches` itself keeps
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_branching: Option<DbBranching>,
}

impl ModeConfig {
    /// The mode named `name`: a built-in one, with the `db_branching` of its entry under
    /// `modes` if it has one, or a custom one defined under `modes`.
    pub fn named(modes: &BTreeMap<Arc<str>, ModeConfig>, name: &str) -> Result<Self, UnknownMode> {
        if let Some(builtin) = ServiceMode::from_name(name) {
            return Ok(Self {
                db_branching: modes.get(name).and_then(|entry| entry.db_branching),
                ..builtin.into()
            });
        }

        if let Some(mode) = modes.get(name) {
            return Ok(mode.clone());
        }

        let known = ServiceMode::VARIANTS
            .iter()
            .map(|mode| Arc::from(<&str>::from(mode)))
            .chain(
                modes
                    .keys()
                    .filter(|name| ServiceMode::from_name(name).is_none())
                    .cloned(),
            )
            .collect::<Vec<_>>();

        let suggestion =
            crate::closest_name(name, &known.iter().map(AsRef::as_ref).collect::<Vec<_>>())
                .map(Arc::from);

        Err(UnknownMode {
            name: name.into(),
            suggestion,
            known,
        })
    }

    /// How incoming traffic is handled.
    pub fn incoming(&self) -> ServiceMode {
        self.incoming.unwrap_or_default()
    }
}

impl From<ServiceMode> for ModeConfig {
    /// The built-in mode as a custom one: its queues follow `incoming`, as they do for a custom
    /// mode without `queues`.
    fn from(incoming: ServiceMode) -> Self {
        Self {
            incoming: Some(incoming),
            ..Self::default()
        }
    }
}

/// Whether the service runs with `mirrord exec` or `mirrord container`.
#[derive(
    Clone,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Default,
    IntoStaticStr,
    Display,
    VariantArray,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum RunType {
    /// Run `command` as a local process with `mirrord exec`.
    #[default]
    Exec,

    /// Run `command` with `mirrord container`. The command must start a container, e.g.
    /// `["docker", "run", "my-image"]`.
    Container,
}

/// Includes all information necessary to build the `mirrord` command
/// for this session.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub struct RunConfig {
    /// Whether to run `command` with `mirrord exec` or `mirrord container`.
    ///
    /// Defaults to `exec`.
    #[serde(default)]
    pub r#type: RunType,

    /// Working directory for `command`. Relative paths are resolved against the directory that
    /// contains `mirrord-up.yaml`, and the directory must exist.
    ///
    /// Only supported with `type` `exec`. When not set, `command` runs in the directory
    /// `mirrord up` was started from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,

    /// The command to run, as a list of the program and its arguments, e.g.
    /// `["npm", "run", "dev"]`.
    pub command: Vec<String>,

    /// A command to run to completion before the service's mirrord session starts, as a list of
    /// the program and its arguments, e.g. `["npm", "run", "build"]`.
    ///
    /// Runs locally without mirrord, in the same directory as `command`. The session starts
    /// only if it exits successfully; if it fails, this service is not started and the other
    /// services keep running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_command: Vec<String>,
}

/// Settings applied to every service.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct CommonConfig {
    /// Accept invalid TLS certificates (e.g. self-signed) from the Kubernetes API server. When not
    /// set, the value from the kubeconfig is used.
    pub(crate) accept_invalid_certificates: Option<bool>,

    /// Whether to use the mirrord operator. When not set, mirrord tries the operator and continues
    /// without it if that fails.
    pub(crate) operator: Option<bool>,

    /// Whether mirrord sends telemetry data to MetalBear cloud.
    pub(crate) telemetry: Option<bool>,

    /// Kube context to use for all services, from your kubeconfig.
    ///
    /// A service's own `context` takes precedence, and `mirrord up --context` takes precedence
    /// over both. When none is set, the global config's `kube_context` is used, then the
    /// kubeconfig's current context.
    pub(crate) context: Option<Arc<str>>,

    /// Sets the OpenTelemetry baggage value for every service. The `BAGGAGE` environment
    /// variable takes precedence.
    #[schemars(extend("x-mirrord-plan" = mirrord_config::plan::Plan::Team))]
    pub(crate) baggage: Option<String>,

    /// Preview environment settings for every service of `mirrord preview up`. A service's own
    /// `preview` takes precedence, setting by setting.
    ///
    /// ```yaml
    /// preview:
    ///   autoscale: true
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-mirrord-plan" = mirrord_config::plan::Plan::Team))]
    pub(crate) preview: Option<PreviewUpConfig>,
}

/// Preview environment settings of `mirrord preview up`, under `common.preview` for every service
/// and under `services.*.preview` for one.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PreviewUpConfig {
    /// Scale the service's preview pods the way the target scales, by copying the target's
    /// `HorizontalPodAutoscaler`. Maps to
    /// [`feature.preview.autoscale`](https://metalbear.com/mirrord/docs/config/options#feature-preview-autoscale):
    /// `false` (the default) runs 1 pod, `true` copies the target's autoscaler from 1 pod up to
    /// its maximum, and `{ min: 4, max: 12 }` or `{ max: 12 }` copies it within these bounds.
    ///
    /// Under `common`, a service whose target has no autoscaler runs 1 pod; under a service, such
    /// a target fails the service's preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) autoscale: Option<PreviewAutoscaleConfig>,
}

impl CommonConfig {
    /// The mirrord config every service is assembled from: these settings plus whatever
    /// `context` takes from the environment.
    fn base_config(&self, context: &mut ConfigContext) -> Result<LayerConfig, ConfigError> {
        let autoscale = self.preview.and_then(|preview| preview.autoscale);
        LayerFileConfig {
            accept_invalid_certificates: self.accept_invalid_certificates,
            operator: self.operator,
            telemetry: self.telemetry,
            baggage: self.baggage.clone(),
            feature: autoscale.is_some().then(|| FeatureFileConfig {
                preview: Some(PreviewFileConfig {
                    autoscale,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
        .generate_config(context)
    }
}

/// The target workload of a service.
// Separate from [`mirrord_config::target::TargetConfig`] because we use custom serde attributes
// for this that we don't want on the other one.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct SpecifiedTarget {
    /// The workload to target, e.g. `deployment/my-app` or `pod/my-pod/container/my-container`.
    ///
    /// When not set, `mirrord up` looks for a deployment, statefulset, rollout or pod (in that
    /// order) named after the service.
    #[serde(
        default,
        deserialize_with = "mirrord_config::util::string_or_struct_option",
        serialize_with = "serialize_path",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(schema_with = "mirrord_config::target::make_simple_target_custom_schema")]
    pub(crate) path: Option<Target>,

    /// Namespace of the target workload. Defaults to the namespace of the kube context.
    ///
    /// For a serverless target, the environment of its service in sessions-manager, `default`
    /// when not set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) namespace: Option<Arc<str>>,
}

/// The three states a service's `target` field can be in.
#[derive(Clone, Debug, PartialEq)]
pub enum TargetConfig {
    /// `target: none`
    Targetless,

    /// Traditional `target: { path: "pod/path", namespace: "some_namespace" }` syntax
    Specified(SpecifiedTarget),
}

impl Default for TargetConfig {
    fn default() -> Self {
        Self::UNSPECIFIED
    }
}

// Hand-written to match the hand-written `Deserialize` impl below.
impl JsonSchema for TargetConfig {
    fn schema_name() -> Cow<'static, str> {
        "TargetConfig".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "anyOf": [
                {
                    "description": "Run targetless.",
                    "const": "none"
                },
                generator.subschema_for::<SpecifiedTarget>(),
                {
                    "description": "An empty `target`, treated as if it were not set.",
                    "type": "null"
                }
            ]
        })
    }
}

impl From<SpecifiedTarget> for TargetConfig {
    fn from(value: SpecifiedTarget) -> Self {
        Self::Specified(value)
    }
}

impl<'de> Deserialize<'de> for TargetConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct TargetVisitor;
        const EXPECTED: &str = "`none`, a target mapping, or nothing at all";

        impl<'de> Visitor<'de> for TargetVisitor {
            type Value = TargetConfig;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(EXPECTED)
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                SpecifiedTarget::deserialize(MapAccessDeserializer::new(map))
                    .map(TargetConfig::Specified)
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if v == "none" {
                    return Ok(TargetConfig::Targetless);
                }

                // `invalid_value` has no list of allowed names for the parse error to suggest
                // from, so the hint goes in the expected text.
                let expected: Cow<str> = match crate::closest_name(v, &["none"]) {
                    Some(closest) => format!("{EXPECTED}; did you mean `{closest}`?").into(),
                    None => EXPECTED.into(),
                };
                Err(serde::de::Error::invalid_value(
                    Unexpected::Str(v),
                    &expected.as_ref(),
                ))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(TargetConfig::UNSPECIFIED)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                deserializer.deserialize_any(self)
            }
        }

        deserializer.deserialize_option(TargetVisitor)
    }
}

impl TargetConfig {
    pub const UNSPECIFIED: Self = Self::Specified(SpecifiedTarget {
        path: None,
        namespace: None,
    });

    #[cfg(test)]
    fn unwrap_specified(&self) -> &SpecifiedTarget {
        match self {
            TargetConfig::Specified(specified_target) => specified_target,
            _ => panic!("did not parse as TargetConfig::Specified, parsed as {self:?}"),
        }
    }

    /// `true` for `target: none` and for `path: targetless`: the service runs without a target.
    pub(crate) fn is_targetless(&self) -> bool {
        match self {
            Self::Targetless => true,
            Self::Specified(SpecifiedTarget { path, .. }) => {
                matches!(path, Some(Target::Targetless))
            }
        }
    }

    /// Return a [`mirrord_config::target::TargetConfig`] when we have a path or are explicitly
    /// targetless, OR an [`UnresolvedTarget`] otherwise, when we need to resolve the target
    /// workload by querying the cluster against `name` using `kube_context`.
    fn as_resolved(
        &self,
        name: &Arc<str>,
        kube_context: Option<Arc<str>>,
    ) -> Result<mirrord_config::target::TargetConfig, UnresolvedTarget> {
        match self {
            Self::Targetless => Ok(mirrord_config::target::TargetConfig::default()),

            Self::Specified(SpecifiedTarget {
                path: None,
                namespace,
            }) => Err(UnresolvedTarget {
                workload_name: Arc::clone(name),
                namespace: namespace.clone(),
                kube_context,
            }),

            // `path: targetless` runs as `target: none` does, without a path. `Target::Targetless`
            // serializes as `null`, which a service's `config_patch` merge can't read back.
            Self::Specified(SpecifiedTarget {
                path: Some(Target::Targetless),
                namespace,
            }) => Ok(mirrord_config::target::TargetConfig {
                path: None,
                namespace: namespace.as_deref().map(Into::into),
                tag_filter: None,
                jq_filter: None,
            }),

            Self::Specified(SpecifiedTarget {
                path: path @ Some(_),
                namespace,
            }) => Ok(mirrord_config::target::TargetConfig {
                path: path.clone(),
                namespace: namespace.as_deref().map(Into::into),
                tag_filter: None,
                jq_filter: None,
            }),
        }
    }
}

impl Serialize for TargetConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            TargetConfig::Targetless => serializer.serialize_str("none"),
            TargetConfig::Specified(specified) => specified.serialize(serializer),
        }
    }
}

fn serialize_path<S>(path: &Option<Target>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match path {
        Some(target) => serializer.serialize_str(&target.to_string()),
        None => serializer.serialize_none(),
    }
}

/// Inlines `T`'s schema without its `description` and its properties' `title`s.
///
/// Used for mirrord-config types whose docs are written for `mirrord.json` and don't apply to
/// `mirrord-up.yaml`. The field's own doc comment becomes the description instead.
fn inline_schema_without_docs<T: JsonSchema>(generator: &mut SchemaGenerator) -> Schema {
    let mut schema = T::json_schema(generator);
    schema.remove("description");

    if let Some(serde_json::Value::Object(properties)) = schema.get_mut("properties") {
        for property in properties
            .values_mut()
            .filter_map(serde_json::Value::as_object_mut)
        {
            property.remove("title");
        }
    }

    schema
}

/// Reads a mode entry with no value (`watch:` in YAML) as a mode with every default, as
/// `common:` with no value is. The schema accepts it too.
fn deserialize_modes<'de, D>(deserializer: D) -> Result<BTreeMap<Arc<str>, ModeConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        BTreeMap::<Arc<str>, Option<ModeConfig>>::deserialize(deserializer)?
            .into_iter()
            .map(|(name, mode)| (name, mode.unwrap_or_default()))
            .collect(),
    )
}

fn default_mode_name() -> Arc<str> {
    ServiceMode::default().into()
}

/// A built-in mode, documented, or the name of one under `modes`.
fn mode_name_schema(generator: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "anyOf": [
            generator.subschema_for::<ServiceMode>(),
            {
                "description": "A mode defined under `modes`.",
                "type": "string"
            }
        ]
    })
}

/// Per-service configuration.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// The remote workload this service runs against.
    ///
    /// - `none`: run targetless.
    /// - A mapping with `path` and/or `namespace`: run against that workload.
    /// - Not set: `mirrord up` looks for a deployment, statefulset, rollout or pod (in that order)
    ///   named after the service.
    #[serde(default)]
    pub(crate) target: TargetConfig,

    /// Environment variable settings for the local process.
    ///
    /// For example:
    ///
    /// ```yaml
    /// env:
    ///   include: "DATABASE_USER;PUBLIC_*"
    ///   override:
    ///     LOG_LEVEL: debug
    /// ```
    #[serde(default)]
    #[schemars(schema_with = "inline_schema_without_docs::<EnvFileConfig>")]
    pub(crate) env: EnvConfig,

    /// How incoming traffic and queue messages are shared between the local and the original
    /// service: a built-in mode or one defined under `modes`. Defaults to `split`.
    ///
    /// `mirrord up --mode` overrides this for every service.
    #[serde(default = "default_mode_name")]
    #[schemars(schema_with = "mode_name_schema")]
    pub(crate) default_mode: Arc<str>,

    /// HTTP filter that selects which requests reach the local service in `split` and `mirror`
    /// modes.
    ///
    /// When not set, requests with a header matching the regex
    /// `baggage: .*mirrord-session={key}.*` are selected, where `{key}` is the session key.
    /// Ignored in `replace` mode. For example:
    ///
    /// ```yaml
    /// http_filter:
    ///   header_filter: "^x-debug: true$"
    /// ```
    #[serde(default)]
    #[schemars(schema_with = "inline_schema_without_docs::<HttpFilterFileConfig>")]
    pub(crate) http_filter: HttpFilterConfig,

    /// Ports whose incoming traffic is not stolen or mirrored.
    #[serde(default)]
    pub(crate) ignore_ports: BTreeSet<u16>,

    /// Don't launch this service unless it is named on the `mirrord up` command line, and don't
    /// preview it with `mirrord preview sync` unless `--image` or `MIRRORD_<SERVICE>_IMAGE` gives
    /// it an image. `mirrord preview up` ignores it: an image alone picks its services. Defaults
    /// to `false`.
    #[serde(default)]
    pub(crate) skip: bool,

    /// Kube context to use for this service, from your kubeconfig.
    ///
    /// Takes precedence over `common.context`. `mirrord up --context` takes precedence over both.
    #[serde(default)]
    pub(crate) context: Option<Arc<str>>,

    /// A JSON merge patch (RFC 7396) applied to the mirrord config generated for this service.
    ///
    /// Not to be relied upon, `mirrord up` tries to do the right thing by default, so you should
    /// only reach for this when truly needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) config_patch: Option<serde_json::Value>,

    /// How to launch the service's local process.
    pub(crate) run: RunConfig,

    /// How `mirrord preview sync` previews the service with local code: the local directories
    /// that it syncs into the service's preview pod, and how the pod runs them. The preview runs
    /// the image from `--image` or `MIRRORD_<SERVICE>_IMAGE`, or the target's image without one.
    /// For example:
    ///
    /// ```yaml
    /// sync:
    ///   files:
    ///     - local: frontend
    ///       remote: /app
    ///   prepare:
    ///     command: ["npm", "ci"]
    ///     directory: /app
    ///     triggered_by: ["frontend/package-lock.json"]
    ///   run:
    ///     command: ["npm", "run", "dev"]
    ///     directory: /app
    /// ```
    ///
    /// `mirrord up` and `mirrord preview up` ignore this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-mirrord-plan" = mirrord_config::plan::Plan::Enterprise))]
    pub(crate) sync: Option<SyncConfig>,

    /// Preview environment settings of this service for `mirrord preview up`, which take
    /// precedence over `common.preview` setting by setting.
    ///
    /// `mirrord up` ignores this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-mirrord-plan" = mirrord_config::plan::Plan::Team))]
    pub(crate) preview: Option<PreviewUpConfig>,
}

/// How `mirrord preview sync` previews a service with local code.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncConfig {
    /// The local directories to sync into the preview pod.
    pub files: Vec<SyncEntry>,

    /// The command that prepares the synced code for the app in the preview pod, such as an
    /// install of its dependencies. Needs `run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<PrepareConfig>,

    /// How the preview pod runs the app on the synced code. Without it, the preview's container
    /// runs its own command, which suits an image that serves the synced files as they change,
    /// such as nginx.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<SyncRunConfig>,
}

/// The command that prepares a service's synced code in its preview pod.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrepareConfig {
    /// The command to run, as a list of the program and its arguments, e.g. `["npm", "ci"]`. It
    /// runs in the preview's container before the app starts, and again after a sync that
    /// changes a file that `triggered_by` matches. The app restarts once it succeeds.
    pub command: Vec<String>,

    /// The absolute working directory of `command` in the preview's container, e.g. `/app`.
    /// When not set, `command` runs in the working directory of the container, which is `/` for
    /// an image without a `WORKDIR`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,

    /// The files whose changes run `command` again, as globs relative to the directory that
    /// contains `mirrord-up.yaml`, e.g. `frontend/package-lock.json`. Each must lie under the
    /// `local` of a `sync.files` entry. The preview pod reads every file that a glob matches after
    /// each sync, including the files that `command` wrote, so a glob with `**` over a
    /// directory such as `node_modules` hashes every match on every sync. Name the files, such
    /// as `frontend/package-lock.json` or `packages/*/package.json`, to keep that cheap.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggered_by: Vec<PathBuf>,

    /// The absolute paths in the container that `command` writes to outside every `sync`
    /// `remote`, e.g. `/usr/local/lib/python3.12/site-packages`. The preview keeps them on the
    /// volume that holds the synced code, so the files that `command` wrote survive a restart of
    /// the pod. A path under a `remote` is on that volume already and needs no entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persist: Vec<String>,
}

/// How the preview pod of a service with `sync` runs the app.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncRunConfig {
    /// The command that runs the app in the preview's container, as a list of the program and
    /// its arguments, e.g. `["npm", "run", "dev"]`. It replaces the container's own command.
    pub command: Vec<String>,

    /// The absolute working directory of `command` in the preview's container, e.g. `/app`.
    /// When not set, `command` runs in the working directory of the container, which is `/` for
    /// an image without a `WORKDIR`.
    /// A directory that the image doesn't have is created as the app's user, so an app that
    /// doesn't run as root needs a parent directory that it can write to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,

    /// When the preview pod restarts the app: `on_prepare` restarts it only after `prepare`
    /// runs, which suits a dev server that reloads changed files on its own, and `on_sync`
    /// restarts it after every sync. Defaults to `on_prepare`.
    #[serde(default)]
    pub restart: SyncRestart,
}

/// When the preview pod restarts the app. A successful `prepare` always restarts it, because the
/// app must run on what `prepare` wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncRestart {
    /// Only after `prepare` runs.
    #[default]
    OnPrepare,

    /// After every sync.
    OnSync,
}

/// One local directory that `mirrord preview sync` syncs into a preview pod.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncEntry {
    /// The local directory to sync. A relative path is resolved against the directory that
    /// contains `mirrord-up.yaml`. A sync leaves out `.git`, `.jj`, the paths that git ignores
    /// and the paths that `ignore` leaves out. Those paths keep what the pod has at them, such as
    /// the image's files or what `prepare` wrote, and every other path in `remote` holds the
    /// local tree.
    pub local: PathBuf,

    /// The absolute path in the preview's container that holds the synced directory. A sync makes
    /// it a mirror of `local`, so it deletes what the image has there, except at the paths that
    /// the sync leaves out (see `local`).
    pub remote: String,

    /// More paths that a sync leaves out, written as the lines of a `.gitignore` in `local`,
    /// e.g. `coverage/`. They take precedence over git's rules, so a `!` line syncs a file that
    /// a `.gitignore` excludes, e.g. `!.env.preview`. A `!` line can't bring back a file in an
    /// ignored directory, as in git.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
}

/// Top-level `mirrord-up.yaml` configuration.
///
/// The file is rendered as a template before parsing: `{{ key }}` inserts the session key, and
/// `{{ git_branch }}` inserts the current git branch when there is one.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct UpConfig {
    /// Settings applied to all services.
    #[serde(default)]
    #[schemars(extend("x-mirrord-plan" = mirrord_config::plan::Plan::Oss))]
    pub common: CommonConfig,
    /// Custom modes keyed by name, selected with a service's `default_mode` or
    /// `mirrord up --mode`. An entry named after a built-in mode (`split`, `replace`, `mirror`)
    /// may set only `db_branching`.
    #[serde(
        default,
        deserialize_with = "deserialize_modes",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    #[schemars(
        with = "BTreeMap<Arc<str>, Option<ModeConfig>>",
        extend("x-mirrord-plan" = mirrord_config::plan::Plan::Oss)
    )]
    pub modes: BTreeMap<Arc<str>, ModeConfig>,
    /// Per-service configurations keyed by service name.
    #[schemars(extend("x-mirrord-plan" = mirrord_config::plan::Plan::Oss))]
    pub services: HashMap<Arc<str>, ServiceConfig>,
}

/// A selected `mirrord up` configuration that would delegate to commands unsupported on Windows.
#[derive(Debug, Error, Diagnostic)]
pub enum WindowsSupportError {
    /// A service uses `mirrord container`.
    #[error("`mirrord container` is not supported on Windows for service: {0}")]
    Container(Arc<str>),

    /// One or more exec services would be rerouted through mirrord for CI.
    #[error("mirrord for CI is not supported on Windows")]
    Ci,
}

/// The settings of `common` in a `mirrord-up.yaml` that end up in the mirrord config generated
/// for each service, with the `mirrord.json` option each one sets. Their own settings map onto the
/// same names below that option. `context` is applied through the kube context `mirrord up`
/// picks, the others by [`ServiceConfig::assemble`], which this must be changed along with.
pub const COMMON_LAYER_PATHS: &[(&str, &str)] = &[
    ("accept_invalid_certificates", "accept_invalid_certificates"),
    ("operator", "operator"),
    ("telemetry", "telemetry"),
    ("context", "kube_context"),
    ("baggage", "baggage"),
    ("preview", "feature.preview"),
];

/// The settings of a service in a `mirrord-up.yaml` that [`ServiceConfig::assemble`] copies into
/// the mirrord config it generates for the service, with the `mirrord.json` option each one sets,
/// and must be changed along with it. Their own settings map onto the same names below that
/// option (e.g. `http_filter.header_filter`); a service's `config_patch` is a mirrord config
/// itself. Settings missing here, like `run`, only steer `mirrord up`.
pub const SERVICE_LAYER_PATHS: &[(&str, &str)] = &[
    ("context", "kube_context"),
    ("target", "target"),
    ("env", "feature.env"),
    ("default_mode", "feature.network.incoming.mode"),
    ("http_filter", "feature.network.incoming.http_filter"),
    ("ignore_ports", "feature.network.incoming.ignore_ports"),
    ("preview", "feature.preview"),
];

impl ServiceConfig {
    /// The name of the mode this service runs in, unless `mirrord up --mode` overrides it.
    pub fn default_mode(&self) -> &str {
        &self.default_mode
    }

    /// Build a ([`LayerConfig`], [`RunConfig`]) pair for this service, on top of `base` from
    /// [`CommonConfig::base_config`].
    ///
    /// Relative `payload_protobuf` paths in `config_patch` resolve from `invocation_directory`,
    /// the directory `mirrord up` is started from (not the service's `run.directory`), or from
    /// the working directory of this process when it's [`None`].
    ///
    /// For [`SessionKind::Preview`], the config is for the service's `mirrord preview up` or
    /// `mirrord preview sync` session instead: it is assembled without `env`, and `mode` is the
    /// `split` mode whatever the service's `default_mode`.
    #[allow(clippy::too_many_arguments)]
    fn assemble(
        mut self,
        service_name: &Arc<str>,
        base: LayerConfig,
        mode: &ModeConfig,
        key: EnvKey,
        resolved_targets: &mut HashMap<UnresolvedTarget, ResolvedTarget>,
        up_context: UpKubeContext,
        invocation_directory: Option<&Path>,
        kind: SessionKind,
    ) -> Result<SubprocessCfg, ConfigPatchErrorKind> {
        let preview = kind == SessionKind::Preview;
        if preview {
            self.default_mode = ServiceMode::Split.into();
            self.env = EnvConfig::default();
        }

        let kube_context = up_context.get_context(self.context.clone());
        let autoscale_origin = self.autoscale_origin(base.feature.preview.autoscale);
        let mut cfg = self.unpatched_config(base, mode, &key, kube_context.clone());

        // `PreviewIncomingConfig` falls back to the anchored `^baggage: ...$` filter only when
        // none is set, and share ingress only serves sessions with exactly that filter, so up's
        // own default must not get in the way.
        if preview && self.http_filter.is_filter_set().not() {
            cfg.feature.network.incoming.http_filter = HttpFilterConfig::default();
        }

        cfg.target = match self.target.as_resolved(service_name, kube_context) {
            Ok(resolved) => resolved,
            Err(unresolved) => match resolved_targets.remove(&unresolved) {
                Some(target) => {
                    assert!(
                        target.resolved.path.is_some(),
                        "resolved workload must have a non-null path"
                    );
                    mirrord_config::target::TargetConfig {
                        path: target.resolved.path,
                        namespace: target.resolved.namespace.as_deref().map(Into::into),
                        tag_filter: None,
                        jq_filter: None,
                    }
                }
                None => panic!(
                    "No resolved entry for `{}` in `resolved_targets`",
                    unresolved.workload_name
                ),
            },
        };

        // Every service of a run shares the key, so services pointing at one entry land on one
        // branch. Branches set in the base config, or by `config_patch` below, take precedence.
        let single_workload = is_single_workload(cfg.target.path.as_ref());
        let all = || SplitConfigDbBranches::All(AllSplitConfigDbBranches::All);
        let copy = |mode| {
            SplitConfigRequest::WithCopy(SplitConfigRequestWithCopy {
                entries: all(),
                copy: SplitConfigCopy { mode },
            })
        };
        let shares_traffic = matches!(mode.incoming(), ServiceMode::Split | ServiceMode::Mirror);
        let request = match mode.db_branching {
            _ if cfg.feature.db_branches.is_empty().not() => None,
            // A mode applies to every service on it, and the line means nothing on these.
            Some(_) if single_workload.not() => None,
            Some(DbBranching::Empty) => Some(copy(BranchCopyMode::Empty)),
            Some(DbBranching::Schema) => Some(copy(BranchCopyMode::Schema)),
            Some(DbBranching::All) => Some(copy(BranchCopyMode::All)),
            Some(DbBranching::Inherit) => Some(SplitConfigRequest::Entries(all())),
            Some(DbBranching::Off) => None,
            // Without the line, modes that share traffic with the original service branch.
            None if shares_traffic && single_workload => Some(SplitConfigRequest::Entries(all())),
            None => None,
        };
        let mut db_branches_origin = match (&request, mode.db_branching) {
            (None, _) => RequestOrigin::Config,
            (Some(_), None) => RequestOrigin::Default,
            (Some(_), Some(_)) => RequestOrigin::ModeLine,
        };
        if let Some(request) = request {
            cfg.feature.db_branches = DatabaseBranchesConfig::FromSplitConfig(request);
        }

        let patch_sets_split_queues = self
            .config_patch
            .as_ref()
            .is_some_and(|patch| patch.pointer("/feature/split_queues").is_some());
        let patch_sets_incoming = self
            .config_patch
            .as_ref()
            .is_some_and(|patch| patch.pointer("/feature/network/incoming").is_some());

        if let Some(patch) = self.config_patch {
            if preview && patch.pointer("/feature/preview/image").is_some() {
                return Err(ConfigPatchErrorKind::PreviewImage);
            }

            // A patch that sets `db_branches` or `split_queues` decides them itself, `[]`
            // included, so whatever it holds afterwards was asked for by the user.
            if patch.pointer("/feature/db_branches").is_some() {
                db_branches_origin = RequestOrigin::Config;
                // The merge would otherwise go into an object form key by key.
                cfg.feature.db_branches = DatabaseBranchesConfig::default();
            }
            cfg = apply_config_patch(cfg, patch, &key, invocation_directory)?;
        }

        // A preview without a target runs no pod to receive traffic. The mode comes from the
        // `split` mode every preview session runs as, not from the service, so it goes back to
        // the default and the targetless check doesn't report it as ignored. A `http_filter`,
        // `ignore_ports` or `config_patch` the service did set stays, and is reported.
        if preview && patch_sets_incoming.not() && cfg.target.is_targetless() {
            cfg.feature.network.incoming.mode = IncomingMode::default();
        }

        // `incoming: replace` splits no queues, and serverless sessions can't split any.
        let splits_queues = matches!(mode.incoming(), ServiceMode::Split | ServiceMode::Mirror)
            && patch_sets_split_queues.not()
            && matches!(
                cfg.target.path,
                Some(Target::Label(_) | Target::Serverless(_))
            )
            .not()
            && (preview.not()
                || matches!(
                    cfg.target.path,
                    Some(Target::Deployment(_) | Target::Rollout(_) | Target::StatefulSet(_))
                ));
        let queues_origin = match mode.queues {
            _ if splits_queues.not() => RequestOrigin::Config,
            Some(_) => RequestOrigin::ModeLine,
            None => RequestOrigin::Default,
        };
        if splits_queues {
            // Without the line, queue messages are shared the way incoming traffic is.
            let queue_mode = match (mode.queues, mode.incoming()) {
                (Some(queues), _) => queues.into(),
                (None, ServiceMode::Mirror) => QueueMode::Mirror,
                (None, _) => QueueMode::Steal,
            };
            let splits = SplitQueuesConfig::all_wildcard_with_mode(&key, queue_mode);
            // A Kafka branch serves every Kafka queue, so it does not need generated Kafka splits.
            cfg.feature.split_queues = if cfg.feature.kafka_branch {
                SplitQueuesConfig::from_splits(
                    splits
                        .splits()
                        .iter()
                        .filter(|split| split.queue_type != QueueKind::Kafka)
                        .cloned(),
                )
            } else {
                splits
            };
        }

        Ok(SubprocessCfg {
            config: cfg,
            service_name: service_name.clone(),
            run: self.run,
            sync: self.sync,
            mode: self.default_mode,
            incoming: mode.incoming(),
            db_branches_origin,
            queues_origin,
            autoscale_origin,
        })
    }

    /// The mirrord config `mirrord up` merges this service's `config_patch` into, as JSON, but
    /// without the target, which needs the cluster to resolve. Lets a patch be checked against
    /// what it is merged into without running it (e.g. in `mirrord mcp`), where an issue can be
    /// told apart as the patch's or a setting's. Takes the service on its own, so the rest of a
    /// `mirrord-up.yaml` doesn't have to be valid.
    ///
    /// Like [`UpConfig::verify_services`], ignores `MIRRORD_*` environment variables.
    pub fn unpatched_config_json(
        &self,
        service_name: &Arc<str>,
        common: &CommonConfig,
        mode: &ModeConfig,
        key: &EnvKey,
    ) -> Result<serde_json::Value, UpError> {
        let base = common.base_config(&mut ConfigContext::default().strict_env(true))?;
        let kube_context = UpKubeContext {
            command_arg: None,
            common_context: common.context.clone(),
        }
        .get_context(self.context.clone());
        let config = self.unpatched_config(base, mode, key, kube_context);
        patchable(config, key).map_err(|source| {
            ConfigPatchError {
                service: service_name.clone(),
                source: ConfigPatchErrorKind::Serialize(source),
            }
            .into()
        })
    }

    /// The `accept_invalid_certificates` this service's session runs with, `base` being what
    /// `common` and the environment set. The `config_patch` is merged after them, so a value it
    /// sets wins, and a `null` clears it, as in [`apply_config_patch`]. A value of another type
    /// leaves `base` for the lookup; the service's session refuses that patch when its config is
    /// assembled, after the lookup.
    pub(crate) fn accept_invalid_certificates(&self, base: Option<bool>) -> Option<bool> {
        match self
            .config_patch
            .as_ref()
            .and_then(|patch| patch.get("accept_invalid_certificates"))
        {
            Some(serde_json::Value::Bool(accept)) => Some(*accept),
            Some(serde_json::Value::Null) => None,
            _ => base,
        }
    }

    /// `true` when this service's `config_patch` sets `feature.db_branches` to something the
    /// operator provisions: inline branches other than local Redis ones, or a `"*"` / ids request
    /// for it to look up. The patch is the only place a service without a target gets branches
    /// from, since the shared config has none and `mirrord up` adds its defaults only to services
    /// with a single workload. A patch that doesn't parse counts as asking, so [`Self::assemble`]
    /// reports what is wrong with it instead of this skipping the service.
    fn asks_operator_branches(&self) -> bool {
        let Some(patch) = self
            .config_patch
            .as_ref()
            .and_then(|patch| patch.pointer("/feature/db_branches"))
        else {
            return false;
        };
        match serde_json::from_value::<DatabaseBranchesConfig>(patch.clone()) {
            Ok(branches) => {
                branches.any_provisioned_by_operator() || branches.split_config_request().is_some()
            }
            Err(_) => true,
        }
    }

    /// The mirrord config of this service before its target is set and its `config_patch` is
    /// merged in: `base` with the service's own settings and what `mode` implies.
    fn unpatched_config(
        &self,
        mut cfg: LayerConfig,
        mode: &ModeConfig,
        key: &EnvKey,
        kube_context: Option<Arc<str>>,
    ) -> LayerConfig {
        cfg.kube_context = kube_context.as_deref().map(Into::into);
        cfg.feature.env = self.env.clone();
        cfg.feature.network.incoming.mode = mode.incoming().into();

        match mode.incoming() {
            ServiceMode::Split | ServiceMode::Mirror => {
                cfg.feature.network.incoming.http_filter = if self.http_filter.is_filter_set() {
                    self.http_filter.clone()
                } else {
                    HttpFilterConfig {
                        header_filter: Some(format!(
                            "baggage: .*mirrord-session={}.*",
                            key.as_str()
                        )),
                        ..Default::default()
                    }
                };

                cfg.feature.split_queues = SplitQueuesConfig::default();
            }

            // `Replace` mode should steal all traffic and messages from the copied target, so
            // `http_filter` and `queues` are ignored; `service_configs` tells the user.
            ServiceMode::Replace => {
                cfg.feature.copy_target = CopyTargetConfig {
                    enabled: true,
                    scale_down: true,
                    exclude_containers: Vec::new(),
                    exclude_init_containers: Vec::new(),
                };
            }
        }

        cfg.feature.network.incoming.ignore_ports = self.ignore_ports.iter().copied().collect();
        cfg.key = key.clone();

        // `common.preview.autoscale` is already in the base config; the service's own wins.
        if let Some(autoscale) = self.preview.and_then(|preview| preview.autoscale) {
            cfg.feature.preview.autoscale = Some(autoscale);
        }
        cfg
    }

    /// Where the `feature.preview.autoscale` of this service's config comes from: the service's
    /// own `preview`, or `common.preview`, or neither. `common_autoscale` is what `common` sets.
    /// A `config_patch` that sets it counts as the service's own, strict like `mirrord.json`.
    fn autoscale_origin(
        &self,
        common_autoscale: Option<PreviewAutoscaleConfig>,
    ) -> Option<AutoscaleOrigin> {
        let patch_sets_autoscale = self
            .config_patch
            .as_ref()
            .is_some_and(|patch| patch.pointer("/feature/preview/autoscale").is_some());
        let service_sets_autoscale = self
            .preview
            .is_some_and(|preview| preview.autoscale.is_some());
        if service_sets_autoscale || patch_sets_autoscale {
            Some(AutoscaleOrigin::Service)
        } else if common_autoscale.is_some() {
            Some(AutoscaleOrigin::Common)
        } else {
            None
        }
    }

    fn resolve_target(
        &self,
        name: &Arc<str>,
        up_context: UpKubeContext,
    ) -> Result<mirrord_config::target::TargetConfig, UnresolvedTarget> {
        self.target
            .as_resolved(name, up_context.get_context(self.context.clone()))
    }
}

/// Error produced when a service's `config_patch` cannot produce a valid mirrord config.
#[derive(Debug, Error, Diagnostic)]
#[error("invalid `config_patch` for service `{service}`: {source}")]
pub struct ConfigPatchError {
    service: Arc<str>,
    #[source]
    source: ConfigPatchErrorKind,
}

#[derive(Debug, Error)]
enum ConfigPatchErrorKind {
    #[error("failed to serialize the generated mirrord config: {0}")]
    Serialize(serde_json::Error),

    #[error("the merged result does not match the mirrord config schema: {0}")]
    Schema(serde_json::Error),

    #[error("the merged mirrord config failed validation: {0}")]
    Validation(#[from] mirrord_config::config::ConfigError),

    #[error(
        "it sets `feature.preview.image`, which `mirrord preview up` and `mirrord preview sync` \
         take from `--image` or `MIRRORD_<SERVICE>_IMAGE` instead"
    )]
    PreviewImage,
}

/// Here we merge the `config` with the `patch` (`config_patch` from the `mirrord-up.yaml` config
/// file) for the service.
///
/// ```text
/// mirrord-up.yaml
///     │
///     ├─ Tera renders the entire YAML
///     │    {{ key }}, {{ git_branch }}, get_env(...)
///     │
///     ├─ YAML is deserialized into UpConfig
///     │
///     └─ For each selected service
///          │
///          ├─ Generate the normal mirrord-up LayerConfig
///          ├─ Apply that service's config_patch
///          ├─ Validate the merged config
///          └─ Encode the final LayerConfig
/// ```
fn apply_config_patch(
    config: LayerConfig,
    patch: serde_json::Value,
    key: &EnvKey,
    invocation_directory: Option<&Path>,
) -> Result<LayerConfig, ConfigPatchErrorKind> {
    let mut layer_config_json = patchable(config, key).map_err(ConfigPatchErrorKind::Serialize)?;
    json_patch::merge(&mut layer_config_json, &patch);

    let file_config: LayerFileConfig =
        serde_json::from_value(layer_config_json).map_err(ConfigPatchErrorKind::Schema)?;

    // The generated config already contains all environment-derived settings. Isolating this
    // second generation pass keeps environment variables from unexpectedly overriding the patch.
    let mut context = ConfigContext::default()
        .strict_env(true)
        .invocation_directory(invocation_directory.map(Path::to_owned));
    let mut config = file_config.generate_config(&mut context)?;
    config.key = key.clone();

    config.verify(&mut context)?;

    Ok(config)
}

/// `config` as the JSON a `config_patch` is merged into.
fn patchable(config: LayerConfig, key: &EnvKey) -> Result<serde_json::Value, serde_json::Error> {
    let mut json = config.as_file_config()?;

    // `LayerConfig` preserves whether a key was provided or generated in its serialized form,
    // while a user-facing mirrord config represents it as a string.
    if let Some(object) = json.as_object_mut() {
        object.insert(
            "key".to_owned(),
            serde_json::Value::String(key.as_str().to_owned()),
        );
    }

    Ok(json)
}

/// Which command a service's session is assembled for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionKind {
    /// A `mirrord up` session, running the service's local process.
    Up,
    /// A `mirrord preview up` or `mirrord preview sync` session, running in the cluster.
    Preview,
}

/// All the information necessary to start and manage one of the child
/// mirrord sessions.
pub struct SubprocessCfg {
    /// The resolved layer configuration for this child process.
    pub config: LayerConfig,
    /// Name of the service this subprocess runs.
    pub service_name: Arc<str>,
    /// How to run this service (exec vs container, and the command).
    pub run: RunConfig,
    /// How `mirrord preview sync` previews the service with local code, if it can.
    pub sync: Option<SyncConfig>,
    /// Name of the mode this service was assembled for. Its effects are already in `config`; it
    /// names the mode in [`validate_targets`] errors and in what `mirrord up` reports about the
    /// service.
    pub mode: Arc<str>,
    /// How the mode handles incoming traffic, for [`validate_targets`] errors on custom modes,
    /// whose name doesn't say it.
    pub incoming: ServiceMode,
    /// Where `config.feature.db_branches` came from.
    pub db_branches_origin: RequestOrigin,
    /// Where `config.feature.split_queues` came from. Unless it's [`RequestOrigin::Config`], they
    /// are the `"*"` splits `mirrord up` adds, which a preview session asks its operator to drop
    /// where it can't serve them rather than failing.
    pub queues_origin: RequestOrigin,
    /// Where `config.feature.preview.autoscale` came from, `None` when it isn't set. A preview
    /// whose target has no autoscaler fails when the setting is the service's own, and runs a
    /// fixed number of pods when it comes from `common`, which speaks for services that may not
    /// all autoscale.
    pub autoscale_origin: Option<AutoscaleOrigin>,
}

/// Which part of a `mirrord-up.yaml` set a service's `feature.preview.autoscale`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoscaleOrigin {
    /// The service's own `preview.autoscale`, or its `config_patch`.
    Service,
    /// `common.preview.autoscale`.
    Common,
}

/// Whether `target` is one workload. The operator resolves a DB branching request against the
/// `MirrordSplitConfig` of one targeted workload, so a targetless or label-selected service has
/// nothing to ask for.
fn is_single_workload(target: Option<&Target>) -> bool {
    target.is_some_and(|path| {
        matches!(
            path,
            Target::Targetless | Target::Serverless(_) | Target::Label(_)
        )
        .not()
    })
}

/// Where a service's DB branches or queue splits came from, which decides what `mirrord up` does
/// when the operator can't serve them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestOrigin {
    /// `mirrord up` added nothing: either the service's own config or `config_patch` decides,
    /// or the mode requests nothing, as a mode that splits no queues. Handled as in a plain
    /// `mirrord.json`.
    Config,
    /// What a mode adds without the matching line (`db_branching`, `queues`): the run goes on
    /// without it when the operator can't serve it.
    Default,
    /// The mode's own `db_branching` or `queues` line: the run fails when the operator can't
    /// serve it.
    ModeLine,
}

/// Rejects services whose resolved target cannot support the features their
/// mode enabled.
pub(crate) fn validate_targets(cfgs: &[SubprocessCfg]) -> Result<(), Vec<TargetValidationError>> {
    let (mut incompatible, mut unsupported) = (vec![], vec![]);
    for cfg in cfgs {
        let target_type = cfg
            .config
            .target
            .path
            .as_ref()
            .map_or(TargetType::Targetless, TargetType::from);

        if target_type == TargetType::Label {
            unsupported.push(UnsupportedTarget {
                service: cfg.service_name.clone(),
                target_type,
            })
        }

        // `TargetType::compatible_with` never accepts serverless, since it also decides the
        // target types IDEs offer to pick from, and they can't list serverless targets.
        //
        // A serverless target can't be copied, so `incoming: replace` is rejected outright, even
        // when a `config_patch` turns off the `copy_target` it implies. Otherwise the service
        // would run, replacing nothing, and with its mode's `db_branching` silently dropped.
        // Enabling `copy_target` on any other mode fails the merged config's verification.
        let compatible = match target_type {
            TargetType::Serverless => cfg.incoming != ServiceMode::Replace,
            other => other.compatible_with(&cfg.config.feature),
        };

        if compatible.not() {
            incompatible.push(IncompatibleTarget {
                service: cfg.service_name.clone(),
                mode: cfg.mode.clone(),
                incoming: cfg.incoming,
                target_type,
            });
        }
    }

    if unsupported.is_empty() && incompatible.is_empty() {
        return Ok(());
    }

    let mut errors = vec![];
    if unsupported.is_empty().not() {
        errors.push(TargetValidationError::UnsupportedTargetTypes(unsupported));
    }

    if incompatible.is_empty().not() {
        errors.push(TargetValidationError::IncompatibleTargets(incompatible));
    }

    Err(errors)
}

/// A service whose mode and target cannot be used together.
#[derive(Debug)]
pub struct IncompatibleTarget {
    /// Name of the offending service.
    pub service: Arc<str>,
    /// Name of the mode the service was configured to run in.
    pub mode: Arc<str>,
    /// How that mode handles incoming traffic.
    pub incoming: ServiceMode,
    /// Kind of the target the service resolved to.
    pub target_type: TargetType,
}

impl std::fmt::Display for IncompatibleTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            service,
            mode,
            incoming,
            target_type,
        } = self;

        // A built-in mode's name already says how it handles incoming traffic.
        match ServiceMode::from_name(mode) {
            Some(_) => write!(
                f,
                "`{service}` is `{mode}` mode with a {target_type} target"
            ),
            None => write!(
                f,
                "`{service}` is `{mode}` mode (`incoming: {incoming}`) with a {target_type} target"
            ),
        }
    }
}

/// A service whose target type is not (yet) supported.
#[derive(Debug)]
pub struct UnsupportedTarget {
    /// Name of the offending service.
    pub service: Arc<str>,
    /// Kind of the target the service resolved to.
    pub target_type: TargetType,
}

impl std::fmt::Display for UnsupportedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            service,
            target_type,
        } = self;

        match target_type {
            TargetType::Label => write!(
                f,
                "Service `{service}` uses a label selector target, which isn't supported with \
                 `mirrord up` yet. Target a specific workload instead."
            ),
            _ => write!(
                f,
                "Service `{service}` has a {target_type} target, which isn't supported with \
                 `mirrord up` yet."
            ),
        }
    }
}

/// Error produced by [`validate_targets`].
#[derive(Debug, Error, Diagnostic)]
pub enum TargetValidationError {
    /// One or more services resolved to a target their mode cannot use.
    #[error("incompatible mode and target: {}", .0.iter().format("; "))]
    IncompatibleTargets(Vec<IncompatibleTarget>),

    /// One or more services resolved to a target with a type that isn't yet supported.
    #[error("{}", .0.iter().format("; "))]
    #[diagnostic(help(
        "If you need support for this type with `mirrord up` sooner, let us know on \
        Slack (https://metalbear.com/slack) or GitHub (https://github.com/metalbear-co/mirrord/issues)."
    ))]
    UnsupportedTargetTypes(Vec<UnsupportedTarget>),
}

/// A service that `mirrord up` would refuse to run, found by [`UpConfig::verify_services`].
#[derive(Debug, Error)]
pub enum ServiceError {
    /// The service's `config_patch` doesn't merge into a valid config.
    #[error(transparent)]
    ConfigPatch(#[from] ConfigPatchError),

    /// The service's assembled config fails the checks its `mirrord exec` session runs at
    /// startup.
    #[error("invalid mirrord config for service `{service}`: {source}")]
    Validation {
        /// Name of the offending service.
        service: Arc<str>,
        /// What the checks rejected.
        #[source]
        source: ConfigError,
    },

    /// The service's mode needs features its target doesn't support.
    #[error("incompatible mode and target: {0}")]
    IncompatibleTarget(IncompatibleTarget),

    /// The service uses a target type that `mirrord up` doesn't support.
    #[error("{0}")]
    UnsupportedTarget(UnsupportedTarget),
}

impl ServiceError {
    /// The name of the offending service.
    pub fn service(&self) -> &Arc<str> {
        match self {
            Self::ConfigPatch(error) => &error.service,
            Self::Validation { service, .. } => service,
            Self::IncompatibleTarget(target) => &target.service,
            Self::UnsupportedTarget(target) => &target.service,
        }
    }
}

impl UpConfig {
    /// Uses `context` as the common context when the config sets none.
    pub fn default_context(&mut self, context: Option<Arc<str>>) {
        if self.common.context.is_none() {
            self.common.context = context;
        }
    }

    /// The mirrord config every service starts from, before its own settings, read with
    /// `context`: what the operator login's lookup clients are built from, so they send
    /// `common.baggage` and what `context` takes from the environment (`BAGGAGE`), as the
    /// services' configs do when [`crate::resolve_services`] assembles them. Its
    /// `accept_invalid_certificates` (from `common` or `MIRRORD_ACCEPT_INVALID_CERTIFICATES`) is
    /// the default each service's lookup starts from, before the service's own `config_patch`
    /// (`ServiceConfig::accept_invalid_certificates`).
    pub fn common_layer_config(
        &self,
        context: &mut ConfigContext,
    ) -> Result<LayerConfig, ConfigError> {
        self.common.base_config(context)
    }

    /// Verifies the config without touching the cluster, similar to
    /// what `verify_config` does for [`LayerConfig`].
    ///
    /// `invocation_directory` is the directory `mirrord up` will be started from (not a service's
    /// `run.directory`), which relative `payload_protobuf` paths in the services' `config_patch`
    /// resolve from. When [`None`], they resolve from the working directory of this process.
    pub fn verify_services(
        &self,
        key: &EnvKey,
        invocation_directory: Option<&Path>,
    ) -> Result<Vec<ServiceError>, ConfigError> {
        let base = self
            .common
            .base_config(&mut ConfigContext::default().strict_env(true))?;
        let up_context = UpKubeContext {
            command_arg: None,
            common_context: self.common.context.clone(),
        };
        let mut resolved_targets = self
            .unresolved_targets(up_context.clone())
            .map(|unresolved| {
                let resolved = ResolvedTarget {
                    resolved: SpecifiedTarget {
                        path: Some(Target::Deployment(DeploymentTarget {
                            deployment: unresolved.workload_name.to_string(),
                            container: None,
                        })),
                        namespace: unresolved.namespace.clone(),
                    },
                };
                (unresolved, resolved)
            })
            .collect();

        let mut errors = Vec::new();
        let mut assembled = Vec::new();
        for (service_name, service) in self.services.iter().sorted_by_key(|(name, _)| *name) {
            // An unknown mode is reported by `verify`.
            let Ok(mode) = ModeConfig::named(&self.modes, &service.default_mode) else {
                continue;
            };
            let subprocess = match service.clone().assemble(
                service_name,
                base.clone(),
                &mode,
                key.clone(),
                &mut resolved_targets,
                up_context.clone(),
                invocation_directory,
                SessionKind::Up,
            ) {
                Ok(assembled) => assembled,
                Err(source) => {
                    errors.push(ServiceError::ConfigPatch(ConfigPatchError {
                        service: service_name.clone(),
                        source,
                    }));
                    continue;
                }
            };

            // As in the service's `mirrord exec` session, which doesn't take a missing target for
            // targetless when verifying; `validate_targets` checks the mode against it below.
            let mut context = ConfigContext::default().strict_env(true);
            if let Err(source) = subprocess.config.verify(&mut context) {
                errors.push(ServiceError::Validation {
                    service: service_name.clone(),
                    source,
                });
                continue;
            }

            assembled.push(subprocess);
        }

        if let Err(validation_errors) = validate_targets(&assembled) {
            for error in validation_errors {
                match error {
                    TargetValidationError::IncompatibleTargets(targets) => {
                        errors.extend(targets.into_iter().map(ServiceError::IncompatibleTarget))
                    }
                    TargetValidationError::UnsupportedTargetTypes(targets) => {
                        errors.extend(targets.into_iter().map(ServiceError::UnsupportedTarget))
                    }
                }
            }
        }

        Ok(errors)
    }

    /// True unless the user opted out of telemetry.
    pub fn telemetry_enabled(&self) -> bool {
        self.common.telemetry.unwrap_or(true)
    }

    /// When running `mirrord up` on Windows, validates that the up config doesn't have anything
    /// that is unsupported, for example a service that's configured to run with `mirrord
    /// container`, or a service that's configured to run with `mirrord exec` for CI.
    pub fn validate_windows(&self, ci_key_present: bool) -> Result<(), WindowsSupportError> {
        self.services
            .iter()
            .find_map(|(name, service)| match &service.run.r#type {
                RunType::Container => Some(WindowsSupportError::Container(Arc::clone(name))),
                RunType::Exec if ci_key_present => Some(WindowsSupportError::Ci),
                RunType::Exec => None,
            })
            .map_or(Ok(()), Err)
    }

    /// Force services to run in the mode named `mode`, discarding the `default_mode` set in the
    /// config file. Fails if no such mode exists.
    ///
    /// Meant for the `--mode` flag, so it should be called *after* [`Self::select_services`].
    pub fn override_mode(&mut self, mode: &str) -> Result<(), UnknownMode> {
        ModeConfig::named(&self.modes, mode)?;
        let mode = Arc::<str>::from(mode);
        for svc in self.services.values_mut() {
            svc.default_mode = mode.clone();
        }
        Ok(())
    }

    /// Overrides services' `target` for this run, from `--target <service>=<path>` (`paths`) and
    /// `--target-namespace <service>=<namespace>` (`namespaces`). The config file is never
    /// written.
    ///
    /// Each flag replaces only its own field, as `mirrord exec`'s `--target` and
    /// `--target-namespace` do for `mirrord.json`: `--target` alone keeps the file's namespace,
    /// and `--target-namespace` alone keeps the file's path, or sets the namespace the workload
    /// named after the service is looked up in. IDEs pass the target a user picked this way,
    /// rather than editing the user's file.
    ///
    /// Each flag also wins over the same field of a target the service's `config_patch` sets, which
    /// otherwise wins over `target`.
    ///
    /// Meant to be called *before* [`Self::select_services`], so a service that's in the config
    /// but not launched isn't taken for an unknown one. Fails, changing nothing, on a value that
    /// isn't `<service>=<value>`, a service the config doesn't define, a service given twice
    /// for the same flag, or a path that isn't a target.
    pub fn override_targets(
        &mut self,
        paths: &[String],
        namespaces: &[String],
    ) -> Result<(), TargetOverrideError> {
        let paths = self
            .flag_values(TargetFlag::Target, paths)?
            .into_iter()
            .map(|(service, path)| {
                path.parse::<Target>()
                    .map(|path| (service, path))
                    .map_err(|source| TargetOverrideError::InvalidTarget {
                        service: service.to_owned(),
                        source: Box::new(source),
                    })
            })
            .collect::<Result<HashMap<_, _>, _>>()?;
        let namespaces = self.flag_values(TargetFlag::TargetNamespace, namespaces)?;

        for (name, service) in &mut self.services {
            let path = paths.get(name.as_ref()).cloned();
            let namespace = namespaces.get(name.as_ref()).copied().map(Arc::<str>::from);
            if path.is_none() && namespace.is_none() {
                continue;
            }

            // The patch is merged over the generated target, so the fields the flags set go from
            // it: they win over a `config_patch` target too, as `mirrord exec`'s flags win over
            // `mirrord.json`. What's left of it still wins over `target`.
            if let Some(patch_target) = service
                .config_patch
                .as_mut()
                .and_then(|patch| patch.get_mut("target"))
            {
                // The merge reads the short form as a path, and `null` as no target at all.
                if let Some(patch_path) = patch_target.as_str().map(str::to_owned) {
                    *patch_target = serde_json::json!({ "path": patch_path });
                } else if patch_target.is_null() {
                    *patch_target = serde_json::json!({ "path": null, "namespace": null });
                }
                if let Some(fields) = patch_target.as_object_mut() {
                    if path.is_some() {
                        fields.remove("path");
                    }
                    if namespace.is_some() {
                        fields.remove("namespace");
                    }
                }
            }

            let file = match &service.target {
                TargetConfig::Targetless => SpecifiedTarget {
                    path: Some(Target::Targetless),
                    namespace: None,
                },
                TargetConfig::Specified(specified) => specified.clone(),
            };
            service.target = TargetConfig::Specified(SpecifiedTarget {
                path: path.or(file.path),
                namespace: namespace.or(file.namespace),
            });
        }

        Ok(())
    }

    /// Splits each of `values`, given to `flag`, into its service and its value, checking the
    /// service is in the config and given only once.
    fn flag_values<'a>(
        &self,
        flag: TargetFlag,
        values: &'a [String],
    ) -> Result<HashMap<&'a str, &'a str>, TargetOverrideError> {
        let mut by_service = HashMap::new();
        for value in values {
            let (service, service_value) = value
                .split_once('=')
                .filter(|(service, service_value)| {
                    service.is_empty().not() && service_value.is_empty().not()
                })
                .ok_or_else(|| TargetOverrideError::InvalidFlag {
                    flag,
                    value: value.clone(),
                })?;
            if self.services.contains_key(service).not() {
                return Err(TargetOverrideError::UnknownService {
                    flag,
                    service: service.to_owned(),
                    available: self.service_names(),
                });
            }
            if by_service.insert(service, service_value).is_some() {
                return Err(TargetOverrideError::DuplicateService {
                    flag,
                    service: service.to_owned(),
                });
            }
        }
        Ok(by_service)
    }

    /// Restrict which services will be launched.
    ///
    /// When `selected` is non-empty, keeps exactly those services,
    /// erroring on any name that isn't in the config. Explicitly naming
    /// a service overrides its `skip` flag. When `selected` is empty,
    /// keeps every service except those marked `skip: true`.
    ///
    /// Errors if no service remains to be launched, or if any of `debug`, the services `--debug`
    /// holds for a debugger, is unknown, not among those kept, or runs in a container. Each error
    /// lists every offending name.
    pub fn select_services(
        &mut self,
        selected: &[String],
        debug: &[String],
    ) -> Result<(), SelectError> {
        let unknown = self.missing_services(debug);
        if unknown.is_empty().not() {
            return Err(SelectError::UnknownServices {
                unknown,
                available: self.service_names(),
            });
        }

        if selected.is_empty() {
            self.services.retain(|_, svc| svc.skip.not());

            if self.services.is_empty() {
                return Err(SelectError::AllSkipped);
            }
        } else {
            let unknown = self.missing_services(selected);
            if unknown.is_empty().not() {
                return Err(SelectError::UnknownServices {
                    unknown,
                    available: self.service_names(),
                });
            }

            self.services
                .retain(|name, _| selected.iter().any(|s| s.as_str() == name.as_ref()));
        }

        let not_launched = self.missing_services(debug);
        if not_launched.is_empty().not() {
            return Err(SelectError::DebugNotSelected {
                services: not_launched,
            });
        }

        let in_containers: Vec<String> = debug
            .iter()
            .filter(|name| {
                self.services
                    .get(name.as_str())
                    .is_some_and(|service| service.run.r#type == RunType::Container)
            })
            .cloned()
            .collect();
        if in_containers.is_empty().not() {
            return Err(SelectError::DebugNotExec {
                services: in_containers,
            });
        }

        Ok(())
    }

    /// Those of `names` that aren't among [`Self::services`], in the order given.
    fn missing_services(&self, names: &[String]) -> Vec<String> {
        names
            .iter()
            .filter(|name| self.services.contains_key(name.as_str()).not())
            .cloned()
            .collect()
    }

    /// Every service name in the config, sorted.
    fn service_names(&self) -> Vec<String> {
        self.services
            .keys()
            .map(|name| name.to_string())
            .sorted()
            .collect()
    }

    /// Picks the image of every service for a `run` of `mirrord preview up` or `mirrord preview
    /// sync`, and drops the services that get no preview.
    ///
    /// [`PreviewRun::Up`] previews every service with an image, and every service without a
    /// target whose `config_patch` asks the operator for branch databases: such a preview is its
    /// branch databases and runs no pod, so it has no image by design. A service without a target
    /// and without such branches has nothing to preview, so it is skipped for lack of an image
    /// like a service with a target. [`PreviewRun::Sync`] previews only the services with `sync`,
    /// except those with `skip` and no image, and a service without an image runs the target's
    /// image.
    ///
    /// `flags` are the `--image <service>=<ref>` values. A service's image comes from its flag,
    /// then its `MIRRORD_<SERVICE>_IMAGE` environment variable (see [`preview_image_env`]; empty
    /// counts as unset). For [`PreviewRun::Sync`], an image overrides `skip`, because passing one
    /// selects the service, as naming it does in `mirrord up <service>`. The variables are read
    /// through `context`.
    pub fn select_preview_images(
        &mut self,
        flags: &[String],
        context: &ConfigContext,
        run: PreviewRun,
    ) -> Result<PreviewImages, PreviewImageError> {
        let mut from_flags: HashMap<&str, &str> = HashMap::new();
        for flag in flags {
            let (service, image) = flag
                .split_once('=')
                .filter(|(service, image)| service.is_empty().not() && image.is_empty().not())
                .ok_or_else(|| PreviewImageError::InvalidFlag(flag.clone()))?;
            if self.services.contains_key(service).not() {
                return Err(PreviewImageError::UnknownService {
                    service: service.to_owned(),
                    available: self
                        .services
                        .keys()
                        .map(|name| name.to_string())
                        .sorted()
                        .collect(),
                });
            }
            if from_flags.insert(service, image).is_some() {
                return Err(PreviewImageError::DuplicateFlag(service.to_owned()));
            }
        }

        // A service with a flag doesn't read its variable, so it can't make one ambiguous.
        let mut env_names: HashMap<String, Vec<&Arc<str>>> = HashMap::new();
        for service in self
            .services
            .keys()
            .filter(|service| from_flags.contains_key(service.as_ref()).not())
        {
            env_names
                .entry(preview_image_env(service))
                .or_default()
                .push(service);
        }
        let mut from_env = HashMap::new();
        for (env, services) in env_names {
            let Some(image) = context
                .get_env(&env)
                .ok()
                .filter(|image| image.is_empty().not())
            else {
                continue;
            };
            if let [service] = services.as_slice() {
                from_env.insert((*service).clone(), image);
            } else {
                return Err(PreviewImageError::AmbiguousEnv {
                    env,
                    services: services
                        .iter()
                        .map(|name| name.to_string())
                        .sorted()
                        .collect(),
                });
            }
        }

        let mut images = PreviewImages::default();
        self.services.retain(|name, service| {
            let picked = match from_flags.get(name.as_ref()) {
                Some(image) => Some(((*image).to_owned(), PreviewImageSource::Flag)),
                None => from_env
                    .remove(name)
                    .map(|image| (image, PreviewImageSource::Env)),
            };

            let branch_only = service.target.is_targetless() && service.asks_operator_branches();
            let skipped = match run {
                PreviewRun::Up if picked.is_none() && branch_only.not() => {
                    Some(SkipReason::NoImage)
                }
                PreviewRun::Sync if service.sync.is_none() => Some(SkipReason::NoSync),
                PreviewRun::Sync if service.skip && picked.is_none() => Some(SkipReason::Skip),
                PreviewRun::Up | PreviewRun::Sync => None,
            };
            match (skipped, picked) {
                (Some(reason), _) => images.skipped.push((name.clone(), reason)),
                (None, Some(picked)) => {
                    images.picked.insert(name.clone(), picked);
                }
                (None, None) => {}
            }
            skipped.is_none()
        });
        images.skipped.sort();

        if self.services.is_empty() {
            return Err(match run {
                PreviewRun::Up => PreviewImageError::NoImages,
                PreviewRun::Sync => PreviewImageError::NothingToSync,
            });
        }

        Ok(images)
    }

    /// Produces one [`SubprocessCfg`] per service defined in the configuration.
    ///
    /// `resolved_targets` must be a [`HashMap`] with an entry for
    /// every item yielded by the iterator returned from
    /// [`Self::unresolved_targets`] -- this method will panic
    /// otherwise. Entries that are used to resolve a target will be
    /// removed from the `resolved_targets`.
    ///
    /// `context` is what the configs are generated with, which reads `MIRRORD_*` environment
    /// variables unless it's [`ConfigContext::strict_env`].
    pub(crate) fn service_configs(
        self,
        key: &EnvKey,
        resolved_targets: &mut HashMap<UnresolvedTarget, ResolvedTarget>,
        up_context: UpKubeContext,
        context: &mut ConfigContext,
    ) -> Result<Vec<SubprocessCfg>, UpError> {
        self.assemble_services(key, resolved_targets, up_context, context, SessionKind::Up)
    }

    /// Like [`Self::service_configs`], for the sessions of `kind` (see
    /// [`ServiceConfig::assemble`]).
    pub(crate) fn assemble_services(
        self,
        key: &EnvKey,
        resolved_targets: &mut HashMap<UnresolvedTarget, ResolvedTarget>,
        up_context: UpKubeContext,
        context: &mut ConfigContext,
        kind: SessionKind,
    ) -> Result<Vec<SubprocessCfg>, UpError> {
        let base_config = self.common.base_config(context)?;
        let modes = self.modes;

        self.services
            .into_iter()
            .map(|(service_name, svc)| {
                let mode = ModeConfig::named(&modes, &svc.default_mode)?;
                // A preview session runs as `split` whatever the mode, so nothing below is ignored.
                let mode = match kind {
                    SessionKind::Up => mode,
                    SessionKind::Preview => {
                        ModeConfig::named(&modes, <&str>::from(ServiceMode::Split))?
                    }
                };
                if kind == SessionKind::Up && mode.incoming() == ServiceMode::Replace {
                    if svc.http_filter.is_filter_set() {
                        eprintln!(
                            "{service_name}: `http_filter` is ignored in `replace` mode, all incoming traffic is handled locally"
                        );
                    }
                    if mode.queues.is_some() {
                        eprintln!(
                            "{service_name}: `queues` of mode `{}` is ignored with `incoming: replace`, all queue messages are handled locally",
                            svc.default_mode
                        );
                    }
                }
                let mode_name = svc.default_mode.clone();
                let service = svc
                    .assemble(
                        &service_name,
                        base_config.clone(),
                        &mode,
                        key.clone(),
                        resolved_targets,
                        up_context.clone(),
                        // The working directory is the directory the command was started from.
                        None,
                        kind,
                    )
                    .map_err(|source| ConfigPatchError {
                        service: service_name.clone(),
                        source,
                    })?;
                let serverless =
                    matches!(service.config.target.path, Some(Target::Serverless(_)));
                if kind == SessionKind::Up
                    && serverless
                    && matches!(mode.incoming(), ServiceMode::Split | ServiceMode::Mirror)
                {
                    eprintln!(
                        "{service_name}: serverless targets can't split queues or branch \
                         databases, so `{mode_name}` mode runs without either",
                    );
                }
                let asks_for_branches = mode
                    .db_branching
                    .is_some_and(|branching| branching != DbBranching::Off);
                if kind == SessionKind::Up
                    && serverless.not()
                    && asks_for_branches
                    && is_single_workload(service.config.target.path.as_ref()).not()
                    && service.config.feature.db_branches.is_empty()
                {
                    eprintln!(
                        "{service_name}: `db_branching` of mode `{mode_name}` is ignored, it needs a single workload target",
                    );
                }
                Ok(service)
            })
            .collect()
    }

    /// The kube contexts the services run in, picked as for their sessions: `context_arg`
    /// (`--context`), then the service's `context`, then `common.context`. `None` stands for the
    /// kubeconfig's current context.
    pub fn service_contexts(&self, context_arg: Option<Arc<str>>) -> BTreeSet<Option<Arc<str>>> {
        let up_context = UpKubeContext {
            command_arg: context_arg,
            common_context: self.common.context.clone(),
        };
        self.services
            .values()
            .map(|service| up_context.get_context(service.context.clone()))
            .collect()
    }

    /// Produces an iterator of [`UnresolvedTarget`]s that yields an
    /// item for each service entry that requires querying the cluster
    /// to resolve the workload.
    pub(crate) fn unresolved_targets(
        &self,
        up_context: UpKubeContext,
    ) -> impl Iterator<Item = UnresolvedTarget> {
        self.services
            .iter()
            .filter_map(move |(name, svc)| svc.resolve_target(name, up_context.clone()).err())
    }
}

/// An entry named after a built-in mode sets more than `db_branching`.
#[derive(Debug, Error, Diagnostic)]
#[error("`modes.{0}` overrides the built-in `{0}` mode, which may only set `db_branching`")]
#[diagnostic(help(
    "Remove the other settings, or rename the mode to define a custom one: `split`, `replace` \
     and `mirror` are reserved."
))]
pub struct BuiltinModeName(pub Arc<str>);

/// A mode was selected that is neither built-in nor defined under `modes`.
#[derive(Debug, Error, Diagnostic)]
#[error(
    "unknown mode `{name}`{}",
    suggestion
        .as_ref()
        .map(|closest| format!("; did you mean `{closest}`?"))
        .unwrap_or_default()
)]
#[diagnostic(help("Known modes: {}", known.join(", ")))]
pub struct UnknownMode {
    /// The name that was selected.
    pub name: Arc<str>,
    /// The closest known name, if one is close enough.
    pub suggestion: Option<Arc<str>>,
    /// Every mode that can be selected.
    pub known: Vec<Arc<str>>,
}

/// Error produced by [`UpConfig::select_services`].
#[derive(Debug, Error, Diagnostic)]
pub enum SelectError {
    /// One or more named services aren't defined in the config.
    #[error("unknown service(s): {}", unknown.join(", "))]
    #[diagnostic(help("Available services: {}", available.join(", ")))]
    UnknownServices {
        /// The names that weren't found.
        unknown: Vec<String>,
        /// The service names defined in the config.
        available: Vec<String>,
    },

    /// Every service is marked `skip: true`, so a bare `mirrord up` has
    /// nothing to launch.
    #[error("no services to launch: every service is marked `skip: true`")]
    #[diagnostic(help("Name a service explicitly to run it, or remove a `skip: true` flag."))]
    AllSkipped,

    /// Services named by `--debug` are in the config, but not among those launched.
    #[error("cannot debug service(s) that are not launched: {}", services.join(", "))]
    #[diagnostic(help(
        "Name them among the services to launch, or remove their `skip: true` flags."
    ))]
    DebugNotSelected {
        /// The services named by `--debug` that aren't launched.
        services: Vec<String>,
    },

    /// Services named by `--debug` run with `type: container`. Their local process is the
    /// container runtime's client, not the app, so holding it gives a debugger nothing to debug.
    #[error("cannot debug service(s) that run in a container: {}", services.join(", "))]
    #[diagnostic(help(
        "`--debug` only holds services that run with `type: exec`. Drop these from `--debug`."
    ))]
    DebugNotExec {
        /// The services named by `--debug` that run with `type: container`.
        services: Vec<String>,
    },
}

/// The `mirrord up` flags that override a service's target for one run, see
/// [`UpConfig::override_targets`]. Displays as the flag's long name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Display)]
#[strum(serialize_all = "kebab-case")]
pub enum TargetFlag {
    /// `--target <service>=<path>`.
    Target,
    /// `--target-namespace <service>=<namespace>`.
    TargetNamespace,
}

/// Error produced by [`UpConfig::override_targets`].
#[derive(Debug, Error, Diagnostic)]
pub enum TargetOverrideError {
    /// A value isn't `<service>=<value>` with both parts set.
    #[error("invalid `--{flag} {value}`: expected `<service>=<value>`")]
    #[diagnostic(help(
        "For example `--target api=deployment/api` or `--target-namespace api=dev`."
    ))]
    InvalidFlag {
        /// The flag the value was given to.
        flag: TargetFlag,
        /// The value as given.
        value: String,
    },

    /// A value names a service the config doesn't define.
    #[error("`--{flag}` for unknown service `{service}`")]
    #[diagnostic(help("Available services: {}", available.join(", ")))]
    UnknownService {
        /// The flag the value was given to.
        flag: TargetFlag,
        /// The name that wasn't found.
        service: String,
        /// The service names defined in the config.
        available: Vec<String>,
    },

    /// Two values of the same flag name the same service.
    #[error("`--{flag}` is given twice for service `{service}`")]
    DuplicateService {
        /// The flag given twice.
        flag: TargetFlag,
        /// The service it was given for.
        service: String,
    },

    /// A `--target` path isn't one `mirrord exec --target` would take.
    #[error("invalid `--target` for service `{service}`")]
    #[diagnostic(help(
        "Use a path such as `deployment/api`, `pod/api-7d9f/container/app` or `targetless`."
    ))]
    InvalidTarget {
        /// The service the path was given for.
        service: String,
        /// Why the path doesn't parse. Boxed, so [`UpError`] stays small.
        #[source]
        source: Box<ConfigError>,
    },
}

/// The environment variable that sets the image of `service` for `mirrord preview up` and
/// `mirrord preview sync`: `MIRRORD_<SERVICE>_IMAGE`, with the service name in upper case and
/// every character that isn't an ASCII letter or digit turned into `_` (`cake-maker` reads
/// `MIRRORD_CAKE_MAKER_IMAGE`).
pub fn preview_image_env(service: &str) -> String {
    let service = service
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("MIRRORD_{service}_IMAGE")
}

/// Which command picks the services to preview, see [`UpConfig::select_preview_images`]. Its
/// static string is the command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoStaticStr)]
pub enum PreviewRun {
    /// `mirrord preview up`: the services with an image, without code sync.
    #[strum(serialize = "mirrord preview up")]
    Up,
    /// `mirrord preview sync`: the services with `sync`, with code sync.
    #[strum(serialize = "mirrord preview sync")]
    Sync,
}

/// Why [`UpConfig::select_preview_images`] gives a service no preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkipReason {
    /// [`PreviewRun::Up`]: the service has a target and no image.
    NoImage,
    /// [`PreviewRun::Sync`]: the service has `skip: true` and no image.
    Skip,
    /// [`PreviewRun::Sync`]: the service has no `sync`.
    NoSync,
}

/// Where `mirrord preview up` or `mirrord preview sync` took a service's image from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewImageSource {
    /// `--image <service>=<ref>`.
    Flag,
    /// `MIRRORD_<SERVICE>_IMAGE`.
    Env,
}

/// What [`UpConfig::select_preview_images`] picked.
#[derive(Debug, Default)]
pub struct PreviewImages {
    /// The image of every service left in the config, and where it came from.
    pub picked: HashMap<Arc<str>, (String, PreviewImageSource)>,
    /// The services that get no preview, and why, sorted by name.
    pub skipped: Vec<(Arc<str>, SkipReason)>,
}

/// Error produced by [`UpConfig::select_preview_images`].
#[derive(Debug, Error, Diagnostic)]
pub enum PreviewImageError {
    /// An `--image` value isn't `<service>=<ref>` with both parts set.
    #[error("invalid `--image {0}`: expected `<service>=<image ref>`")]
    InvalidFlag(String),

    /// An `--image` value names a service the config doesn't define.
    #[error("`--image` for unknown service `{service}`")]
    #[diagnostic(help("Available services: {}", available.join(", ")))]
    UnknownService {
        /// The name that wasn't found.
        service: String,
        /// The service names defined in the config.
        available: Vec<String>,
    },

    /// Two `--image` values name the same service.
    #[error("`--image` is given twice for service `{0}`")]
    DuplicateFlag(String),

    /// A set `MIRRORD_<SERVICE>_IMAGE` stands for more than one service.
    #[error("`{env}` is set, but it could be the image of any of: {}", services.join(", "))]
    #[diagnostic(help("Use `--image <service>=<image ref>` for these services instead."))]
    AmbiguousEnv {
        /// The environment variable.
        env: String,
        /// The services whose names map onto it.
        services: Vec<String>,
    },

    /// No service got an image, so `mirrord preview up` has nothing to preview.
    #[error("no service has an image to preview")]
    #[diagnostic(help(
        "Pass `--image <service>=<image ref>` or set `MIRRORD_<SERVICE>_IMAGE`. To preview the \
         services with `sync` without building an image, run `mirrord preview sync`."
    ))]
    NoImages,

    /// Every service lacks `sync`, or has `sync` and `skip` but no image, so `mirrord preview
    /// sync` has nothing to sync.
    #[error(
        "no service to sync: no service has `sync`, or every service with `sync` is marked \
         `skip: true` and has no image"
    )]
    #[diagnostic(help(
        "Add `sync` to a service, remove `skip: true` from one, or pass `--image \
         <service>=<image ref>` for it. `mirrord preview up` previews the services that have an \
         image."
    ))]
    NothingToSync,
}

#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub(crate) struct UnresolvedTarget {
    pub(crate) workload_name: Arc<str>,
    pub(crate) namespace: Option<Arc<str>>,
    pub(crate) kube_context: Option<Arc<str>>,
}

#[derive(Clone, PartialEq, Debug)]
pub(crate) struct ResolvedTarget {
    pub(crate) resolved: SpecifiedTarget,
}

impl CollectAnalytics for &CommonConfig {
    fn collect_analytics(&self, analytics: &mut Analytics) {
        let CommonConfig {
            accept_invalid_certificates,
            operator,
            telemetry,
            context,
            baggage,
            preview,
        } = self;

        analytics.add(
            "accept_invalid_certificates",
            accept_invalid_certificates.is_some(),
        );
        analytics.add("operator", operator.is_some());
        analytics.add("telemetry", telemetry.is_some());
        analytics.add("context", context.is_some());
        analytics.add("baggage", baggage.is_some());
        analytics.add(
            "preview_autoscale",
            preview.is_some_and(|preview| preview.autoscale.is_some()),
        );
    }
}

impl CollectAnalytics for &UpConfig {
    fn collect_analytics(&self, analytics: &mut Analytics) {
        analytics.add("num_services", self.services.len());
        analytics.add("common_fields_used", &self.common);

        let mut count_target: u32 = 0;
        let mut count_env: u32 = 0;
        let mut count_default_mode: u32 = 0;
        let mut count_http_filter: u32 = 0;
        let mut count_ignore_ports: u32 = 0;
        let mut count_skip: u32 = 0;
        let mut count_context: u32 = 0;
        let mut count_config_patch: u32 = 0;
        let mut count_directory: u32 = 0;
        let mut count_pre_command: u32 = 0;

        let mut count_exec: u32 = 0;
        let mut count_container: u32 = 0;

        let mut count_mode_split: u32 = 0;
        let mut count_mode_replace: u32 = 0;
        let mut count_mode_mirror: u32 = 0;
        let mut count_mode_custom: u32 = 0;

        for svc in self.services.values() {
            let ServiceConfig {
                target,
                env,
                default_mode,
                http_filter,
                ignore_ports,
                skip,
                run,
                context,
                config_patch,
                // `mirrord up` ignores them.
                sync: _,
                preview: _,
            } = svc;

            if *target != TargetConfig::UNSPECIFIED {
                count_target += 1;
            }
            if *env != EnvConfig::default() {
                count_env += 1;
            }
            let builtin = ServiceMode::from_name(default_mode);
            if builtin != Some(ServiceMode::default()) {
                count_default_mode += 1;
            }
            // Custom mode names are the user's, so they are only counted.
            match builtin {
                Some(ServiceMode::Split) => count_mode_split += 1,
                Some(ServiceMode::Replace) => count_mode_replace += 1,
                Some(ServiceMode::Mirror) => count_mode_mirror += 1,
                None => count_mode_custom += 1,
            }
            if http_filter.is_filter_set() {
                count_http_filter += 1;
            }
            if ignore_ports.is_empty().not() {
                count_ignore_ports += 1;
            }
            if *skip {
                count_skip += 1;
            }
            if context.is_some() {
                count_context += 1;
            }
            if config_patch.is_some() {
                count_config_patch += 1;
            }
            if run.directory.is_some() {
                count_directory += 1;
            }
            if run.pre_command.is_empty().not() {
                count_pre_command += 1;
            }

            match run.r#type {
                RunType::Exec => count_exec += 1,
                RunType::Container => count_container += 1,
            }
        }

        let mut config_fields_used = Analytics::default();
        config_fields_used.add("target", count_target);
        config_fields_used.add("env", count_env);
        config_fields_used.add("default_mode", count_default_mode);
        config_fields_used.add("http_filter", count_http_filter);
        config_fields_used.add("ignore_ports", count_ignore_ports);
        config_fields_used.add("skip", count_skip);
        config_fields_used.add("context", count_context);
        config_fields_used.add("config_patch", count_config_patch);
        config_fields_used.add("directory", count_directory);
        config_fields_used.add("pre_command", count_pre_command);
        analytics.add("config_fields_used", config_fields_used);

        let mut run_types = Analytics::default();
        run_types.add("exec", count_exec);
        run_types.add("container", count_container);
        analytics.add("run_types", run_types);

        let mut modes = Analytics::default();
        modes.add("split", count_mode_split);
        modes.add("replace", count_mode_replace);
        modes.add("mirror", count_mode_mirror);
        modes.add("custom", count_mode_custom);
        analytics.add("modes", modes);
        analytics.add(
            "num_custom_modes",
            self.modes
                .keys()
                .filter(|name| ServiceMode::from_name(name).is_none())
                .count(),
        );
        analytics.add(
            "num_db_branching_modes",
            self.modes
                .values()
                .filter(|mode| mode.db_branching.is_some())
                .count(),
        );
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use std::{collections::HashSet, str::FromStr};

    use mirrord_config::{
        feature::split_queues::QueueKind, target::TargetConfig as LayerTargetConfig,
    };
    use rstest::rstest;

    use super::*;

    /// Helper: parse YAML into UpConfig via the two-layer config system.
    fn parse(yaml: &str) -> UpConfig {
        serde_saphyr::from_str(yaml).unwrap()
    }

    /// The value at the `mirrord.json` path `layer_path` of the config `mirrord up` generates for
    /// the one service of `yaml`.
    fn layer_value(yaml: &str, layer_path: &str) -> serde_json::Value {
        let config = parse(yaml);
        let up_context = UpKubeContext {
            command_arg: None,
            common_context: config.common.context.clone(),
        };
        let mut configs = config
            .service_configs(
                &EnvKey::Provided("key".to_owned()),
                &mut HashMap::new(),
                up_context,
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap();
        value_at(
            &serde_json::to_value(configs.remove(0).config).unwrap(),
            layer_path,
        )
    }

    fn value_at(config: &serde_json::Value, layer_path: &str) -> serde_json::Value {
        let pointer: String = layer_path
            .split('.')
            .map(|segment| format!("/{segment}"))
            .collect();
        config.pointer(&pointer).cloned().unwrap_or_default()
    }

    /// Each setting of [`COMMON_LAYER_PATHS`] and [`SERVICE_LAYER_PATHS`] changes the
    /// `mirrord.json` option it's listed with, so the tables can't drift from what `mirrord up`
    /// does.
    #[test]
    fn layer_paths_match_the_generated_config() {
        let value = |setting: &str| match setting {
            "accept_invalid_certificates" => "true",
            "operator" | "telemetry" => "false",
            "context" => "my-context",
            "baggage" => "mirrord-session=abc",
            "target" => "{ path: deployment/api }",
            "env" => "{ include: A }",
            "default_mode" => "mirror",
            "http_filter" => "{ header_filter: x }",
            "ignore_ports" => "[80]",
            "preview" => "{ autoscale: true }",
            other => panic!("no value to set `{other}` to"),
        };
        let service =
            |extra: &str| format!("services:\n  api:\n{extra}    run:\n      command: [x]\n");
        let base = service("    target: none\n");

        for (setting, layer_path) in COMMON_LAYER_PATHS {
            let changed = format!("common:\n  {setting}: {}\n{base}", value(setting));
            assert_ne!(
                layer_value(&base, layer_path),
                layer_value(&changed, layer_path),
                "common.{setting} -> {layer_path}"
            );
        }
        for (setting, layer_path) in SERVICE_LAYER_PATHS {
            let mut extra = format!("    {setting}: {}\n", value(setting));
            if *setting != "target" {
                extra.push_str("    target: none\n");
            }
            assert_ne!(
                layer_value(&base, layer_path),
                layer_value(&service(&extra), layer_path),
                "services.*.{setting} -> {layer_path}"
            );
        }
    }

    fn windows_validation_fixture() -> UpConfig {
        parse(
            r#"
            services:
              exec:
                run:
                  command: ["node"]
              zeta-container:
                run:
                  type: container
                  command: ["docker"]
              alpha-container:
                run:
                  type: container
                  command: ["docker"]
            "#,
        )
    }

    #[test]
    fn defaults_applied_when_omitted() {
        let config = parse(
            r#"
            services:
              my-svc:
                run:
                  command: ["echo"]
            "#,
        );
        assert_eq!(config.common, Default::default(),);
    }

    #[test]
    fn defaults_overridden() {
        let config = parse(
            r#"
            common:
              accept_invalid_certificates: true
              operator: false
              telemetry: false
              context: "minikube"
              baggage: "mirrord-session=abc"
            services:
              my-svc:
                run:
                  command: ["echo"]
            "#,
        );
        assert_eq!(
            config.common,
            CommonConfig {
                accept_invalid_certificates: Some(true),
                operator: Some(false),
                telemetry: Some(false),
                context: Some("minikube".into()),
                baggage: Some("mirrord-session=abc".into()),
                preview: None,
            }
        );
    }

    #[test]
    fn service_with_all_fields() {
        let config = parse(
            r#"
            services:
              web:
                target:
                  path: "deployment/web-app"
                  namespace: "staging"
                env:
                  override:
                    NODE_ENV: "development"
                default_mode: split
                http_filter:
                  header_filter: "x-session: local"
                run:
                  type: container
                  command: ["docker", "run", "-p", "8080:8080", "web:latest"]
            "#,
        );
        let svc = &config.services["web"];

        assert_eq!(
            svc.target
                .unwrap_specified()
                .path
                .as_ref()
                .unwrap()
                .to_string(),
            "deployment/web-app"
        );
        assert_eq!(
            svc.target.unwrap_specified().namespace.as_deref(),
            Some("staging")
        );
        assert_eq!(
            svc.env.r#override.as_ref().unwrap()["NODE_ENV"],
            "development"
        );
        assert_eq!(svc.default_mode, Arc::<str>::from(ServiceMode::Split));
        assert_eq!(
            svc.http_filter.header_filter.as_deref(),
            Some("x-session: local")
        );
        assert_eq!(
            svc.run,
            RunConfig {
                r#type: RunType::Container,
                directory: None,
                command: vec![
                    "docker".into(),
                    "run".into(),
                    "-p".into(),
                    "8080:8080".into(),
                    "web:latest".into(),
                ],
                pre_command: Vec::new(),
            }
        );
    }

    #[test]
    fn windows_validation_accepts_exec_without_ci() {
        let mut config = windows_validation_fixture();
        config.select_services(&["exec".to_owned()], &[]).unwrap();

        config.validate_windows(false).unwrap();
    }

    #[test]
    fn windows_validation_ignores_skipped_container_services() {
        let mut config = parse(
            r#"
            services:
              exec:
                run:
                  command: ["node"]
              skipped-container:
                skip: true
                run:
                  type: container
                  command: ["docker"]
            "#,
        );
        config.select_services(&[], &[]).unwrap();

        config.validate_windows(false).unwrap();
    }

    #[test]
    fn windows_validation_rejects_selected_container_services() {
        let mut config = windows_validation_fixture();
        config
            .select_services(&["exec".to_owned(), "zeta-container".to_owned()], &[])
            .unwrap();

        assert!(matches!(
            config.validate_windows(false),
            Err(WindowsSupportError::Container(name)) if &*name == "zeta-container"
        ));
    }

    #[test]
    fn windows_validation_rejects_ci_for_exec_services() {
        let mut config = windows_validation_fixture();
        config.select_services(&["exec".to_owned()], &[]).unwrap();

        assert!(matches!(
            config.validate_windows(true),
            Err(WindowsSupportError::Ci)
        ));
    }

    #[test]
    fn multiple_services_with_different_modes() {
        let config = parse(
            r#"
            services:
              svc-a:
                run:
                  type: exec
                  directory: services/a
                  command: ["node", "a.js"]
              svc-b:
                run:
                  command: ["node", "b.js"]
            "#,
        );
        assert_eq!(config.services.len(), 2);

        for service in config.services.values() {
            assert_eq!(service.run.r#type, RunType::Exec);
        }
        assert_eq!(
            config.services["svc-a"].run.directory.as_deref(),
            Some(std::path::Path::new("services/a"))
        );
        assert_eq!(config.services["svc-b"].run.directory, None);
    }

    #[test]
    fn minimal_service_gets_defaults() {
        let config = parse(
            r#"
            services:
              svc:
                run:
                  command: ["echo"]
            "#,
        );
        let svc = &config.services["svc"];
        assert_eq!(svc.env, EnvConfig::default());
    }

    #[test]
    fn split_mode_injects_session_key_wildcard_queue_filters() {
        let config = parse(
            r#"
            common:
              operator: true
            services:
              worker:
                target:
                  path: "deployment/sqs-printer"
                run:
                  command: ["../target/debug/rust-sqs-printer"]
            "#,
        );

        let mut services = config
            .service_configs(
                &EnvKey::Provided("sqs-session".to_owned()),
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap();
        assert_eq!(services.len(), 1);

        let service = services.pop().unwrap();
        assert_eq!(service.config.operator, Some(true));
        assert!(
            service
                .config
                .feature
                .split_queues
                .is_all_wildcard_default_mode(&EnvKey::Provided("sqs-session".to_owned()))
        );
    }

    #[test]
    fn mirror_mode_injects_mirror_queue_filters() {
        let config = parse(
            r#"
                common:
                  operator: true
                services:
                  worker:
                    default_mode: mirror
                    target:
                      path: "deployment/sqs-printer"
                    run:
                      command: ["../target/debug/rust-sqs-printer"]
                "#,
        );

        let mut services = config
            .service_configs(
                &EnvKey::Provided("sqs-mirror".to_owned()),
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap();
        assert_eq!(services.len(), 1);

        let service = services.pop().unwrap();
        assert_eq!(service.config.operator, Some(true));
        assert!(
            service
                .config
                .feature
                .split_queues
                .is_all_wildcard_with_mode(
                    &EnvKey::Provided("sqs-mirror".to_owned()),
                    QueueMode::Mirror
                )
        );
    }

    #[test]
    fn config_patch_overrides_generated_split_queues_and_renders_key() {
        let key = EnvKey::Provided("jadwiga".to_owned());
        let mut services = crate::template(
            r#"
            services:
              worker:
                target:
                  path: "deployment/sqs-printer"
                config_patch:
                  feature:
                    split_queues:
                      "*":
                        queue_type: SQS
                        jq_filter: '.Body | fromjson | .headers["x-origin"] == "{{ key }}"'
                run:
                  command: ["echo"]
            "#,
            &key,
        )
        .unwrap()
        .service_configs(
            &key,
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default().strict_env(true),
        )
        .unwrap();

        let service = services.pop().unwrap();
        assert_eq!(
            service
                .config
                .feature
                .split_queues
                .of_kind(QueueKind::Sqs)
                .map(|split| (split.queue_id.as_str(), split.jq_filter.as_deref()))
                .collect::<Vec<_>>(),
            [(
                "*",
                Some(r#".Body | fromjson | .headers["x-origin"] == "jadwiga""#)
            )]
        );
    }

    #[test]
    fn config_patch_schema_error_names_service_and_actual_error() {
        let error = parse(
            r#"
            services:
              worker:
                target: none
                config_patch:
                  feature:
                    split_queues: NOT_A_SPLIT_QUEUE_CONFIG
                run:
                  command: ["echo"]
            "#,
        )
        .service_configs(
            &EnvKey::Provided("jagiellon".to_owned()),
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default().strict_env(true),
        )
        .err()
        .expect("invalid split queue shape should fail schema validation");

        let error = error.to_string();
        assert!(error.contains("service `worker`"), "{error}");
        assert!(
            error.contains("a map from queue id to its filter, or a list of queue split entries"),
            "{error}"
        );
    }

    #[test]
    fn config_patch_semantic_error_names_service_and_actual_error() {
        let error = parse(
            r#"
            services:
              worker:
                target: none
                config_patch:
                  feature:
                    split_queues:
                      "*":
                        queue_type: SQS
                        jq_filter: "["
                run:
                  command: ["echo"]
            "#,
        )
        .service_configs(
            &EnvKey::Provided("jadwiga".to_owned()),
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default().strict_env(true),
        )
        .err()
        .expect("invalid jq should fail config validation");

        let error = error.to_string();
        assert!(error.contains("service `worker`"), "{error}");
        assert!(
            error.contains("Queue splitting config is invalid"),
            "{error}"
        );
    }

    #[test]
    fn replace_mode_parses_from_config_file() {
        let config = parse(
            r#"
            services:
              svc:
                default_mode: replace
                run:
                  command: ["echo"]
            "#,
        );
        assert_eq!(
            config.services["svc"].default_mode,
            Arc::<str>::from(ServiceMode::Replace)
        );
    }

    #[test]
    fn replace_mode_copies_target_and_scales_down() {
        let mut services = parse(
            r#"
            services:
              web:
                default_mode: replace
                target:
                  path: "deployment/web"
                run:
                  command: ["echo"]
            "#,
        )
        .service_configs(
            &EnvKey::Provided("a-session".to_owned()),
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default().strict_env(true),
        )
        .unwrap();
        assert_eq!(services.len(), 1);
        let service = services.pop().unwrap();

        assert_eq!(
            service.config.feature.copy_target,
            CopyTargetConfig {
                enabled: true,
                scale_down: true,
                exclude_containers: Vec::new(),
                exclude_init_containers: Vec::new(),
            }
        );
        assert_eq!(
            service.config.feature.network.incoming.mode,
            IncomingMode::Steal
        );
    }

    #[test]
    fn replace_mode_clears_the_http_filter() {
        let mut services = parse(
            r#"
            services:
              web:
                default_mode: replace
                target:
                  path: "deployment/web"
                http_filter:
                  header_filter: "x-mirrord-user: test"
                run:
                  command: ["echo"]
            "#,
        )
        .service_configs(
            &EnvKey::Provided("a-session".to_owned()),
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default().strict_env(true),
        )
        .unwrap();
        assert_eq!(services.len(), 1);
        let service = services.pop().unwrap();

        assert!(
            service
                .config
                .feature
                .network
                .incoming
                .http_filter
                .is_filter_set()
                .not()
        );
    }

    #[test]
    fn override_mode_replaces_every_service_mode() {
        let mut config = parse(
            r#"
            services:
              a:
                default_mode: split
                run:
                  command: ["echo"]
              b:
                default_mode: replace
                run:
                  command: ["echo"]
              c:
                run:
                  command: ["echo"]
            "#,
        );

        config.override_mode(ServiceMode::Replace.into()).unwrap();
        assert!(
            config
                .services
                .values()
                .all(|svc| svc.default_mode == Arc::<str>::from(ServiceMode::Replace))
        );

        config.override_mode(ServiceMode::Split.into()).unwrap();
        assert!(
            config
                .services
                .values()
                .all(|svc| svc.default_mode == Arc::<str>::from(ServiceMode::Split))
        );

        config.override_mode(ServiceMode::Mirror.into()).unwrap();
        assert!(
            config
                .services
                .values()
                .all(|svc| svc.default_mode == Arc::<str>::from(ServiceMode::Mirror))
        );
    }

    // -- Custom modes --

    /// The config `mirrord up` generates for the one service of `yaml`.
    fn only_config(yaml: &str) -> LayerConfig {
        parse(yaml)
            .service_configs(
                &EnvKey::Provided("key".to_owned()),
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap()
            .remove(0)
            .config
    }

    /// `incoming` and `queues` set the incoming and queue modes; `queues` defaults to following
    /// `incoming`, and a mode without `incoming` is `split`.
    #[rstest]
    #[case::empty("{}", IncomingMode::Steal, QueueMode::Steal)]
    #[case::split_queues("{ queues: split }", IncomingMode::Steal, QueueMode::Steal)]
    #[case::mirror_queues("{ queues: mirror }", IncomingMode::Steal, QueueMode::Mirror)]
    #[case::mirror("{ incoming: mirror }", IncomingMode::Mirror, QueueMode::Mirror)]
    #[case::mirror_mirror_queues(
        "{ incoming: mirror, queues: mirror }",
        IncomingMode::Mirror,
        QueueMode::Mirror
    )]
    fn custom_mode_sets_incoming_and_queue_modes(
        #[case] mode: &str,
        #[case] incoming: IncomingMode,
        #[case] queues: QueueMode,
    ) {
        let config = only_config(&format!(
            r#"
            modes:
              custom: {mode}
            services:
              svc:
                default_mode: custom
                target:
                  path: "deployment/web"
                run:
                  command: ["echo"]
            "#,
        ));

        assert_eq!(config.feature.network.incoming.mode, incoming);
        assert_eq!(
            config
                .feature
                .network
                .incoming
                .http_filter
                .header_filter
                .as_deref(),
            Some("baggage: .*mirrord-session=key.*")
        );
        assert!(
            config
                .feature
                .split_queues
                .is_all_wildcard_with_mode(&EnvKey::Provided("key".to_owned()), queues)
        );
    }

    /// A custom mode without `db_branching` requests DB branching like the built-in mode its
    /// `incoming` names: `split` and `mirror` ask for every `MirrordSplitConfig` entry, `replace`
    /// for none. `queues` plays no part.
    #[rstest]
    #[case::split("{ incoming: split, queues: mirror }", true)]
    #[case::mirror("{ incoming: mirror, queues: split }", true)]
    #[case::replace("{ incoming: replace, queues: split }", false)]
    fn custom_mode_db_branching_follows_incoming(#[case] mode: &str, #[case] branches: bool) {
        let service = parse(&format!(
            r#"
            modes:
              custom: {mode}
            services:
              svc:
                default_mode: custom
                target:
                  path: "deployment/web"
                run:
                  command: ["echo"]
            "#,
        ))
        .service_configs(
            &EnvKey::Provided("key".to_owned()),
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default().strict_env(true),
        )
        .unwrap()
        .remove(0);

        let origin = match branches {
            true => RequestOrigin::Default,
            false => RequestOrigin::Config,
        };
        assert_eq!(service.db_branches_origin, origin);
        assert_eq!(
            service.config.feature.db_branches.is_empty(),
            branches.not()
        );
    }

    /// `incoming: replace` copies the target like built-in `replace`, and splits no queues even
    /// when the mode sets `queues`.
    #[test]
    fn custom_replace_mode_ignores_queues() {
        let config = only_config(
            r#"
            modes:
              takeover:
                incoming: replace
                queues: mirror
            services:
              svc:
                default_mode: takeover
                target:
                  path: "deployment/web"
                run:
                  command: ["echo"]
            "#,
        );

        assert!(config.feature.copy_target.enabled);
        assert!(config.feature.copy_target.scale_down);
        assert_eq!(config.feature.split_queues, SplitQueuesConfig::default());
    }

    /// `config_patch` is applied over what the mode sets.
    #[test]
    fn config_patch_overrides_custom_mode() {
        let config = only_config(
            r#"
            modes:
              custom:
                queues: mirror
            services:
              svc:
                default_mode: custom
                target:
                  path: "deployment/web"
                config_patch:
                  feature:
                    network:
                      incoming:
                        mode: mirror
                    split_queues: []
                run:
                  command: ["echo"]
            "#,
        );

        assert_eq!(config.feature.network.incoming.mode, IncomingMode::Mirror);
        assert_eq!(config.feature.split_queues, SplitQueuesConfig::default());
    }

    #[test]
    fn override_mode_selects_custom_modes() {
        let mut config = parse(
            r#"
            modes:
              custom: {}
            services:
              a:
                default_mode: replace
                run:
                  command: ["echo"]
              b:
                run:
                  command: ["echo"]
            "#,
        );

        config.override_mode("custom").unwrap();
        assert!(
            config
                .services
                .values()
                .all(|svc| &*svc.default_mode == "custom")
        );
    }

    /// An unknown `--mode` leaves every service's mode as it was.
    #[test]
    fn override_mode_rejects_unknown_modes() {
        let mut config = parse(
            r#"
            modes:
              custom: {}
            services:
              a:
                default_mode: replace
                run:
                  command: ["echo"]
            "#,
        );

        let UnknownMode { name, known, .. } = config.override_mode("bogus").unwrap_err();
        assert_eq!(&*name, "bogus");
        assert!(known.iter().any(|mode| &**mode == "custom"));
        assert_eq!(&*config.services["a"].default_mode, "replace");
    }

    /// `path: targetless` with a `config_patch` runs targetless, as `target: none` does. The patch
    /// merge reads the generated config back, which a path of `Target::Targetless`, `null` in
    /// JSON, failed.
    #[test]
    fn a_targetless_path_with_a_config_patch_runs_targetless() {
        let yaml = include_str!("testdata/targetless-config-patch.yaml");
        assert_eq!(
            layer_value(yaml, "agent.ttl"),
            serde_json::json!(30),
            "the patch applies"
        );
        assert_eq!(
            layer_value(yaml, "target.path"),
            serde_json::Value::Null,
            "a targetless service runs without a path"
        );
    }

    /// The target `mirrord up` runs `service` of `config` against, or the lookup by name it
    /// would do first.
    fn run_target(config: &UpConfig, service: &str) -> Result<LayerTargetConfig, UnresolvedTarget> {
        config.services[service].resolve_target(&service.into(), UpKubeContext::default())
    }

    /// A run against `path` in `namespace`, with no lookup.
    fn runs_against(
        path: &str,
        namespace: Option<&str>,
    ) -> Result<LayerTargetConfig, UnresolvedTarget> {
        Ok(LayerTargetConfig {
            path: Some(Target::from_str(path).expect("a test path parses")),
            namespace: namespace.map(Into::into),
            tag_filter: None,
            jq_filter: None,
        })
    }

    /// `--target` and `--target-namespace` win over the file's `target` for the run, each for
    /// its own field only, as `mirrord exec`'s flags do over `mirrord.json`.
    #[rstest]
    // The case IDEs pass: a service with no `target.path` runs against the picked one, without
    // looking up a workload named after it.
    #[case::path_for_an_inferred_target(
        "inferred",
        &["inferred=deployment/api"],
        &[],
        runs_against("deployment/api", None),
    )]
    // The file's namespace stays, as `mirrord exec -t` keeps `mirrord.json`'s.
    #[case::path_keeps_the_files_namespace(
        "explicit",
        &["explicit=pod/api-7d9f"],
        &[],
        runs_against("pod/api-7d9f", Some("prod")),
    )]
    // A service the file opts out with `target: none` runs against the picked target.
    #[case::path_wins_over_target_none(
        "opted-out",
        &["opted-out=deployment/api"],
        &[],
        runs_against("deployment/api", None),
    )]
    // The picker's "no target", which runs as `target: none` does, without a path.
    #[case::targetless_wins_over_a_path(
        "explicit",
        &["explicit=targetless"],
        &[],
        Ok(LayerTargetConfig {
            path: None,
            namespace: Some("prod".to_owned()),
            tag_filter: None,
            jq_filter: None,
        }),
    )]
    // The file's path stays, as `mirrord exec -n` keeps `mirrord.json`'s.
    #[case::namespace_keeps_the_files_path(
        "explicit",
        &[],
        &["explicit=dev"],
        runs_against("deployment/web", Some("dev")),
    )]
    // Without a path, the workload named after the service is looked up in the given namespace.
    #[case::namespace_moves_the_lookup(
        "inferred-ns",
        &[],
        &["inferred-ns=dev"],
        Err(unresolved_target("inferred-ns", Some("dev"), None)),
    )]
    // Both flags for one service replace both fields.
    #[case::path_and_namespace(
        "explicit",
        &["explicit=deployment/api"],
        &["explicit=dev"],
        runs_against("deployment/api", Some("dev")),
    )]
    // The odd one out: an override of another service leaves this one as the file has it.
    #[case::other_services_keep_the_files_target(
        "inferred",
        &["explicit=deployment/api"],
        &["explicit=dev"],
        Err(unresolved_target("inferred", None, None)),
    )]
    fn target_overrides_win_over_the_files_target(
        #[case] service: &str,
        #[case] paths: &[&str],
        #[case] namespaces: &[&str],
        #[case] expected: Result<LayerTargetConfig, UnresolvedTarget>,
    ) {
        let mut config = resolution_fixture();
        config
            .override_targets(&owned(paths), &owned(namespaces))
            .expect("every override names a known service with a valid value");
        assert_eq!(
            run_target(&config, service),
            expected,
            "each flag replaces only its own field of `{service}`'s target"
        );
    }

    /// A value that can't override a target fails with the error that says why, and no
    /// service's target changes, though the value before it was valid.
    #[rstest]
    // A bare target, with no service to give it to.
    #[case::no_equals_sign(&["api=deployment/api", "deployment/web"], &[])]
    // An `=` with nothing before it.
    #[case::empty_service(&["api=deployment/api", "=deployment/web"], &[])]
    // An `=` with nothing after it, for `--target`.
    #[case::empty_target(&["api=deployment/api", "web="], &[])]
    // The same, for `--target-namespace`, after a valid `--target`.
    #[case::empty_namespace(&["api=deployment/api"], &["api="])]
    fn a_value_without_a_service_and_a_value_is_rejected(
        #[case] paths: &[&str],
        #[case] namespaces: &[&str],
    ) {
        let mut config = target_override_fixture();
        let error = config
            .override_targets(&owned(paths), &owned(namespaces))
            .expect_err("a value without both sides can't override anything");
        assert!(
            matches!(error, TargetOverrideError::InvalidFlag { .. }),
            "expected InvalidFlag, got {error:?}"
        );
        assert_files_targets(&config);
    }

    /// A service the up file doesn't define is an error that lists the ones it does.
    #[rstest]
    // An unknown service given to `--target`.
    #[case::target(TargetFlag::Target, &["nope=deployment/api"], &[])]
    // The same, given to `--target-namespace`.
    #[case::namespace(TargetFlag::TargetNamespace, &[], &["nope=dev"])]
    fn a_target_for_an_unknown_service_is_rejected(
        #[case] expected_flag: TargetFlag,
        #[case] paths: &[&str],
        #[case] namespaces: &[&str],
    ) {
        let mut config = target_override_fixture();
        match config
            .override_targets(&owned(paths), &owned(namespaces))
            .expect_err("`nope` isn't in the up file")
        {
            TargetOverrideError::UnknownService {
                flag,
                service,
                available,
            } => {
                assert_eq!(
                    flag, expected_flag,
                    "the error names the flag the value came from"
                );
                assert_eq!(service, "nope", "the error names the unknown service");
                assert_eq!(
                    available,
                    ["api", "web"],
                    "the error lists the services the up file defines"
                );
            }
            other => panic!("expected UnknownService, got {other:?}"),
        }
        assert_files_targets(&config);
    }

    /// The same service twice for one flag is ambiguous, so it's rejected rather than one value
    /// winning.
    #[test]
    fn a_service_given_twice_is_rejected() {
        let mut config = target_override_fixture();
        let error = config
            .override_targets(&owned(&["api=deployment/api", "api=pod/api-7d9f"]), &[])
            .expect_err("two targets for one service");
        assert!(
            matches!(
                error,
                TargetOverrideError::DuplicateService { flag: TargetFlag::Target, ref service } if service == "api"
            ),
            "expected DuplicateService for `api`, got {error:?}"
        );
        assert_files_targets(&config);
    }

    /// A path `mirrord exec --target` wouldn't take is rejected with its parse error, naming the
    /// service.
    #[test]
    fn an_invalid_target_path_is_rejected() {
        let mut config = target_override_fixture();
        let error = config
            .override_targets(&owned(&["api=deployment/api", "web=api"]), &[])
            .expect_err("`api` has no target type prefix");
        assert!(
            matches!(
                error,
                TargetOverrideError::InvalidTarget { ref service, .. } if service == "web"
            ),
            "expected InvalidTarget for `web`, got {error:?}"
        );
        assert_files_targets(&config);
    }

    /// The override is checked against the whole file, so one for a service this run doesn't
    /// launch is no error, and doesn't make the service launch.
    #[test]
    fn a_target_for_a_service_not_launched_is_accepted() {
        let mut config = target_override_fixture();
        config
            .override_targets(&owned(&["web=deployment/web"]), &[])
            .expect("`web` is in the up file");
        config
            .select_services(&owned(&["api"]), &[])
            .expect("`api` is in the up file");
        assert_eq!(service_names(&config), HashSet::from(["api".to_owned()]));
    }

    /// `--target` and `--target-namespace` win over the target a service's `config_patch` sets,
    /// each for its own field only, as they do over `target`. What the flags leave of the patch's
    /// target still wins over `target`.
    #[rstest]
    // The odd one out: without a flag, the patch wins over `target`.
    #[case::no_flag_keeps_the_patch(
        "api",
        &[],
        &[],
        runs_against("deployment/patched", Some("patch-ns")),
    )]
    // The patch's namespace stays, since only the path is given.
    #[case::path_over_the_patch(
        "api",
        &["api=deployment/cli"],
        &[],
        runs_against("deployment/cli", Some("patch-ns")),
    )]
    // The patch's path stays, since only the namespace is given.
    #[case::namespace_over_the_patch(
        "api",
        &[],
        &["api=cli-ns"],
        runs_against("deployment/patched", Some("cli-ns")),
    )]
    // Both flags replace all of the patch's target.
    #[case::path_and_namespace_over_the_patch(
        "api",
        &["api=deployment/cli"],
        &["api=cli-ns"],
        runs_against("deployment/cli", Some("cli-ns")),
    )]
    // The short form is a path alone, so `target`'s namespace stays.
    #[case::path_over_a_short_patch(
        "short",
        &["short=deployment/cli"],
        &[],
        runs_against("deployment/cli", Some("file-ns")),
    )]
    // The short form's path stays, though the namespace isn't in the patch.
    #[case::namespace_over_a_short_patch(
        "short",
        &[],
        &["short=cli-ns"],
        runs_against("deployment/patched", Some("cli-ns")),
    )]
    // A patch's `target: null` clears what the flag doesn't set.
    #[case::path_over_a_cleared_patch(
        "cleared",
        &["cleared=deployment/cli"],
        &[],
        runs_against("deployment/cli", None),
    )]
    fn target_overrides_win_over_a_patched_target(
        #[case] service: &str,
        #[case] paths: &[&str],
        #[case] namespaces: &[&str],
        #[case] expected: Result<LayerTargetConfig, UnresolvedTarget>,
    ) {
        let mut config = parse(include_str!("testdata/target-override-patched.yaml"));
        config
            .override_targets(&owned(paths), &owned(namespaces))
            .expect("every override names a known service with a valid value");
        let up_context = UpKubeContext {
            command_arg: None,
            common_context: None,
        };
        let assembled = config
            .service_configs(
                &EnvKey::Provided("key".to_owned()),
                &mut HashMap::new(),
                up_context,
                &mut ConfigContext::default().strict_env(true),
            )
            .expect("every service has a target, and every patch merges");
        let target = assembled
            .into_iter()
            .find(|subprocess| &*subprocess.service_name == service)
            .expect("the service is in the up file")
            .config
            .target;
        assert_eq!(
            Ok(target),
            expected,
            "each flag replaces only its own field of `{service}`'s patched target"
        );
    }

    /// Two services, `api` with no target and `web` with `target: none`.
    fn target_override_fixture() -> UpConfig {
        parse(include_str!("testdata/target-override.yaml"))
    }

    /// The targets of [`target_override_fixture`] are as its file has them.
    fn assert_files_targets(config: &UpConfig) {
        assert_eq!(
            config.services["api"].target,
            TargetConfig::UNSPECIFIED,
            "a failed override changes no target"
        );
        assert_eq!(
            config.services["web"].target,
            TargetConfig::Targetless,
            "a failed override changes no target"
        );
    }

    /// `incoming: replace` on a targetless service fails the target check like built-in
    /// `replace`, naming the custom mode.
    #[test]
    fn verify_services_rejects_targetless_custom_replace_mode() {
        let config = parse(
            r#"
            modes:
              takeover:
                incoming: replace
            services:
              svc:
                default_mode: takeover
                target: none
                run:
                  command: ["echo"]
            "#,
        );

        let errors = config
            .verify_services(&EnvKey::Provided("key".to_owned()), None)
            .unwrap();
        let [ServiceError::IncompatibleTarget(target)] = errors.as_slice() else {
            panic!("expected one incompatible target, got {errors:?}");
        };
        assert_eq!(&*target.mode, "takeover");
        assert_eq!(target.target_type, TargetType::Targetless);
    }

    #[test]
    fn unknown_mode_field_is_rejected() {
        let err = serde_saphyr::from_str::<UpConfig>(
            "modes:\n  custom:\n    incomming: mirror\nservices:\n  svc:\n    run:\n      command: [x]\n",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown field `incomming`"),
            "{err}"
        );
    }

    #[test]
    fn validate_targets_accepts_replace_on_supported_targets() {
        for path in ["deployment/web", "statefulset/web", "replicaset/web"] {
            let services = parse(&format!(
                r#"
                services:
                  web:
                    default_mode: replace
                    target:
                      path: "{path}"
                    run:
                      command: ["echo"]
                "#,
            ))
            .service_configs(
                &EnvKey::Provided("a-session".to_owned()),
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap();

            validate_targets(&services)
                .unwrap_or_else(|errors| panic!("{path} rejected: {}", errors.iter().format("; ")));
        }
    }

    #[test]
    fn validate_targets_reports_every_offending_service() {
        let services = parse(
            r#"
            services:
              a:
                default_mode: replace
                target: none
                run:
                  command: ["echo"]
              b:
                target:
                  path: "label/app=web"
                run:
                  command: ["echo"]
              c:
                default_mode: replace
                target:
                  path: "rollout/web"
                run:
                  command: ["echo"]
            "#,
        )
        .service_configs(
            &EnvKey::Provided("a-session".to_owned()),
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default().strict_env(true),
        )
        .unwrap();

        let errors = validate_targets(&services)
            .expect_err("`a` and `c` are incompatible and `b` is unsupported");
        let [
            TargetValidationError::UnsupportedTargetTypes(unsupported),
            TargetValidationError::IncompatibleTargets(incompatible),
        ] = errors.as_slice()
        else {
            panic!("unexpected errors while validating targets: {errors:?}")
        };

        assert_eq!(unsupported.len(), 1);
        assert_eq!(unsupported[0].service.as_ref(), "b");

        let mut names = incompatible
            .iter()
            .map(|target| target.service.to_string())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["a", "c"]);
    }

    #[test]
    fn verify_services_rejects_label_target() {
        let errors = parse(
            r#"
            services:
              worker:
                target:
                  path: label/app=worker
                run:
                  command: ["echo"]
            "#,
        )
        .verify_services(&EnvKey::Provided("a-session".to_owned()), None)
        .unwrap();

        assert!(matches!(
            errors.as_slice(),
            [ServiceError::UnsupportedTarget(_)]
        ));
        assert_eq!(
            errors[0].to_string(),
            "Service `worker` uses a label selector target, which isn't supported with `mirrord \
             up` yet. Target a specific workload instead."
        );
    }

    #[test]
    fn specified_target_parses_correctly() {
        let config = parse(
            r#"
            services:
              svc:
                target:
                  path: "pod/my-pod/container/main"
                run:
                  command: ["echo"]
            "#,
        );
        assert_eq!(
            config.services["svc"]
                .target
                .unwrap_specified()
                .path
                .as_ref()
                .unwrap()
                .to_string(),
            "pod/my-pod/container/main"
        );
    }

    #[test]
    fn unspecified_target_parses_correctly() {
        let config = parse(
            r#"
            services:
              svc:
                run:
                  command: ["echo"]
            "#,
        );
        assert_eq!(config.services["svc"].target, TargetConfig::UNSPECIFIED);
    }

    /// Every [`TargetConfig`] state must survive serialize → parse
    /// without relying on the wizard's null-pruning in between.
    #[test]
    fn target_round_trips() {
        for target in [
            TargetConfig::Targetless,
            TargetConfig::UNSPECIFIED,
            SpecifiedTarget {
                path: Some(Target::from_str("deployment/web").unwrap()),
                namespace: Some("staging".into()),
            }
            .into(),
            SpecifiedTarget {
                path: None,
                namespace: Some("staging".into()),
            }
            .into(),
        ] {
            let yaml = serde_saphyr::to_string(&target).unwrap();
            let parsed: TargetConfig = serde_saphyr::from_str(&yaml)
                .unwrap_or_else(|e| panic!("{yaml:?} failed to parse: {e}"));
            assert_eq!(parsed, target, "round-trip through {yaml:?}");
        }
    }

    #[test]
    fn none_target_parses_correctly() {
        let config = parse(
            r#"
            services:
              svc:
                target: none
                run:
                  command: ["echo"]
            "#,
        );
        assert_eq!(config.services["svc"].target, TargetConfig::Targetless);
    }

    // -- Context resolution --

    #[rstest]
    #[case("cli-arg-set", Some("cli-context"), Some("cli-context"))]
    #[case("per-service-set", None, Some("service-context"))]
    #[case("common-set", None, Some("common-context"))]
    fn unresolved_target_chooses_correct_context(
        #[case] service_name: &str,
        #[case] cli_context_arg: Option<&str>,
        #[case] expected_kube_context: Option<&str>,
    ) {
        let config = parse(
            r#"
            common:
              context: common-context
            services:
              cli-arg-set:
                context: service-context
                run:
                  command: ["echo"]
              per-service-set:
                context: service-context
                run:
                  command: ["echo"]
              common-set:
                run:
                  command: ["echo"]
            "#,
        );

        let up_context = UpKubeContext {
            command_arg: cli_context_arg.map(Into::into),
            common_context: config.common.context.clone(),
        };

        assert_eq!(
            config
                .unresolved_targets(up_context)
                .find(|target| target.workload_name.as_ref() == service_name)
                .unwrap()
                .kube_context
                .as_deref(),
            expected_kube_context
        );
    }

    // -- Target resolution --

    fn env_key() -> EnvKey {
        EnvKey::Provided("test-key".to_owned())
    }

    fn unresolved_target(
        workload_name: &str,
        namespace: Option<&str>,
        kube_context: Option<&str>,
    ) -> UnresolvedTarget {
        UnresolvedTarget {
            workload_name: workload_name.into(),
            namespace: namespace.map(Into::into),
            kube_context: kube_context.map(Into::into),
        }
    }

    fn resolved_target(path: &str, namespace: Option<&str>) -> ResolvedTarget {
        ResolvedTarget {
            resolved: SpecifiedTarget {
                path: Some(Target::from_str(path).unwrap()),
                namespace: namespace.map(Into::into),
            },
        }
    }

    /// One service in every target state: explicit path, `none`,
    /// inferred in the default namespace, inferred in an explicit
    /// namespace.
    fn resolution_fixture() -> UpConfig {
        parse(
            r#"
            services:
              explicit:
                target:
                  path: "deployment/web"
                  namespace: "prod"
                run:
                  command: ["echo", "explicit"]
              opted-out:
                target: none
                run:
                  command: ["echo", "opted-out"]
              inferred:
                run:
                  command: ["echo", "inferred"]
              inferred-ns:
                target:
                  namespace: "staging"
                run:
                  command: ["echo", "inferred-ns"]
            "#,
        )
    }

    /// Only services without a `target.path` need cluster resolution;
    /// the service key becomes the workload name and the namespace
    /// hint (if any) is carried along.
    #[test]
    fn unresolved_targets_yields_only_services_needing_resolution() {
        let config = resolution_fixture();

        assert_eq!(
            config
                .unresolved_targets(UpKubeContext::default())
                .collect::<HashSet<_>>(),
            HashSet::from([
                unresolved_target("inferred", None, None),
                unresolved_target("inferred-ns", Some("staging"), None),
            ]),
        );
    }

    #[test]
    fn unresolved_targets_empty_when_no_service_needs_resolution() {
        let config = parse(
            r#"
            services:
              explicit:
                target:
                  path: "deployment/web"
                run:
                  command: ["echo"]
              opted-out:
                target: none
                run:
                  command: ["echo"]
            "#,
        );

        assert_eq!(
            config.unresolved_targets(UpKubeContext::default()).count(),
            0
        );
    }

    /// Explicit and `none` targets pass through as-is, inferred ones
    /// take their path/namespace from `resolved_targets`, and the used
    /// entries are drained from the map.
    #[test]
    fn service_configs_resolves_and_drains() {
        let config = resolution_fixture();
        let key = env_key();
        let mut resolved_targets = HashMap::from([
            (
                unresolved_target("inferred", None, None),
                resolved_target("deployment/inferred", Some("default")),
            ),
            (
                unresolved_target("inferred-ns", Some("staging"), None),
                resolved_target("pod/inferred-ns-7f9d8c7df8", Some("staging")),
            ),
            // Not requested by any service; must survive the drain.
            (
                unresolved_target("unrelated", None, None),
                resolved_target("deployment/unrelated", None),
            ),
        ]);

        let subprocesses: HashMap<String, SubprocessCfg> = config
            .service_configs(
                &key,
                &mut resolved_targets,
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap()
            .into_iter()
            .map(|cfg| (cfg.service_name.to_string(), cfg))
            .collect();

        assert_eq!(subprocesses.len(), 4);

        let explicit = &subprocesses["explicit"].config.target;
        assert_eq!(
            explicit.path.as_ref().unwrap().to_string(),
            "deployment/web"
        );
        assert_eq!(explicit.namespace.as_deref(), Some("prod"));

        let opted_out = &subprocesses["opted-out"].config.target;
        assert_eq!(opted_out.path, None);
        assert_eq!(opted_out.namespace, None);

        let inferred = &subprocesses["inferred"].config.target;
        assert_eq!(
            inferred.path.as_ref().unwrap().to_string(),
            "deployment/inferred"
        );
        assert_eq!(inferred.namespace.as_deref(), Some("default"));

        let inferred_ns = &subprocesses["inferred-ns"].config.target;
        assert_eq!(
            inferred_ns.path.as_ref().unwrap().to_string(),
            "pod/inferred-ns-7f9d8c7df8"
        );
        assert_eq!(inferred_ns.namespace.as_deref(), Some("staging"));

        // The run config and session key pass through untouched.
        assert_eq!(
            subprocesses["inferred"].run.command,
            vec!["echo".to_owned(), "inferred".to_owned()]
        );
        assert_eq!(subprocesses["inferred"].config.key, key);

        assert_eq!(
            resolved_targets.into_keys().collect::<Vec<_>>(),
            vec![unresolved_target("unrelated", None, None)],
        );
    }

    #[test]
    #[should_panic(expected = "No resolved entry for `inferred`")]
    fn service_configs_panics_on_missing_resolved_entry() {
        let config = parse(
            r#"
            services:
              inferred:
                run:
                  command: ["echo"]
            "#,
        );
        let key = env_key();
        let mut resolved_targets = HashMap::new();

        config
            .service_configs(
                &key,
                &mut resolved_targets,
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap();
    }

    /// The resolution step must key its answers by the exact
    /// [`UnresolvedTarget`] it was asked about -- an entry for the
    /// right workload under the wrong namespace does not count.
    #[test]
    #[should_panic(expected = "No resolved entry for `inferred-ns`")]
    fn service_configs_panics_on_namespace_mismatch() {
        let config = parse(
            r#"
            services:
              inferred-ns:
                target:
                  namespace: "staging"
                run:
                  command: ["echo"]
            "#,
        );
        let key = env_key();
        let mut resolved_targets = HashMap::from([(
            unresolved_target("inferred-ns", None, None),
            resolved_target("deployment/inferred-ns", Some("staging")),
        )]);

        config
            .service_configs(
                &key,
                &mut resolved_targets,
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap();
    }

    #[test]
    #[should_panic(expected = "must have a non-null path")]
    fn service_configs_panics_on_resolved_entry_without_path() {
        let config = parse(
            r#"
            services:
              inferred:
                run:
                  command: ["echo"]
            "#,
        );
        let key = env_key();
        let mut resolved_targets = HashMap::from([(
            unresolved_target("inferred", None, None),
            ResolvedTarget {
                resolved: SpecifiedTarget {
                    path: None,
                    namespace: None,
                },
            },
        )]);

        config
            .service_configs(
                &key,
                &mut resolved_targets,
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .unwrap();
    }

    // -- Service selection --

    fn selection_fixture() -> UpConfig {
        parse(include_str!("testdata/selection.yaml"))
    }

    fn service_names(config: &UpConfig) -> HashSet<String> {
        config.services.keys().map(|k| k.to_string()).collect()
    }

    #[test]
    fn no_selection_drops_skipped_services() {
        let mut config = selection_fixture();
        config.select_services(&[], &[]).unwrap();
        assert_eq!(
            service_names(&config),
            HashSet::from(["a".to_owned(), "c".to_owned()]),
        );
    }

    #[test]
    fn selection_keeps_only_named_services() {
        let mut config = selection_fixture();
        config.select_services(&["a".to_owned()], &[]).unwrap();
        assert_eq!(service_names(&config), HashSet::from(["a".to_owned()]));
    }

    #[test]
    fn explicit_selection_overrides_skip() {
        let mut config = selection_fixture();
        config.select_services(&["b".to_owned()], &[]).unwrap();
        assert_eq!(service_names(&config), HashSet::from(["b".to_owned()]));
    }

    #[test]
    fn unknown_service_errors_and_lists_available() {
        let mut config = selection_fixture();
        let err = config
            .select_services(&["nope".to_owned(), "a".to_owned()], &[])
            .unwrap_err();
        match err {
            SelectError::UnknownServices { unknown, available } => {
                assert_eq!(unknown, vec!["nope".to_owned()]);
                assert_eq!(available, vec!["a", "b", "c"]);
            }
            other => panic!("expected UnknownServices, got {other:?}"),
        }
    }

    fn owned(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    /// `--debug` takes services that run: ones named explicitly, or ones not skipped when none
    /// are named.
    #[rstest::rstest]
    #[case::named(&["b"], &["b"])]
    #[case::not_skipped(&[], &["a"])]
    #[case::several_not_skipped(&[], &["c", "a"])]
    #[case::several_named(&["a", "b"], &["b", "a"])]
    fn debugging_launched_services_is_accepted(#[case] selected: &[&str], #[case] debug: &[&str]) {
        let mut config = selection_fixture();
        config
            .select_services(&owned(selected), &owned(debug))
            .expect("every debugged service is launched");
    }

    /// Every unknown `--debug` name is reported at once, and the known one among them is not.
    #[test]
    fn debugging_unknown_services_errors_and_lists_them_all() {
        let mut config = selection_fixture();
        match config
            .select_services(&[], &owned(&["nope", "a", "gone"]))
            .unwrap_err()
        {
            SelectError::UnknownServices { unknown, available } => {
                assert_eq!(
                    unknown,
                    ["nope", "gone"],
                    "only the unknown names, all of them"
                );
                assert_eq!(available, ["a", "b", "c"]);
            }
            other => panic!("expected UnknownServices, got {other:?}"),
        }
    }

    /// A known service that does not run can't be held: the IDE would wait for a hold line
    /// that never comes. Every such service is reported, and none that is launched.
    #[rstest::rstest]
    #[case::another_one_named(&["a"], &["c"], &["c"])]
    #[case::skipped(&[], &["b"], &["b"])]
    #[case::some_of_several(&["a"], &["b", "a", "c"], &["b", "c"])]
    fn debugging_services_that_are_not_launched_errors(
        #[case] selected: &[&str],
        #[case] debug: &[&str],
        #[case] expected: &[&str],
    ) {
        let mut config = selection_fixture();
        match config
            .select_services(&owned(selected), &owned(debug))
            .unwrap_err()
        {
            SelectError::DebugNotSelected { services } => assert_eq!(services, expected),
            other => panic!("expected DebugNotSelected, got {other:?}"),
        }
    }

    /// A container service's local process is the container runtime's client, not the app, so
    /// it can't be held. Every such service is reported at once, in the order given, and the exec
    /// one among them is not.
    #[test]
    fn debugging_container_services_errors_and_lists_them_all() {
        let mut config = parse(include_str!("testdata/debug-run-types.yaml"));
        match config
            .select_services(&[], &owned(&["queue", "api", "db"]))
            .unwrap_err()
        {
            SelectError::DebugNotExec { services } => assert_eq!(
                services,
                ["queue", "db"],
                "only the container services, all of them"
            ),
            other => panic!("expected DebugNotExec, got {other:?}"),
        }
    }

    /// An exec service can be held while container services run next to it.
    #[test]
    fn debugging_an_exec_service_beside_containers_is_accepted() {
        let mut config = parse(include_str!("testdata/debug-run-types.yaml"));
        config
            .select_services(&[], &owned(&["api"]))
            .expect("`api` runs with `type: exec`, so it can be held");
    }

    #[test]
    fn no_selection_with_all_skipped_errors() {
        let mut config = parse(
            r#"
            services:
              only:
                skip: true
                run:
                  command: ["echo"]
            "#,
        );
        assert!(matches!(
            config.select_services(&[], &[]).unwrap_err(),
            SelectError::AllSkipped
        ));
    }

    // -- Preview without a target --

    /// The config `mirrord preview up` generates for the one service of `yaml`.
    fn preview_service(yaml: &str) -> LayerConfig {
        parse(yaml)
            .assemble_services(
                &EnvKey::Provided("key".to_owned()),
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
                SessionKind::Preview,
            )
            .unwrap()
            .remove(0)
            .config
    }

    /// Whether the targetless check reports `feature.network.incoming` as ignored for `config`.
    fn warns_about_incoming(config: &LayerConfig) -> bool {
        let mut context = ConfigContext::default().strict_env(true);
        config.verify_for_targetless_preview(&mut context).unwrap();
        context
            .into_warnings()
            .iter()
            .any(|warning| warning.contains("`feature.network.incoming` is ignored"))
    }

    /// A service under `mirrord preview up`, with `extra` as more settings of the service. Its
    /// branch comes from `config_patch`, as `mirrord up` adds none to a service without a target.
    fn preview_yaml(target: &str, extra: &str) -> String {
        format!(
            r#"
            services:
              svc:
                target: {target}
                run:
                  command: ["echo"]
                {extra}
                config_patch:
                  feature:
                    db_branches:
                      - type: pg
                        connection:
                          url:
                            type: secret
                            name: pg
                            key: url
            "#
        )
    }

    /// Every preview session runs as the `split` mode, which sets the incoming mode to steal. A
    /// service without a target has nothing to steal for, and the targetless check compares
    /// incoming against the default, so a service that set no incoming must not be told
    /// `feature.network.incoming` is ignored.
    #[test]
    fn targetless_preview_does_not_report_incoming_nobody_set() {
        let config = preview_service(&preview_yaml("none", ""));

        assert!(!warns_about_incoming(&config));
    }

    /// Incoming the service did set is still reported, and a patch keeps the mode it asked for.
    #[test]
    fn targetless_preview_reports_incoming_the_service_set() {
        let filter = preview_service(&preview_yaml(
            "none",
            r#"http_filter: { header_filter: "x-user: me" }"#,
        ));
        assert!(warns_about_incoming(&filter));

        let ignore_ports = preview_service(&preview_yaml("none", "ignore_ports: [8080]"));
        assert!(warns_about_incoming(&ignore_ports));

        let patched = preview_service(
            r#"
            services:
              svc:
                target: none
                run:
                  command: ["echo"]
                config_patch:
                  feature:
                    network:
                      incoming: off
                    db_branches:
                      - type: pg
                        connection:
                          url:
                            type: secret
                            name: pg
                            key: url
            "#,
        );
        assert_eq!(patched.feature.network.incoming.mode, IncomingMode::Off);
        assert!(warns_about_incoming(&patched));
    }

    /// A preview with a target keeps the mode its pods need to get traffic.
    #[test]
    fn targeted_preview_keeps_the_split_incoming_mode() {
        let config = preview_service(&preview_yaml("{ path: \"deployment/web\" }", ""));

        assert_eq!(config.feature.network.incoming.mode, IncomingMode::Steal);
    }

    // -- Preview image selection --

    fn preview_fixture() -> UpConfig {
        parse(
            r#"
            services:
              built:
                run:
                  command: ["echo"]
              synced:
                run:
                  command: ["echo"]
                sync:
                  files:
                    - local: app
                      remote: /app
              skipped-sync:
                skip: true
                run:
                  command: ["echo"]
                sync:
                  files:
                    - local: app
                      remote: /app
              plain:
                run:
                  command: ["echo"]
            "#,
        )
    }

    /// `mirrord preview up` previews only the services with an image.
    #[test]
    fn preview_up_takes_only_the_services_with_an_image() {
        let mut config = preview_fixture();
        let context = ConfigContext::default()
            .override_env(preview_image_env("synced"), "registry.example/synced:v1");

        let images = config
            .select_preview_images(&[], &context, PreviewRun::Up)
            .unwrap();

        assert_eq!(service_names(&config), HashSet::from(["synced".to_owned()]));
        assert_eq!(
            images.skipped,
            vec![
                (Arc::from("built"), SkipReason::NoImage),
                (Arc::from("plain"), SkipReason::NoImage),
                (Arc::from("skipped-sync"), SkipReason::NoImage),
            ]
        );
    }

    /// A service with `target: none` whose patch has the operator provision branch databases is
    /// those databases: no pod runs, so there is no image to wait for, and `mirrord preview up`
    /// previews it as it is. A service without a target and without such branches (none, or
    /// only a local Redis one) has nothing to preview, so it is skipped for lack of an image like
    /// a service with a target.
    #[test]
    fn preview_up_keeps_a_service_without_a_target_only_with_operator_branches() {
        let mut config = parse(
            r#"
            services:
              orders-db:
                target: none
                config_patch:
                  feature:
                    db_branches:
                      - type: pg
                        connection:
                          url: { type: secret, name: pg, key: url }
                run:
                  command: ["echo"]
              cache:
                target: none
                config_patch:
                  feature:
                    db_branches:
                      - id: scratch
                        type: redis
                        location: local
                        connection:
                          url: { type: env, variable: REDIS_URL }
                run:
                  command: ["echo"]
              worker:
                target: none
                run:
                  command: ["echo"]
              web:
                run:
                  command: ["echo"]
            "#,
        );

        let images = config
            .select_preview_images(&[], &ConfigContext::default(), PreviewRun::Up)
            .unwrap();

        assert_eq!(
            service_names(&config),
            HashSet::from(["orders-db".to_owned()])
        );
        assert!(images.picked.is_empty());
        assert_eq!(
            images.skipped,
            vec![
                (Arc::from("cache"), SkipReason::NoImage),
                (Arc::from("web"), SkipReason::NoImage),
                (Arc::from("worker"), SkipReason::NoImage),
            ]
        );
    }

    /// `mirrord preview sync` previews only the services with `sync`, each of its image or else of
    /// the target's image, and keeps their `sync` also with an image. An image names its service,
    /// so it previews a service with `skip` too.
    #[test]
    fn preview_sync_takes_only_the_services_with_sync() {
        let mut config = preview_fixture();
        let context = ConfigContext::default()
            .override_env(preview_image_env("synced"), "registry.example/synced:v1");

        let images = config
            .select_preview_images(&[], &context, PreviewRun::Sync)
            .unwrap();

        assert_eq!(service_names(&config), HashSet::from(["synced".to_owned()]));
        assert_eq!(
            images.picked["synced"],
            (
                "registry.example/synced:v1".to_owned(),
                PreviewImageSource::Env
            )
        );
        assert_eq!(
            images.skipped,
            vec![
                (Arc::from("built"), SkipReason::NoSync),
                (Arc::from("plain"), SkipReason::NoSync),
                (Arc::from("skipped-sync"), SkipReason::Skip),
            ]
        );

        let mut config = preview_fixture();
        let flags = ["skipped-sync=registry.example/skipped:v1".to_owned()];
        let images = config
            .select_preview_images(&flags, &ConfigContext::default(), PreviewRun::Sync)
            .unwrap();
        assert_eq!(
            service_names(&config),
            HashSet::from(["synced".to_owned(), "skipped-sync".to_owned()])
        );
        assert_eq!(
            images.skipped,
            vec![
                (Arc::from("built"), SkipReason::NoSync),
                (Arc::from("plain"), SkipReason::NoSync),
            ]
        );
    }

    /// A run with nothing to preview fails: `preview up` when no service has an image, and
    /// `preview sync` when no service has `sync` without `skip`.
    #[test]
    fn a_run_with_nothing_to_preview_fails() {
        let mut config = preview_fixture();
        assert!(matches!(
            config.select_preview_images(&[], &ConfigContext::default(), PreviewRun::Up),
            Err(PreviewImageError::NoImages)
        ));

        let mut config = preview_fixture();
        config
            .services
            .retain(|name, _| ["plain", "skipped-sync"].contains(&name.as_ref()));
        assert!(matches!(
            config.select_preview_images(&[], &ConfigContext::default(), PreviewRun::Sync),
            Err(PreviewImageError::NothingToSync)
        ));
    }

    // -- Error cases --

    #[test]
    fn error_missing_run() {
        let err = serde_saphyr::from_str::<UpConfig>(
            r#"
            services:
              svc:
                default_mode: split
            "#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("missing field `run`"),
            "expected error about missing run, got: {err}"
        );
    }

    /// A typo of `target: none` gets `none` added to the message as a hint.
    #[rstest]
    #[case::typo("nnoe", "; did you mean `none`?")]
    #[case::uppercase("NONE", "; did you mean `none`?")]
    #[case::unrelated("deployment", "")]
    fn error_invalid_target_string(#[case] target: &str, #[case] hint: &str) {
        let err = serde_saphyr::from_str::<UpConfig>(&format!(
            "services:\n  svc:\n    target: {target}\n    run:\n      command: [x]\n"
        ))
        .unwrap_err();
        let expected = format!(
            "line 3 column 5: invalid value: string \"{target}\", expected `none`, a target \
             mapping, or nothing at all{hint}\n"
        );
        assert!(
            err.to_string().contains(&expected),
            "no `{expected}` in: {err}"
        );
    }

    // -- Analytics --

    fn collect(config: &UpConfig) -> serde_json::Value {
        let mut analytics = Analytics::default();
        config.collect_analytics(&mut analytics);
        serde_json::to_value(&analytics).unwrap()
    }

    #[test]
    fn analytics_minimal_config_reports_zero_counts() {
        let config = parse(
            r#"
            services:
              svc:
                run:
                  command: ["echo"]
            "#,
        );

        assert_json_diff::assert_json_eq!(
            collect(&config),
            serde_json::json!({
                "num_services": 1,
                "common_fields_used": {
                    "accept_invalid_certificates": false,
                    "operator": false,
                    "telemetry": false,
                    "context": false,
                    "baggage": false,
                    "preview_autoscale": false,
                },
                "config_fields_used": {
                    "target": 0,
                    "env": 0,
                    "default_mode": 0,
                    "http_filter": 0,
                    "ignore_ports": 0,
                    "skip": 0,
                    "context": 0,
                    "config_patch": 0,
                    "directory": 0,
                    "pre_command": 0
                },
                "run_types": {
                    "exec": 1,
                    "container": 0,
                },
                "modes": {
                    "split": 1,
                    "replace": 0,
                    "mirror": 0,
                    "custom": 0,
                },
                "num_custom_modes": 0,
                "num_db_branching_modes": 0,
            }),
        );
    }

    /// Services in custom modes are counted, but the user's mode names are never sent.
    #[test]
    fn analytics_counts_custom_modes_without_their_names() {
        let config = parse(
            r#"
            modes:
              secret-name: {}
              unused: {}
            services:
              a:
                default_mode: secret-name
                run:
                  command: ["echo"]
              b:
                default_mode: mirror
                run:
                  command: ["echo"]
            "#,
        );

        let analytics = collect(&config);
        assert_eq!(analytics["modes"]["custom"], 1);
        assert_eq!(analytics["modes"]["mirror"], 1);
        assert_eq!(analytics["num_custom_modes"], 2);
        assert_eq!(analytics["config_fields_used"]["default_mode"], 2);
        assert!(analytics.to_string().contains("secret-name").not());
    }

    #[test]
    fn analytics_common_fields_tracked_individually() {
        let config = parse(
            r#"
            common:
              accept_invalid_certificates: true
              telemetry: false
              baggage: "secret-baggage"
            services:
              svc:
                run:
                  command: ["echo"]
            "#,
        );

        let result = collect(&config);
        assert_eq!(
            result["common_fields_used"]["accept_invalid_certificates"],
            true
        );
        assert_eq!(result["common_fields_used"]["operator"], false);
        assert_eq!(result["common_fields_used"]["telemetry"], true);
        assert_eq!(result["common_fields_used"]["baggage"], true);
        assert!(result.to_string().contains("secret-baggage").not());
    }

    #[test]
    fn analytics_service_fields_aggregated_across_services() {
        // Three services: svc-a sets target + ignore_ports, svc-b sets env + http_filter,
        // svc-c sets target only. Counts should reflect the per-field population density
        // (e.g. `target: 2`, `http_filter: 1`).
        let config = parse(
            r#"
            services:
              svc-a:
                target:
                  path: "deployment/web-app"
                ignore_ports: [8080]
                run:
                  command: ["echo"]
              svc-b:
                context: "magical-mystery-cluster"
                env:
                  override:
                    KEY: "value"
                http_filter:
                  header_filter: "x-custom: foo"
                run:
                  type: container
                  command: ["docker", "run", "img"]
              svc-c:
                target:
                  path: "deployment/other"
                config_patch:
                  feature:
                    hostname: false
                run:
                  command: ["echo"]
            "#,
        );

        let result = collect(&config);
        assert_eq!(result["num_services"], 3);
        assert_eq!(result["config_fields_used"]["target"], 2);
        assert_eq!(result["config_fields_used"]["env"], 1);
        assert_eq!(result["config_fields_used"]["http_filter"], 1);
        assert_eq!(result["config_fields_used"]["ignore_ports"], 1);
        assert_eq!(result["config_fields_used"]["default_mode"], 0);
        assert_eq!(result["config_fields_used"]["context"], 1);
        assert_eq!(result["config_fields_used"]["config_patch"], 1);
        assert_eq!(result["run_types"]["exec"], 2);
        assert_eq!(result["run_types"]["container"], 1);
    }
}

#[cfg(test)]
mod schema {
    use super::UpConfig;

    /// The `mirrord-up.yaml` schema at the repo root, next to `mirrord-schema.json`.
    const SCHEMA_FILE_PATH: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../mirrord-up-schema.json");

    fn generate() -> String {
        serde_json::to_string_pretty(&schemars::schema_for!(UpConfig))
            .expect("Failed generating schema!")
    }

    /// Writes the `mirrord-up.yaml` schema to `mirrord-up-schema.json`.
    ///
    /// Run it after **ANY** change to the config types, including doc-only changes:
    ///
    /// ```sh
    /// cargo test -p mirrord-up generate_up_schema -- --ignored
    /// ```
    #[test]
    #[ignore]
    fn generate_up_schema() {
        std::fs::write(SCHEMA_FILE_PATH, generate()).expect("Failed writing schema file!");
    }

    #[test]
    fn up_schema_file_is_up_to_date() {
        let existing = std::fs::read_to_string(SCHEMA_FILE_PATH)
            .expect("Schema file doesn't exist!")
            .replace("\r\n", "\n");

        assert!(
            existing == generate(),
            "mirrord-up-schema.json is outdated, regenerate it with \
             `cargo test -p mirrord-up generate_up_schema -- --ignored`"
        );
    }
}
