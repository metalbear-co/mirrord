use std::{
    fmt::Debug,
    ops::Not,
    sync::{Mutex, MutexGuard},
};

use http::StatusCode;
use kube::{Resource, api::ListParams};
use mirrord_config::LayerConfig;
use mirrord_kube::{
    api::kubernetes::{KubeEnvironment, resolve_kube_environment},
    client_cache::shared_client_builder,
    error::KubeApiError,
    retry::retry_policy_from_config,
};
use mirrord_operator::{
    client::{NoClientCert, OperatorAccess, OperatorApi, layered_client},
    sso::OperatorLogin,
};
use mirrord_progress::Progress;
use serde::de::DeserializeOwned;

use crate::error::CliError;

/// Create a kube client according to the layer config, carrying its `baggage`, with a request
/// buffer of 1024 requests and a retry policy according to the layer config.
///
/// Built from the same base as the operator client, so it reaches the operator the way the run
/// does: through the kubeconfig, or through the selected operator login without reading one.
pub(crate) async fn kube_client_from_layer_config(
    layer_config: &LayerConfig,
) -> Result<kube::Client, CliError> {
    kube_client_and_access_from_layer_config(layer_config)
        .await
        .map(|(client, _)| client)
}

/// [`kube_client_from_layer_config`] together with how the client reaches the operator, for
/// commands that read ordinary cluster resources: under a login only the operator's own API
/// answers, so they ask the operator instead.
pub(crate) async fn kube_client_and_access_from_layer_config(
    layer_config: &LayerConfig,
) -> Result<(kube::Client, OperatorAccess), CliError> {
    let (config, access) = OperatorApi::<NoClientCert>::base_client_config(layer_config).await?;

    let client = retry_policy_from_config(&layer_config.startup_retry)
        .map_err(KubeApiError::from)
        .and_then(|retry| layered_client(config, retry, access.login().is_some()))
        .map_err(|error| {
            CliError::friendlier_error_or_else(error, CliError::CreateKubeApiFailed)
        })?;
    Ok((client, access))
}

/// Runs the kubeconfig's credential helper for `layer_config` now, in this process's console, by
/// building the process's shared kube client for it.
///
/// `mirrord up` runs the helper again in each service's `mirrord exec` and internal proxy, where
/// a login prompt is prefixed with the service's name or held back until the proxy is up. Running
/// it here first shows any prompt before those start, and lets a helper with a cache of its own
/// (such as `kubelogin` with device code) answer the later runs without asking again.
///
/// Best effort: a failure is only logged, and the step that needs the client reports it.
pub(crate) async fn log_in_up_front(layer_config: &LayerConfig) {
    let config = match OperatorApi::<NoClientCert>::base_client_config(layer_config).await {
        Ok((config, _)) => config,
        Err(error) => {
            tracing::debug!(%error, "no kube config to log in with up front");
            return;
        }
    };
    // Only an exec helper can prompt or take long; any other credential costs nothing to defer.
    if config.auth_info.exec.is_none() {
        return;
    }
    if let Err(error) = shared_client_builder(&config) {
        tracing::debug!(%error, "logging in up front failed");
    }
}

/// Namespace to query when not spanning all namespaces, first match wins:
/// - `target.namespace` from the mirrord config (set by the `-n` flag)
/// - kubeconfig default namespace
///
/// An empty `target.namespace`, such as an exported but empty `MIRRORD_TARGET_NAMESPACE`, names no
/// namespace, so it falls back to the kubeconfig's like an unset one.
pub(crate) fn resolve_namespace(layer_config: &LayerConfig, client: &kube::Client) -> String {
    layer_config
        .target
        .namespace
        .clone()
        .filter(|namespace| namespace.is_empty().not())
        .unwrap_or_else(|| client.default_namespace().to_owned())
}

/// Get a vector of `T`s if T is defined on the cluster. If the list request returns a 404, assume
/// `T` is not defined on this cluster and return `Ok(None)`. Any other error gets converted to a
/// `CliError`.
pub(crate) async fn list_resource_if_defined<R, P>(
    resource_api: &kube::Api<R>,
    status_progress: &mut P,
) -> Result<Option<Vec<R>>, CliError>
where
    R: Resource<DynamicType = ()> + Clone + Debug + DeserializeOwned,
    P: Progress,
{
    match resource_api.list(&ListParams::default()).await {
        Ok(branches) => Ok(Some(branches.items)),
        Err(kube::Error::Api(err)) if err.code == StatusCode::NOT_FOUND => {
            status_progress.info(&format!(
                "Can't list {}, assuming they're not enabled on this cluster.",
                R::plural(&())
            ));
            Ok(None)
        }
        Err(e) => {
            status_progress.failure(Some(&format!("failed to list {}", R::plural(&()))));
            Err(CliError::ListTargetsFailed(
                mirrord_kube::error::KubeApiError::KubeError(e),
            ))
        }
    }
}

/// Get a single `R` by name, or `Ok(None)` if it does not exist (or the kind is not served, which
/// also answers 404). Any other error gets converted to a `CliError`.
pub(crate) async fn get_resource_if_defined<R, P>(
    resource_api: &kube::Api<R>,
    name: &str,
    status_progress: &mut P,
) -> Result<Option<R>, CliError>
where
    R: Resource<DynamicType = ()> + Clone + Debug + DeserializeOwned,
    P: Progress,
{
    match resource_api.get_opt(name).await {
        Ok(found) => Ok(found),
        Err(e) => {
            status_progress.failure(Some(&format!("failed to get {}", R::plural(&()))));
            Err(CliError::ListTargetsFailed(
                mirrord_kube::error::KubeApiError::KubeError(e),
            ))
        }
    }
}

/// Kubernetes settings of the run's mirrord config, shown before the final CLI error by
/// [`crate::error::print_run_kube_environment`].
static RUN_KUBE_INPUTS: Mutex<Option<RunKubeInputs>> = Mutex::new(None);

/// Where the run's mirrord config came from.
#[derive(Debug, Default)]
pub(crate) enum ConfigSource {
    /// No config file was used.
    #[default]
    None,
    /// Config file at this path.
    File(String),
    /// Config resolved by the parent `mirrord up` process.
    MirrordUp,
}

/// Namespace the command works in.
#[derive(Debug, Default)]
pub(crate) enum RunNamespace {
    /// Every namespace (`-A`). Set from the command arguments when the environment is shown,
    /// because `-A` is not part of the mirrord config.
    All,
    /// `target.namespace` from the mirrord config, which `-n` sets.
    Named(String),
    /// Default namespace of the selected kube context.
    #[default]
    KubeDefault,
}

impl RunNamespace {
    fn of(config: &LayerConfig) -> Self {
        config
            .target
            .namespace
            .clone()
            .map(Self::Named)
            .unwrap_or(Self::KubeDefault)
    }
}

/// Kubernetes environment settings of the session.
#[derive(Debug, Default)]
pub(crate) struct RunKubeInputs {
    pub(crate) config_source: ConfigSource,
    /// `kubeconfig` from the mirrord config, or `KUBECONFIG` when it merges several files.
    pub(crate) kubeconfig: Option<String>,
    pub(crate) kube_context: Option<String>,
    pub(crate) namespace: RunNamespace,
    /// Host of the operator the run is logged in to. When set, the run reaches the operator
    /// through that login and never reads a kubeconfig, not even to describe a failure.
    pub(crate) operator_login: Option<String>,
}

/// The Kubernetes environment of a run, displayed by [`crate::error::print_run_kube_environment`].
#[derive(Debug)]
pub(crate) struct RunKubeEnvironment {
    /// Settings that selected the environment.
    pub(crate) inputs: RunKubeInputs,
    /// What the kubeconfig says about the selected context.
    pub(crate) resolved: Option<KubeEnvironment>,
}

/// Records the Kubernetes settings of the resolved `config`, so that a failing command can show
/// them. The kubeconfig is only read when the error is shown, see [`take_run_kube_environment`],
/// and not at all when the run is logged in to an operator.
///
/// Only the first resolved config of the run is recorded, so a command that resolves its config
/// again does not replace it.
pub(crate) fn record_run_kube_environment(
    config_source: ConfigSource,
    config: &LayerConfig,
    login: Option<&OperatorLogin>,
) {
    let mut recorded = lock_run_kube_inputs();
    if recorded.is_some() {
        return;
    }

    let kubeconfig = config.kubeconfig.clone().or_else(|| {
        std::env::var_os("KUBECONFIG")
            .filter(|paths| std::env::split_paths(paths).count() > 1)
            .map(|paths| paths.to_string_lossy().into_owned())
    });

    *recorded = Some(RunKubeInputs {
        config_source,
        kubeconfig,
        kube_context: config.kube_context.clone(),
        namespace: RunNamespace::of(config),
        operator_login: login.map(|login| login.host().to_owned()),
    });
}

/// Call after changing the target namespace of an already resolved `config`.
pub(crate) fn update_run_target_namespace(config: &LayerConfig) {
    if let Some(inputs) = lock_run_kube_inputs().as_mut() {
        inputs.namespace = RunNamespace::of(config);
    }
}

/// Takes the recorded settings and reads the kubeconfig for the context they select.
/// `all_namespaces` is whether the command was run with `-A`.
///
/// Reading the kubeconfig can be slow for large files, so it only happens here, on the error
/// path, and not every time a config is resolved.
pub(crate) fn take_run_kube_environment(all_namespaces: bool) -> Option<RunKubeEnvironment> {
    let mut inputs = lock_run_kube_inputs().take()?;
    if all_namespaces {
        inputs.namespace = RunNamespace::All;
    }
    if inputs.operator_login.is_some() {
        return Some(RunKubeEnvironment {
            inputs,
            resolved: None,
        });
    }
    let resolved = resolve_kube_environment(
        inputs.kubeconfig.as_deref(),
        inputs.kube_context.as_deref(),
    )
    .inspect_err(
        |error| tracing::debug!(%error, "failed to resolve kube environment for error reporting"),
    )
    .ok();

    Some(RunKubeEnvironment { inputs, resolved })
}

fn lock_run_kube_inputs() -> MutexGuard<'static, Option<RunKubeInputs>> {
    // This is best effort. Poisoned lock should not fail the command.
    RUN_KUBE_INPUTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
