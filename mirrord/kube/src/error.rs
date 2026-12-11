use std::{convert::Infallible, fmt};

use kube::{
    Resource,
    config::{InClusterError, KubeconfigError},
};
use mirrord_config::target::TargetType;
use thiserror::Error;
use tower::retry::backoff::InvalidBackoff;

pub type Result<T, E = KubeApiError> = std::result::Result<T, E>;

/// Failure to resolve Kubernetes configuration from either the local kubeconfig or the
/// in-cluster environment.
///
/// mirrord resolves the local kubeconfig itself so it can retain the selected context name
/// alongside the resulting [`kube::Config`].
#[derive(Debug, Error)]
#[error("failed to infer config: in-cluster: ({in_cluster}), kubeconfig: ({kubeconfig})")]
pub struct KubeConfigInferenceError {
    in_cluster: InClusterError,
    #[source]
    kubeconfig: KubeconfigError,
}

impl KubeConfigInferenceError {
    pub(crate) fn new(in_cluster: InClusterError, kubeconfig: KubeconfigError) -> Self {
        Self {
            in_cluster,
            kubeconfig,
        }
    }
}

#[derive(Debug, Error)]
pub enum KubeApiError {
    #[error(transparent)]
    KubeError(#[from] kube::Error),

    #[error("Invalid workload label selector: {0}")]
    InvalidLabelSelector(#[from] kube::core::ParseExpressionError),

    #[error("Connection to agent failed: {0}")]
    KubeConnectionError(#[from] std::io::Error),

    #[error("Failed to infer Kube config: {0}")]
    InferKubeConfigError(#[from] KubeConfigInferenceError),

    #[error("Failed to load Kube config: {0}")]
    KubeConfigPathError(#[from] kube::config::KubeconfigError),

    #[error("Timeout waiting for agent to be ready")]
    AgentReadyTimeout,

    /// The WebSocket upgrade request that opens the port-forward to the agent pod failed.
    #[error("Agent port-forward WebSocket upgrade failed: {0}")]
    AgentPortForward(#[source] Box<kube::Error>),

    #[error("Port not found in port forward")]
    PortForwardFailed,

    /// This error should never happen, but has to exist if we don't want to unwrap.
    #[error("None runtime data for non-targetless agent. This is a bug.")]
    MissingRuntimeData,

    #[error("Failed to load incluster Kube config: {0}")]
    KubeInclusterError(#[from] kube::config::InClusterError),

    #[error("Path expansion for kubeconfig failed: {0}")]
    ConfigPathExpansionError(String),

    /// We fetched a malformed resource using [`kube`] (should not happen).
    /// Construct with [`Self::missing_field`] or [`Self::invalid_value`] for consistent error
    /// messages.
    #[error("Kube API returned a malformed resource: {0}")]
    MalformedResource(String),

    /// Resource fetched using [`kube`] is in invalid state.
    /// Construct with [`Self::invalid_state`] for consistent error messages.
    #[error("Resource fetched from Kube API is invalid: {0}")]
    InvalidResourceState(String),

    /// A logical target that selects multiple resources has no target-ready member.
    #[error("Target is not ready: {0}")]
    InvalidTargetState(String),

    /// Attempted to create an `OperatorTarget` from a resource that cannot be an immediate target.
    ///
    /// Create this variant with the [`KubeApiError::requires_copy`] method.
    #[error("targeting {0} requires the `copy_target` feature")]
    RequiresCopy(
        /// Should be plural name of the resource
        String,
    ),

    /// Attempted to list a specific resource type with `mirrord ls` but was unable to because the
    /// operator was required.
    #[error(
        "The requested resource type `{0}` could not be listed because it requires the operator."
    )]
    TargetTypeRequiresOperator(TargetType),

    /// Attempted to list a specific resource type with `mirrord ls` but was unable to because that
    /// type cannot be listed (for example, cannot list targets of type "targetless".
    #[error("Targets of type `{0}` cannot be listed.")]
    InvalidTargetType(TargetType),

    /// Attempted to list a specific resource type with `mirrord ls` but was unable to because
    /// listing that type has not been implemented.
    #[error("Targets of type `{0}` cannot be listed. This is a bug.")]
    InvalidTargetTypeBug(TargetType),

    #[error(transparent)]
    InvalidBackoff(#[from] InvalidBackoff),

    /// Generic failure of the agent pod startup routine.
    #[error("Failed to wait for the agent pod to start: {0}")]
    AgentPodStartError(String),

    /// Spawned agent pod was deleted during startup.
    #[error("Agent pod was unexpectedly deleted")]
    AgentPodDeleted,

    /// Target node has no room for a new agent pod.
    #[error("Node `{node_name}` is out of pod capacity (currently running {pod_count} pods)")]
    NodeOutOfPods { node_name: String, pod_count: usize },

    /// Apiserver returned non-u16 version numbers
    #[error("apiserver returned invalid {field} version number: {data}")]
    InvalidVersionNumber { field: &'static str, data: String },

    /// The kubeconfig user couldn't be serialized into the key of the process's shared client
    /// (see [`crate::client_cache`]).
    #[error("failed to key the shared kube client by its kubeconfig user")]
    ClientKey(#[source] serde_json::Error),

    /// The kubeconfig user couldn't be serialized into the hash that says which config a shared
    /// credential belongs to (see [`crate::shared_credentials`]).
    #[error("failed to hash the kubeconfig user for its shared credential")]
    CredentialConfigHash(#[source] serde_json::Error),

    /// This executable's path, which runs the credential shim, couldn't be found.
    #[error("failed to find this executable's path for the kube credential shim")]
    CredentialShimPath(#[source] std::io::Error),

    /// This process was told twice which credential file to share.
    #[error("this process already shares kube credentials through a file")]
    CredentialsAlreadyShared,

    /// A refresh was asked of a process that shares no credential file.
    #[error("this process shares no kube credential file to refresh")]
    CredentialsNotShared,
}

impl KubeApiError {
    /// Use when a resource fetched with [`kube`] is missing some expected field.
    /// Pass full path to the field, e.g. `.spec.selector.matchLabels`.
    ///
    /// Produces [`KubeApiError::MalformedResource`].
    pub fn missing_field<R: Resource<DynamicType = ()>>(resource: &R, field_path: &str) -> Self {
        let kind = R::kind(&());
        let name = resource.meta().name.as_ref();
        let namespace = resource.meta().namespace.as_deref().unwrap_or("default");

        let message = match name {
            Some(name) => format!("{kind} `{namespace}/{name}` is missing field `{field_path}`"),
            None => format!("{kind} is missing field `{field_path}`"),
        };

        Self::MalformedResource(message)
    }

    /// Use when a resource fetched with [`kube`] is has an invalid field (e.g. node IP does not
    /// parse into [`IpAddr`](std::net::IpAddr)). Pass full path to the field, e.g.
    /// `.spec.selector.matchLabels`.
    ///
    /// Produces [`KubeApiError::MalformedResource`].
    pub fn invalid_value<R: Resource<DynamicType = ()>, T: fmt::Display>(
        resource: &R,
        field_path: &str,
        info: T,
    ) -> Self {
        let kind = R::kind(&());
        let name = resource.meta().name.as_ref();
        let namespace = resource.meta().namespace.as_deref().unwrap_or("default");

        let message = match name {
            Some(name) => {
                format!("field `{field_path}` in {kind} `{namespace}/{name}` is invalid: {info}")
            }
            None => format!("field `{field_path}` in a {kind} is invalid: {info}"),
        };

        Self::MalformedResource(message)
    }

    /// Use when a resource fetched with [`kube`] is in invalid state, e.g. node is hosting too many
    /// pods or pod is not running the selected container.
    ///
    /// Produces [`KubeApiError::InvalidResourceState`].
    pub fn invalid_state<R: Resource<DynamicType = ()>, T: fmt::Display>(
        resource: &R,
        info: T,
    ) -> Self {
        let kind = R::kind(&());
        let name = resource.meta().name.as_ref();
        let namespace = resource.meta().namespace.as_deref().unwrap_or("default");

        let message = match name {
            Some(name) => {
                format!("{kind} `{namespace}/{name}` is in invalid state: {info}")
            }
            None => format!("{kind} is in invalid state: {info}"),
        };

        Self::InvalidResourceState(message)
    }

    pub fn requires_copy<R: Resource<DynamicType = ()>>() -> Self {
        Self::RequiresCopy(R::plural(&()).into_owned())
    }
}

impl From<Infallible> for KubeApiError {
    fn from(_: Infallible) -> Self {
        unreachable!()
    }
}
