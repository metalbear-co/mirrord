use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    ops::Not,
    sync::Arc,
    time::Duration,
};

use base64::{Engine, engine::general_purpose};
use chrono::{DateTime, Utc};
use connect_params::{BranchDbNames, ConnectParams};
use error::{OperatorApiError, OperatorApiResult, OperatorOperation};
use http::{HeaderName, HeaderValue, StatusCode, request::Request};
use k8s_openapi::{
    ByteString, api::apps::v1::Deployment, apimachinery::pkg::apis::meta::v1::OwnerReference,
};
use kube::{
    Api, Client, Config, Resource, ResourceExt,
    api::{ApiResource, DynamicObject, GroupVersionKind, ListParams, PostParams},
    client::{ClientBuilder, retry::RetryPolicy},
};
use login_routes::LoginRoutesLayer;
use mirrord_analytics::{
    AnalyticsOperatorProperties, Reporter, SanitizedString, UP_DB_BRANCHES_REPORT_PREFIX,
    UpSessionDbBranch,
};
use mirrord_auth::{
    certificate::Certificate,
    credential_store::{CredentialStoreSync, UserIdentity},
    credentials::{CiApiKey, Credentials, LicenseValidity},
    error::CredentialStoreError,
};
use mirrord_config::{
    LayerConfig,
    config::EnvKey,
    feature::{
        database_branches::{
            BranchCopyMode, DatabaseBranchConfig, DatabaseBranchesConfig, SplitConfigDbBranches,
            SplitConfigRequest, TargetPodNeed, default_creation_timeout_secs,
        },
        split_queues::{QueueKind, QueueSplit, SplitQueuesConfig},
    },
    retry::StartupRetryConfig,
    target::{Target, TargetDisplay},
};
use mirrord_kube::{
    api::{
        kubernetes::{
            create_kube_config_with_context,
            rollout::{Rollout, RolloutSpec, workload_ref::WorkloadRef},
        },
        runtime::RuntimeDataProvider,
    },
    error::KubeApiError,
    resolved::{ResolvedResource, ResolvedTarget},
    retry::retry_policy_from_config,
};
use mirrord_operator_websocket::{connection::OperatorConnection, upgrade};
use mirrord_progress::Progress;
use preview_sync::PreviewSyncConnection;
use preview_wake::PreviewWakeConnection;
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use tower::{buffer::BufferLayer, retry::RetryLayer};
use tracing::Level;
use uuid::Uuid;

use crate::{
    client::{
        database_branches::{
            CreatedBranches, DatabaseBranchParams, TARGET_NAMESPACE_ANNOTATION,
            UnifiedDatabaseBranchParams, create_branches, create_mongodb_branches,
            create_mysql_branches, create_pg_branches, destroy_branch_hint,
            ensure_branch_migrations, list_existing_branches, list_reusable_mongodb_branches,
            list_reusable_mysql_branches, list_reusable_pg_branches, ownership_label_selector,
            relay_source_compatibility_warnings, reused_branch_connection_sources,
            wait_for_pending_branches,
        },
        queue_split_progress::{QueueSplitProgress, SplitWarnings},
        split_config_branches::{
            MIRRORD_SESSION_KEY_LABEL, MigrationPaths, ResolvedSplitConfigBranches,
            UP_SERVICE_ANNOTATION, apply_resolved_entries, check_attach_copy_mode,
            entries_with_migrations, same_source_warnings,
        },
    },
    crd::{
        MirrordClusterOperatorUserCredential, MirrordOperatorCrd, MirrordOperatorSpec,
        NewOperatorFeature, OPERATOR_STATUS_NAME, SessionCrd, SessionShare, SessionStartupError,
        TargetCrd,
        copy_target::{CopyTargetCrd, CopyTargetPhase, CopyTargetSpec},
        db_branching::{
            branch_database::{BranchDatabase, BranchDatabaseSpec, DatabaseDialect, DialectConfig},
            mongodb::MongodbBranchDatabase,
            mysql::MysqlBranchDatabase,
            pg::PgBranchDatabase,
            split_config::{
                AllEntries, COPY_MODE_NOT_ALLOWED_REASON, ResolveSplitConfigDbBranchesRequest,
                ResolveSplitConfigDbBranchesResponse, SplitConfigCopyMode,
                SplitConfigDbBranchesRequest,
            },
        },
        session::{KubeResourceTarget, SessionCiInfo, SessionTarget, UpSessionInfo},
    },
    share::LocalShareRequest,
    sso::OperatorLogin,
    types::{
        CLIENT_CERT_HEADER, CLIENT_HOSTNAME_HEADER, CLIENT_NAME_HEADER, CONNECT_PARAMS_HEADER,
        FeatureGateHitRequest, MIRRORD_CLI_VERSION_HEADER, PaidFeatureGate, SESSION_ID_HEADER,
        SHARE_SINK_HEADER,
    },
};

pub mod access;
pub mod connect_params;
mod credentials;
pub mod database_branches;
mod discovery;
pub mod error;
pub mod login_routes;
pub mod preview_sessions;
pub mod preview_sync;
pub mod preview_wake;
mod queue_split_progress;
pub mod session_start;
pub mod split_config_branches;

pub use access::{
    OperatorAccess, OperatorAccessError, active_operator_login, check_config_under_login,
    check_operator_enabled_under_login, session_login,
};
pub use discovery::operator_installed;
pub use queue_split_progress::temporal_mirror_warning;

const BAGGAGE_HEADER: &str = "baggage";

/// How often a session's start that waits on the cluster calls [`Progress::keep_alive`]. The
/// IDEs give up on a session that prints nothing for two minutes by default.
pub(crate) const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// Awaits `future`, calling [`Progress::keep_alive`] on `progress` every
/// [`KEEP_ALIVE_INTERVAL`] meanwhile, so an IDE doesn't give up on a wait that prints nothing,
/// like a branch database that takes minutes to become ready.
///
/// Only for a `future` that ends on its own, see [`Progress::keep_alive`].
pub(crate) async fn keep_alive_while<P: Progress, F: Future>(progress: &P, future: F) -> F::Output {
    let mut ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + KEEP_ALIVE_INTERVAL,
        KEEP_ALIVE_INTERVAL,
    );
    tokio::pin!(future);
    loop {
        tokio::select! {
            output = &mut future => return output,
            _ = ticks.tick() => progress.keep_alive(),
        }
    }
}

/// Builds a client from `config` with the layers mirrord's operator clients carry: a request
/// buffer, retries per `retry`, and, when `through_login`, the [`LoginRoutesLayer`] that
/// sends branch database requests to the operator's route for them. [`OperatorApi`]'s clients,
/// its session clients and the CLI's kube and profile clients are built here, so a new one built
/// the same way gets the reroute without remembering the layer. Callers build `retry` from
/// `startup_retry` themselves, so each keeps the error it reports for an invalid retry config.
pub fn layered_client(
    config: Config,
    retry: RetryPolicy,
    through_login: bool,
) -> Result<Client, KubeApiError> {
    Ok(ClientBuilder::try_from(config)
        .map_err(KubeApiError::from)?
        .with_layer(&BufferLayer::new(1024))
        .with_layer(&RetryLayer::new(retry))
        .with_layer(&LoginRoutesLayer::new(through_login))
        .build())
}

/// Adds the `baggage` header every request in `config` will carry, so the operator it names
/// serves them.
pub fn add_baggage_header(config: &mut Config, baggage: Option<&str>) -> OperatorApiResult<()> {
    if let Some(baggage) = baggage {
        config.headers.push((
            HeaderName::from_static(BAGGAGE_HEADER),
            HeaderValue::from_str(baggage)?,
        ));
    }

    Ok(())
}

/// State of client's [`Certificate`] the should be attached to some operator requests.
pub trait ClientCertificateState: fmt::Debug {}

/// Represents a [`ClientCertificateState`] where we don't have the certificate.
#[derive(Debug, Clone)]
pub struct NoClientCert {
    /// [`Config::headers`] here contain some extra entries:
    /// 1. [`CLIENT_HOSTNAME_HEADER`] (if available)
    /// 2. [`CLIENT_NAME_HEADER`] (if available)
    /// 3. [`MIRRORD_CLI_VERSION_HEADER`]
    ///
    /// Can be used to create a certified [`Client`] when the [`Certificate`] is available.
    base_config: Config,
}

impl ClientCertificateState for NoClientCert {}

/// Represents a [`ClientCertificateState`] where have the certificate.
pub struct PreparedClientCert {
    /// Prepared client certificate.
    cert: Certificate,
}

impl fmt::Debug for PreparedClientCert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedClientCert")
            .field("cert_public_key_data", &self.cert.public_key_data())
            .finish()
    }
}

impl ClientCertificateState for PreparedClientCert {}

/// Represents a [`ClientCertificateState`] where we attempted to prepare the certificate and we may
/// have failed.
pub struct MaybeClientCert {
    cert_result: Result<Certificate, OperatorApiError>,
}

impl fmt::Debug for MaybeClientCert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaybeClientCert")
            .field("cert_result", &self.cert_result)
            .finish()
    }
}

impl ClientCertificateState for MaybeClientCert {}

/// Created operator session. Can be obtained from [`OperatorApi::prepare_session`] or
/// [`OperatorApi::connect_in_new_session`], and later used in
/// [`OperatorApi::connect_to_session`] or [`OperatorApi::connect_in_existing_session`].
///
/// # Note
///
/// Contains enough information to enable connecting with target without fetching
/// [`MirrordOperatorCrd`] again.
#[derive(Clone, Serialize, Deserialize)]
pub struct OperatorSession {
    /// Random session id, generated locally.
    id: u64,
    /// URL where websocket connection request should be sent.
    connect_url: String,
    /// The namespace of the session's target, which the operator files the session's
    /// [`SessionCrd`] view under, so [`SessionShareReader`] can read the view with the
    /// namespaced route. `None` for sessions that can't be shared, such as copied targets and
    /// multi-cluster sessions from a kubeconfig.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
    /// Base64-encoded connect query string, sent in the [`CONNECT_PARAMS_HEADER`] header.
    ///
    /// Set only when the operator advertises [`NewOperatorFeature::ConnectParamsInHeader`]. When
    /// present, [`Self::connect_url`] carries only `connect=true` and the rest of the parameters
    /// travel in this header, so the request survives ingress proxies that reject the
    /// percent-encoded JSON we put in query strings (e.g. GKE Connect Gateway).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connect_params_header: Option<String>,
    /// Client certificate, should be included as header in the websocket connection request.
    client_cert: Certificate,
    /// Operator license fingerprint, right now only for setting [`Reporter`] properties.
    operator_license_fingerprint: Option<String>,
    /// Version of the operator, right now only for [`fmt::Debug`] implementation.
    operator_version: Version,
    /// Version of `mirrord_protocol` used by the operator.
    pub operator_protocol_version: Option<Version>,
    /// Allow the layer to attempt reconnection
    pub allow_reconnect: bool,
    /// OpenTelemetry (OTel) / W3C trace context.
    /// See [OTel docs](https://opentelemetry.io/docs/specs/otel/context/env-carriers/#environment-variable-names)
    traceparent: Option<String>,
    /// OpenTelemetry (OTel) / W3C baggage propagator.
    /// See [OTel docs](https://opentelemetry.io/docs/specs/otel/context/env-carriers/#environment-variable-names)
    baggage: Option<String>,
    /// The operator login URL the session was prepared under, `None` for a kubeconfig. A
    /// reconnect reads that login from the store, not the one selected now, so a `mirrord login
    /// --url` to another operator in the meantime never sends this session there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    login_url: Option<String>,
    /// Whether connections to this session carry [`SHARE_SINK_HEADER`], set with
    /// [`Self::mark_share_sink`]. Never serialized: the CLI hands the session to its child
    /// processes through the environment, and only the intproxy may mark its own connections.
    #[serde(skip)]
    is_share_sink: bool,
}

impl OperatorSession {
    /// Returns the operator session ID.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Makes every connection to this session, reconnects included, carry
    /// [`SHARE_SINK_HEADER`]. Only the intproxy of a shared session calls it.
    pub fn mark_share_sink(&mut self) {
        self.is_share_sink = true;
    }
}

impl fmt::Debug for OperatorSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug_struct = f.debug_struct("OperatorSession");
        debug_struct
            .field("id", &format!("{:X}", self.id))
            .field("connect_url", &self.connect_url)
            .field("namespace", &self.namespace)
            .field(
                "connect_params_in_header",
                &self.connect_params_header.is_some(),
            )
            .field("cert_public_key_data", &self.client_cert.public_key_data())
            .field(
                "operator_license_fingerprint",
                &self.operator_license_fingerprint,
            )
            .field("operator_protocol_version", &self.operator_protocol_version)
            .field("operator_version", &self.operator_version)
            .field("allow_reconnect", &self.allow_reconnect)
            .field("traceparent", &self.traceparent)
            .field("baggage", &self.baggage)
            .field("is_share_sink", &self.is_share_sink);
        debug_struct.finish()
    }
}

/// How long one read of a share link may take, so that a hung read fails the CLI's read instead
/// of hanging it.
const SHARE_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Reads the share link of a session started with `share`, as the operator serves it to the
/// session's owner in [`Session::share`](crate::crd::Session::share).
///
/// It reads the session's `sessions` view through the namespaced route, because users whose
/// roles are namespaced can't `get` the cluster-wide path. The CLI builds one for its read loop
/// and reuses it, because building its client can run the kubeconfig's credential plugin, and the
/// CLI reads the link again while the operator's watch catches up with the session.
#[derive(Clone)]
pub struct SessionShareReader {
    api: Api<SessionCrd>,
    name: String,
}

/// Why [`SessionShareReader::read`] failed.
#[derive(Debug, Error)]
pub enum SessionShareReadError {
    /// Kubernetes refused the read because the user's roles don't allow `get` on `sessions`.
    #[error(
        "Share links need permission to get `sessions` in the `operator.metalbear.co` API group. Ask your platform team to update the mirrord roles."
    )]
    MissingPermission,

    /// Kubernetes or the operator refused the read for another reason, such as credentials that
    /// expired. Reading again doesn't help. The text is the refusal's own message.
    #[error(
        "The cluster refused to read this session's share link: {0}. Check that you're logged in to the cluster and that your roles allow it, then restart the session."
    )]
    Refused(String),

    /// The cluster didn't answer the read in time. A later read may work.
    #[error(
        "Reading this session's share link timed out. Check your connection to the cluster, then restart the session."
    )]
    TimedOut,

    /// The read failed for a reason the client can't tell apart from a passing one, such as a
    /// lost connection.
    #[error(transparent)]
    Operator(#[from] OperatorApiError),
}

impl SessionShareReader {
    /// Builds the reader with the session's certificate.
    ///
    /// Only a session with a target namespace can be shared, so a session without one is an
    /// error instead of a read through the cluster-wide route, which namespaced roles would
    /// refuse with a misleading permission error.
    #[mirrord_macros::boxed_future]
    pub async fn new(
        layer_config: &LayerConfig,
        session: &OperatorSession,
    ) -> OperatorApiResult<Self> {
        let Some(namespace) = &session.namespace else {
            return Err(OperatorApiError::LocalShare(
                "This session has no target namespace, so it has no share link.".to_owned(),
            ));
        };
        let client = OperatorApi::session_client(layer_config, session).await?;

        Ok(Self {
            api: Api::namespaced(client, namespace),
            name: session.id.to_string(),
        })
    }

    /// Reads the share link. `None` when the operator serves no link for the session, which
    /// includes a session that it doesn't serve, or doesn't serve yet.
    #[tracing::instrument(level = Level::TRACE, skip(self), fields(session = %self.name), ret)]
    pub async fn read(&self) -> Result<Option<SessionShare>, SessionShareReadError> {
        let result = tokio::time::timeout(SHARE_READ_TIMEOUT, self.api.get(&self.name))
            .await
            .map_err(|_| SessionShareReadError::TimedOut)?;

        match result {
            Ok(view) => Ok(view.spec.session.share),
            Err(kube::Error::Api(status)) if status.code == StatusCode::NOT_FOUND => Ok(None),
            Err(kube::Error::Api(status))
                if status.code == StatusCode::FORBIDDEN
                    && status.details.as_ref().is_some_and(|details| {
                        details.kind == SessionCrd::plural(&())
                            && details.group == SessionCrd::group(&())
                    }) =>
            {
                Err(SessionShareReadError::MissingPermission)
            }
            Err(kube::Error::Api(status))
                if matches!(
                    StatusCode::from_u16(status.code),
                    Ok(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
                ) =>
            {
                Err(SessionShareReadError::Refused(status.message.clone()))
            }
            Err(error) => Err(OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::ReadShareLink,
            }
            .into()),
        }
    }
}

/// How long one read of a session's start-up error may take. The CLI reads it every few seconds
/// while its handshake waits, so a read that hangs longer only delays the next one.
const STARTUP_ERROR_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Reads why the operator couldn't start a session's agents or connect to them, as the operator
/// serves it to the session's owner in
/// [`Session::startup_error`](crate::crd::Session::startup_error).
///
/// It reads the same namespaced `sessions` view as [`SessionShareReader`], but every read is best
/// effort: the error only explains a start-up that is already failing, so
/// a failed read must never fail the session. That is why it doesn't share
/// [`SessionShareReadError`], where a refused read is fatal.
#[derive(Clone)]
pub struct SessionStartupErrorReader {
    api: Api<SessionCrd>,
    name: String,
}

impl SessionStartupErrorReader {
    /// Builds the reader on the client of `api`, the API that prepared the session, because that
    /// client already authenticates with the session's certificate. A client of its own would
    /// read the kubeconfig again, and could run its credential plugin again, before every
    /// handshake.
    ///
    /// `None` for a session without a target namespace, such as a copied target or a
    /// multi-cluster session from a kubeconfig. The operator serves the error on its owner's `get`
    /// through either route, but the reader uses the namespaced one, because namespaced roles can't
    /// `get` the cluster-wide path, so it needs the session's namespace.
    ///
    /// Don't build one for a targetless session. Such a session has a namespace, but the operator
    /// serves its view only on the cluster-wide route, so every read would get a 404.
    pub fn new(api: &OperatorApi<PreparedClientCert>, session: &OperatorSession) -> Option<Self> {
        let namespace = session.namespace.as_deref()?;

        Some(Self {
            api: Api::namespaced(api.client().clone(), namespace),
            name: session.id.to_string(),
        })
    }

    /// Reads the session's start-up error. `Ok(None)` when the operator serves no error for the
    /// session. That is usually because there is none, such as before an agent failed to start,
    /// or because the operator cleared it after an agent loaded. It also covers a session that
    /// the operator doesn't keep errors for, or no longer keeps them for, and a read that the
    /// operator doesn't treat as the session owner's. Callers should tell `Ok(None)` apart from a
    /// failed read, because only a successful read can show that an error an earlier read found
    /// is gone.
    ///
    /// A failed read is logged at debug, and the caller decides what it means. It never fails
    /// the session, because it only leaves the CLI without an explanation for a start-up that is
    /// already failing.
    #[tracing::instrument(
        level = Level::TRACE,
        skip(self),
        fields(session = %self.name),
        ret,
        err(level = Level::DEBUG)
    )]
    pub async fn read(&self) -> Result<Option<SessionStartupError>, SessionStartupErrorReadError> {
        let view = tokio::time::timeout(STARTUP_ERROR_READ_TIMEOUT, self.api.get(&self.name))
            .await
            .map_err(|_| SessionStartupErrorReadError::TimedOut)??;

        Ok(view.spec.session.startup_error)
    }
}

/// Why [`SessionStartupErrorReader::read`] failed. Callers don't fail on it: it only means that
/// the read didn't say whether the session still has a start-up error.
#[derive(Debug, Error)]
pub enum SessionStartupErrorReadError {
    /// The read failed, such as for a session that the operator doesn't serve yet (404), roles
    /// without `get` on `sessions` (403), or a connection to the cluster that failed.
    #[error("failed to read the session's start-up error: {0}")]
    Kube(#[from] kube::Error),

    /// The cluster didn't answer the read in time. A later read may work.
    #[error("reading the session's start-up error timed out")]
    TimedOut,
}

/// A session started by `mirrord up`.
#[derive(Clone, Debug)]
pub struct UpSession {
    /// What the operator is told about the session, with the connect params.
    pub info: UpSessionInfo,
    /// The `mirrord up` service the session runs. Only the CLI uses it (see
    /// [`OperatorApi::prepare_branch_dbs`]); it is never sent to the operator.
    pub service: Arc<str>,
}

/// Connection to an operator target.
pub struct OperatorSessionConnection {
    pub session: Box<OperatorSession>,
    pub conn: OperatorConnection,
    /// Ports declared by the target container, see
    /// [`RuntimeData::container_ports`](mirrord_kube::api::runtime::RuntimeData::container_ports).
    ///
    /// Empty when we do not know them: the session is targetless, uses a copy target or spans
    /// multiple clusters, or this is a connection to an existing session.
    pub target_container_ports: Vec<u16>,
}

impl fmt::Debug for OperatorSessionConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OperatorSessionConnection")
            .field(&self.session)
            .finish_non_exhaustive()
    }
}

/// Result of [`OperatorApi::prepare_session`]: a session ready to be connected to with
/// [`OperatorApi::connect_to_session`], along with the context needed to recover the first
/// connection when the session was prepared over a reused copy target that has since been
/// deleted.
pub struct PreparedSession {
    pub session: OperatorSession,
    /// Whether [`Self::session`] connects to a copy target reused from a previous session. Such a
    /// copy may exceed its idle TTL and be deleted before the first connection is made.
    reused_copy: bool,
    /// Database branches prepared for this session, kept for rebuilding the connect URL in case
    /// the reused copy target has to be recreated.
    branch_db_names: BranchDbNames,
    /// See [`OperatorSessionConnection::target_container_ports`].
    target_container_ports: Vec<u16>,
}

/// Wrapper over mirrord operator API.
#[derive(Clone)]
pub struct OperatorApi<C> {
    /// For making requests to kubernetes API server.
    client: Client,
    /// Prepared client certificate. If present, [`Self::client`] sends [`CLIENT_CERT_HEADER`] with
    /// each request.
    client_cert: C,
    /// Fetched operator resource.
    operator: MirrordOperatorCrd,
    /// Named kubeconfig context used to create [`Self::client`].
    kube_context: Option<String>,
    machine_id: Option<Uuid>,
    /// URL of the API server [`Self::client`] talks to. Unlike [`Self::kube_context`], it tells
    /// clusters apart: two contexts can name one cluster.
    cluster_url: String,
    /// The URL of the operator login [`Self::client`] reaches the operator with, `None` through
    /// the kubeconfig. Under a login only the operator's own API group answers, so the workload is
    /// never read from here, and the sessions this API prepares stay bound to that operator.
    login_url: Option<String>,
}

impl<C> fmt::Debug for OperatorApi<C>
where
    C: ClientCertificateState,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperatorApi")
            .field("default_namespace", &self.client.default_namespace())
            .field("client_cert", &self.client_cert)
            .field("operator_version", &self.operator.spec.operator_version)
            .field(
                "operator_protocol_version",
                &self.operator.spec.protocol_version,
            )
            .field(
                "operator_license_fingerprint",
                &self.operator.spec.license.fingerprint,
            )
            .finish()
    }
}

impl OperatorApi<NoClientCert> {
    /// Attempts to fetch the [`MirrordOperatorCrd`] resource and create an instance of this API.
    /// In case of error response from the Kubernetes API server, executes an extra API discovery
    /// step to confirm that the operator is not installed.
    ///
    /// If certain that the operator is not installed, returns [`None`].
    ///
    /// NOTE: `SpinnerProgress` can interfere with any printed messages coming from interactive
    /// authentication with the cluster, for example via the kubelogin tool
    #[mirrord_macros::boxed_future]
    #[tracing::instrument(level = Level::TRACE, skip_all, err)]
    pub async fn try_new<P, R>(
        config: &LayerConfig,
        reporter: &mut R,
        progress: &P,
    ) -> OperatorApiResult<Option<Self>>
    where
        R: Reporter,
        P: Progress,
    {
        let (base_config, access) = Self::base_client_config(config).await?;
        let kube_context = access.kube_context().map(ToOwned::to_owned);
        let login_url = access.login().map(|login| login.url.clone());
        let cluster_url = base_config.cluster_url.to_string();

        let retry = retry_policy_from_config(&config.startup_retry)?;
        let client =
            progress.suspend(|| layered_client(base_config.clone(), retry, login_url.is_some()))?;

        let operator: Result<MirrordOperatorCrd, _> =
            Api::all(client.clone()).get(OPERATOR_STATUS_NAME).await;

        let error = match operator {
            Ok(operator) => {
                reporter.set_operator_properties(AnalyticsOperatorProperties {
                    client_hash: None,
                    license_hash: operator
                        .spec
                        .license
                        .fingerprint
                        .as_deref()
                        .map(SanitizedString::from_base64),
                });

                return Ok(Some(Self {
                    client,
                    client_cert: NoClientCert { base_config },
                    operator,
                    kube_context,
                    machine_id: reporter.machine_id(),
                    cluster_url,
                    login_url,
                }));
            }

            // kube api failed to get the operator, let's see if it's installed though
            Err(error @ kube::Error::Api(..)) => {
                match discovery::operator_installed(&client).await {
                    // operator is required, but we failed for some reason
                    Err(..) if config.operator == Some(true) => error,
                    // the operator is not installed, or discovery failed and the operator is not
                    // required
                    Ok(false) | Err(..) => {
                        return Ok(None);
                    }
                    // the operator is there, but we failed getting it
                    Ok(true) => error,
                }
            }

            Err(error) => error,
        };

        Err(OperatorApiError::KubeError {
            error,
            operation: OperatorOperation::FindingOperator,
        })
    }

    /// Builds a client for the operator-hosted sessions-manager routes, which kube-apiserver
    /// authenticates on its own. Unlike [`Self::connect_in_existing_session`], it carries no client
    /// certificate. `login_url` is the operator login the run started under, read from the store
    /// as [`Self::session_client`] does; `None` is the kubeconfig.
    pub async fn serverless_sessions_manager_client(
        layer_config: &LayerConfig,
        login_url: Option<&str>,
    ) -> OperatorApiResult<Client> {
        let login = match login_url {
            Some(url) => Some(session_login(url).await?),
            None => None,
        };
        let through_login = login.is_some();
        let (config, _) = Self::client_config_with(layer_config, login).await?;
        let retry = retry_policy_from_config(&layer_config.startup_retry)?;

        layered_client(config, retry, through_login).map_err(OperatorApiError::CreateKubeClient)
    }

    #[mirrord_macros::boxed_future]
    #[tracing::instrument(level = Level::TRACE, skip(reporter, progress, ci_api_key))]
    pub async fn with_ci_api_key<P, R>(
        self,
        reporter: &mut R,
        progress: &P,
        layer_config: &LayerConfig,
        ci_api_key: &CiApiKey,
    ) -> OperatorApi<MaybeClientCert>
    where
        R: Reporter,
        P: Progress,
    {
        let certificate = ci_api_key.credentials().as_ref();

        reporter.set_operator_properties(AnalyticsOperatorProperties {
            client_hash: Some(SanitizedString::from_bytes(&certificate.public_key_data())),
            license_hash: self
                .operator
                .spec
                .license
                .fingerprint
                .as_deref()
                .map(SanitizedString::from_base64),
        });

        self.prepare_with_certificate(progress, layer_config, certificate)
            .await
    }

    #[tracing::instrument(level = Level::TRACE, skip(progress))]
    async fn prepare_with_certificate<P>(
        self,
        progress: &P,
        layer_config: &LayerConfig,
        certificate: &Certificate,
    ) -> OperatorApi<MaybeClientCert>
    where
        P: Progress,
    {
        let previous_client = self.client.clone();
        let through_login = self.through_login();

        let result = Self::build_authenticated_client(
            progress,
            layer_config,
            certificate,
            self.client_cert.base_config,
            through_login,
        );

        match result {
            Ok(new_client) => OperatorApi {
                client: new_client,
                client_cert: MaybeClientCert {
                    cert_result: Ok(certificate.clone()),
                },
                operator: self.operator,
                kube_context: self.kube_context,
                machine_id: self.machine_id,
                cluster_url: self.cluster_url,
                login_url: self.login_url,
            },

            Err(error) => OperatorApi {
                client: previous_client,
                client_cert: MaybeClientCert {
                    cert_result: Err(error),
                },
                operator: self.operator,
                kube_context: self.kube_context,
                machine_id: self.machine_id,
                cluster_url: self.cluster_url,
                login_url: self.login_url,
            },
        }
    }

    /// Builds a new [`Client`] with the given client certificate attached as a header,
    /// and mirrord's retry/buffering layers applied. `through_login` reroutes branch database
    /// requests to the operator's route for them (see [`login_routes`]).
    fn build_authenticated_client<P: Progress>(
        progress: &P,
        layer_config: &LayerConfig,
        certificate: &Certificate,
        mut config: Config,
        through_login: bool,
    ) -> Result<Client, OperatorApiError> {
        let header = Self::make_client_cert_header(certificate)?;

        config
            .headers
            .push((HeaderName::from_static(CLIENT_CERT_HEADER), header));

        let retry = retry_policy_from_config(&layer_config.startup_retry)?;

        progress
            .suspend(|| layered_client(config, retry, through_login))
            .map_err(OperatorApiError::CreateKubeClient)
    }

    /// Prepares client [`Certificate`] to be sent in all subsequent requests to the operator.
    /// In case of failure, state of this API instance does not change.
    #[mirrord_macros::boxed_future]
    #[tracing::instrument(level = Level::TRACE, skip(reporter, progress))]
    pub async fn with_client_certificate<P, R>(
        self,
        reporter: &mut R,
        progress: &P,
        layer_config: &LayerConfig,
    ) -> OperatorApi<MaybeClientCert>
    where
        R: Reporter,
        P: Progress,
    {
        let previous_client = self.client.clone();
        let operator_crd = self.operator.clone();
        let kube_context = self.kube_context.clone();
        let machine_id = self.machine_id;
        let cluster_url = self.cluster_url.clone();
        let login_url = self.login_url.clone();

        let result = async move {
            let certificate = self.get_client_certificate().await?;

            reporter.set_operator_properties(AnalyticsOperatorProperties {
                client_hash: Some(SanitizedString::from_bytes(&certificate.public_key_data())),
                license_hash: self
                    .operator
                    .spec
                    .license
                    .fingerprint
                    .as_deref()
                    .map(SanitizedString::from_base64),
            });

            Ok(self
                .prepare_with_certificate(progress, layer_config, &certificate)
                .await)
        }
        .await;

        match result {
            Ok(api) => api,
            Err(error) => OperatorApi {
                client: previous_client,
                client_cert: MaybeClientCert {
                    cert_result: Err(error),
                },
                operator: operator_crd,
                kube_context,
                machine_id,
                cluster_url,
                login_url,
            },
        }
    }
}

impl OperatorApi<MaybeClientCert> {
    pub fn inspect_cert_error<F: FnOnce(&OperatorApiError)>(&self, f: F) {
        if let Err(e) = &self.client_cert.cert_result {
            f(e);
        }
    }

    pub fn into_certified(self) -> OperatorApiResult<OperatorApi<PreparedClientCert>> {
        let cert = self.client_cert.cert_result?;

        Ok(OperatorApi {
            client: self.client,
            client_cert: PreparedClientCert { cert },
            operator: self.operator,
            kube_context: self.kube_context,
            machine_id: self.machine_id,
            cluster_url: self.cluster_url,
            login_url: self.login_url,
        })
    }
}

impl<C> OperatorApi<C>
where
    C: ClientCertificateState,
{
    /// The client's `startup_retry` from `config`, for a connect's params, when the operator
    /// reads it: only an operator that advertises [`NewOperatorFeature::ConnectParamsInHeader`]
    /// does, and only to such an operator do the params go in a header (see
    /// `make_operator_session`). In an older operator's query string its JSON would fail
    /// the connect behind proxies that refuse percent-encoded JSON in a query.
    fn connect_startup_retry<'config>(
        &self,
        config: &'config LayerConfig,
    ) -> Option<&'config StartupRetryConfig> {
        self.operator
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::ConnectParamsInHeader)
            .then_some(&config.startup_retry)
    }

    /// Returns the kubeconfig context from which this API's client was created.
    ///
    /// In-cluster clients do not have a named kubeconfig context.
    pub fn kube_context(&self) -> Option<&str> {
        self.kube_context.as_deref()
    }

    /// The URL of the operator login this API reaches the operator with, `None` through the
    /// kubeconfig.
    pub fn login_url(&self) -> Option<&str> {
        self.login_url.as_deref()
    }

    /// Whether this API reaches the operator over its public URL with a saved login, where only
    /// the operator's own API group answers and the operator resolves the target itself.
    pub fn through_login(&self) -> bool {
        self.login_url.is_some()
    }

    /// Returns the URL of the API server this API's client talks to, which identifies the
    /// cluster where context names don't.
    pub fn cluster_url(&self) -> &str {
        &self.cluster_url
    }

    pub fn check_license_validity<P>(&self, progress: &P) -> OperatorApiResult<()>
    where
        P: Progress,
    {
        let Some(days_until_expiration) =
            self.operator.spec.license.expire_at.days_until_expiration()
        else {
            let no_license_message = "No valid license found for mirrord for Teams. Visit https://app.metalbear.com to purchase or renew your license";
            progress.warning(no_license_message);
            tracing::warn!(no_license_message);

            return Err(OperatorApiError::NoLicense);
        };

        let expires_soon =
            days_until_expiration <= <DateTime<Utc> as LicenseValidity>::CLOSE_TO_EXPIRATION_DAYS;
        let is_trial = self.operator.spec.license.name.contains("(Trial)");

        if is_trial && expires_soon {
            let expiring_soon = if days_until_expiration > 0 {
                format!(
                    "soon, in {days_until_expiration} day{}",
                    if days_until_expiration > 1 { "s" } else { "" }
                )
            } else {
                "today".to_owned()
            };
            let message = format!("Operator license will expire {expiring_soon}!",);
            progress.warning(&message);
        } else if is_trial {
            let message =
                format!("Operator license is valid for {days_until_expiration} more days.");
            progress.info(&message);
        }

        Ok(())
    }

    /// Returns a reference to the operator resource fetched from the cluster.
    pub fn operator(&self) -> &MirrordOperatorCrd {
        &self.operator
    }

    /// Returns a reference to the [`Client`] used by this instance.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Checks whether this operator serves the sessions-manager routes.
    pub fn check_serverless_sessions_manager_served(&self) -> OperatorApiResult<()> {
        self.operator
            .spec
            .require_feature(NewOperatorFeature::ServerlessSessionsManager)
    }

    /// Create a new CI api key by generating a random key pair, creating a certificate
    /// signing request and sending it to the operator.
    pub async fn create_ci_api_key(&self) -> Result<String, OperatorApiError> {
        self.operator()
            .spec
            .require_feature(NewOperatorFeature::ExtendableUserCredentials)?;

        let credentials = Credentials::init_ci::<MirrordClusterOperatorUserCredential>(
            self.client.clone(),
            &format!(
                "mirrord-ci@{}",
                self.operator.spec.license.organization.as_str()
            ),
        )
        .await
        .map_err(|error| Self::client_cert_error("failed to create credentials for CI", error))?;

        let api_key = CiApiKey::V1(credentials);

        let encoded = api_key.encode_as_url_safe_string().map_err(|error| {
            OperatorApiError::ClientCertError(format!("failed to encode api key: {error}"))
        })?;

        Ok(encoded)
    }

    /// Ask the operator to create a K8s Secret with the given credential values
    /// in the target namespace. The Secret name is derived from `branch_name`, so each
    /// branch gets its own Secret.
    async fn create_credential_secret(
        &self,
        namespace: &str,
        branch_name: &str,
        values: std::collections::HashMap<String, String>,
    ) -> OperatorApiResult<String> {
        use crate::crd::{CreateCredentialSecretRequest, CreateCredentialSecretResponse};

        let request_body = CreateCredentialSecretRequest {
            namespace: namespace.to_owned(),
            branch_id: branch_name.to_owned(),
            values,
        };

        // API-aware proxies decode create requests as Kubernetes objects before forwarding.
        // Keep the payload flat so operators accepting the original request can still read it.
        let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
            "operator.metalbear.co",
            "v1",
            "BranchCredential",
        ));
        let request_body = DynamicObject::new(branch_name, &resource)
            .within(namespace)
            .data(serde_json::to_value(request_body).map_err(|e| {
                OperatorApiError::CredentialSecretCreation(format!("serialize: {e}"))
            })?);

        let response: CreateCredentialSecretResponse = self
            .post_in_namespace(namespace, "branchcredentials", &request_body)
            .await
            .map_err(|e| OperatorApiError::CredentialSecretCreation(e.to_string()))?;

        Ok(response.secret_name)
    }

    /// POSTs `body` to the operator's `resource` in `namespace`, falling back to the
    /// cluster-scoped route on operators that do not serve the namespaced one.
    async fn post_in_namespace<T: DeserializeOwned>(
        &self,
        namespace: &str,
        resource: &str,
        body: &impl Serialize,
    ) -> kube::Result<T> {
        let body = serde_json::to_vec(body).map_err(kube::Error::SerdeError)?;
        let request = |uri: String| {
            http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(body.clone())
                .map_err(kube::Error::HttpError)
        };

        let namespaced = request(format!(
            "/apis/operator.metalbear.co/v1/namespaces/{namespace}/{resource}"
        ))?;

        match self.client.request(namespaced).await {
            Err(kube::Error::Api(status)) if status.code == StatusCode::NOT_FOUND => {
                let cluster = request(format!("/apis/operator.metalbear.co/v1/{resource}"))?;

                self.client.request(cluster).await
            }
            result => result,
        }
    }

    /// Ask the operator to create the Secret holding a preview session's `secret_mounts` file
    /// contents. The operator creates it with its own service account, so the developer running the
    /// CLI does not need permission to create Secrets. `owner_ref` ties the Secret's lifetime to
    /// the already-created `PreviewSession` via garbage collection, and the operator derives the
    /// Secret's name from it, so the name is not passed here.
    pub async fn create_preview_secret_mounts(
        &self,
        namespace: &str,
        owner_ref: OwnerReference,
        values: BTreeMap<String, ByteString>,
    ) -> OperatorApiResult<String> {
        use crate::crd::{CreatePreviewSecretMountsRequest, CreatePreviewSecretMountsResponse};

        let request_body = CreatePreviewSecretMountsRequest {
            namespace: namespace.to_owned(),
            owner_ref,
            values,
        };

        let response: CreatePreviewSecretMountsResponse = self
            .post_in_namespace(namespace, "previewsecretmounts", &request_body)
            .await
            .map_err(|e| OperatorApiError::PreviewSecretMountCreation(e.to_string()))?;

        Ok(response.secret_name)
    }

    /// Opens the code sync websocket of the preview session `name` in `namespace`, through which
    /// the CLI pushes its local tree into the preview pod.
    pub async fn connect_preview_sync(
        &self,
        namespace: &str,
        name: &str,
    ) -> OperatorApiResult<PreviewSyncConnection> {
        let request = Request::builder()
            .uri(format!(
                "/apis/operator.metalbear.co/v1alpha1/namespaces/{namespace}/previews/{name}/sync"
            ))
            .body(vec![])
            .map_err(OperatorApiError::ConnectRequestBuildError)?;

        upgrade::connect_ws(&self.client, request)
            .await
            .map_err(|error| OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::WebsocketConnection,
            })
            .map(PreviewSyncConnection::new)
    }

    /// The client to manage `PreviewSession`s with: through the operator's preview session route
    /// when the operator serves it, which `operator-apiservice.mdc` asks of every CLI request for
    /// mirrord's resources, and straight through the Kubernetes API otherwise.
    ///
    /// Under an SSO login only the operator's API group is reachable, so an operator without the
    /// route is refused there with the error that names the version it lacks.
    pub fn preview_session_client(&self) -> OperatorApiResult<Client> {
        match preview_sessions::session_path(&self.operator.spec, self.through_login())? {
            preview_sessions::SessionPath::OperatorRoute => {
                Ok(preview_sessions::routed_through_operator(&self.client))
            }
            preview_sessions::SessionPath::KubernetesApi => Ok(self.client.clone()),
        }
    }

    /// Opens the wake websocket of the preview session `name` in `namespace`, through which the
    /// operator wakes the preview, reports its state, and keeps it from idling until the
    /// connection closes. Requires [`NewOperatorFeature::PreviewWake`].
    pub async fn connect_preview_wake(
        &self,
        namespace: &str,
        name: &str,
    ) -> OperatorApiResult<PreviewWakeConnection> {
        let request = Request::builder()
            .uri(format!(
                "/apis/operator.metalbear.co/v1alpha1/namespaces/{namespace}/previews/{name}/wake"
            ))
            .body(vec![])
            .map_err(OperatorApiError::ConnectRequestBuildError)?;

        upgrade::connect_ws(&self.client, request)
            .await
            .map_err(|error| OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::WebsocketConnection,
            })
            .map(PreviewWakeConnection::new)
    }

    /// The workload `layer_config` targets and its namespace, as the `splitconfigdbbranches`
    /// route takes them. `None` for a target that isn't one workload (targetless, a label
    /// selector), which has no `MirrordSplitConfig` to look at.
    fn split_config_target(
        &self,
        layer_config: &LayerConfig,
    ) -> Option<(KubeResourceTarget, String)> {
        let mut target = layer_config
            .target
            .path
            .clone()
            .unwrap_or(Target::Targetless);
        if target.container().is_none() {
            target.set_container(String::new());
        }
        let Some(SessionTarget::KubeResource(kube_target)) = SessionTarget::from_config(target)
        else {
            return None;
        };
        let namespace = layer_config
            .target
            .namespace
            .as_deref()
            .unwrap_or(self.client.default_namespace())
            .to_owned();
        Some((kube_target, namespace))
    }

    /// Asks the operator which `MirrordSplitConfig` `dbBranches` entries a `"*"` / ids `request`
    /// stands for, on the workload `layer_config` targets. Nothing is created.
    pub async fn lookup_split_config_db_branches(
        &self,
        layer_config: &LayerConfig,
        request: &SplitConfigRequest,
    ) -> OperatorApiResult<ResolveSplitConfigDbBranchesResponse> {
        self.operator
            .spec
            .require_feature(NewOperatorFeature::DbBranchesFromSplitConfig)?;
        let copy_mode = request.copy_mode().map(|mode| match mode {
            BranchCopyMode::Empty => SplitConfigCopyMode::Empty,
            BranchCopyMode::Schema => SplitConfigCopyMode::Schema,
            BranchCopyMode::All => SplitConfigCopyMode::All,
        });
        if copy_mode.is_some() {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchesSplitConfigCopyMode)?;
        }
        let request = match request.entries() {
            SplitConfigDbBranches::All(_) => SplitConfigDbBranchesRequest::All(AllEntries::All),
            SplitConfigDbBranches::Ids(ids) => SplitConfigDbBranchesRequest::Ids(ids.clone()),
        };
        let Some((target, namespace)) = self.split_config_target(layer_config) else {
            let target = layer_config
                .target
                .path
                .clone()
                .unwrap_or(Target::Targetless);
            return Err(OperatorApiError::UnsupportedTargetConfig(format!(
                "`feature.db_branches` taken from a MirrordSplitConfig needs a single workload \
                 target, got `{target}`; define the branches inline or target the workload"
            )));
        };

        let body = ResolveSplitConfigDbBranchesRequest {
            namespace: namespace.clone(),
            target,
            request: Some(request),
            copy_mode,
        };
        self.post_in_namespace(&namespace, "splitconfigdbbranches", &body)
            .await
            .map_err(|error| match error {
                // The operator's answer says what is wrong with the request (an unknown id, a
                // config conflict) in its own words; it is shown as it is, not inside kube's
                // wrapping of the response.
                kube::Error::Api(response) if response.reason == COPY_MODE_NOT_ALLOWED_REASON => {
                    OperatorApiError::SplitConfigCopyModeNotAllowed(response.message)
                }
                kube::Error::Api(response) => {
                    if let Some(gate) = PaidFeatureGate::from_status(&response) {
                        OperatorApiError::FeatureNotLicensed { gate }
                    } else {
                        OperatorApiError::SplitConfigDbBranches(response.message)
                    }
                }
                error => OperatorApiError::SplitConfigDbBranches(error.to_string()),
            })
    }

    /// For a session that defines its branches inline: the operator's warnings naming the
    /// `MirrordSplitConfig` `dbBranches` the session ignores, since inline entries win over the
    /// workload's. Best effort, as the session needs nothing from the answer: empty when the
    /// operator can't answer or the lookup fails.
    async fn ignored_split_config_warnings(&self, layer_config: &LayerConfig) -> Vec<String> {
        let supported = self
            .operator
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::DbBranchesFromSplitConfig);
        if supported.not() || layer_config.feature.db_branches.is_empty() {
            return Vec::new();
        }
        let Some((target, namespace)) = self.split_config_target(layer_config) else {
            return Vec::new();
        };

        let body = ResolveSplitConfigDbBranchesRequest {
            namespace: namespace.clone(),
            target,
            request: None,
            copy_mode: None,
        };
        match self
            .post_in_namespace::<ResolveSplitConfigDbBranchesResponse>(
                &namespace,
                "splitconfigdbbranches",
                &body,
            )
            .await
        {
            Ok(response) => response.warnings,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not check which MirrordSplitConfig dbBranches the inline \
                     db_branches ignore"
                );
                Vec::new()
            }
        }
    }

    /// Resolves `feature.db_branches: "*"` / `["id", ...]` into inline entries through the
    /// operator (see [`Self::lookup_split_config_db_branches`] and [`apply_resolved_entries`]).
    /// Each entry's branch id is the entry id plus the session key, so services started under one
    /// key share the branches. With inline entries, only prints the operator's warnings about the
    /// `MirrordSplitConfig`s the session ignores.
    ///
    /// Returns the ids of the resolved branches, empty when nothing was resolved.
    async fn resolve_split_config_db_branches<P: Progress>(
        &self,
        layer_config: &mut LayerConfig,
        progress: &P,
    ) -> OperatorApiResult<ResolvedSplitConfigBranches> {
        let Some(request) = layer_config
            .feature
            .db_branches
            .split_config_request()
            .cloned()
        else {
            for warning in self.ignored_split_config_warnings(layer_config).await {
                progress.warning(&warning);
            }
            return Ok(ResolvedSplitConfigBranches::default());
        };

        let response = self
            .lookup_split_config_db_branches(layer_config, &request)
            .await?;
        for warning in &response.warnings {
            progress.warning(warning);
        }

        let target = layer_config
            .target
            .path
            .clone()
            .unwrap_or(Target::Targetless);
        let resolved = entries_with_migrations(&response, layer_config)?;
        let warnings = apply_resolved_entries(
            layer_config,
            &response,
            &resolved,
            MigrationPaths::CurrentDirectory,
        )?;
        if resolved.entries.is_empty() {
            progress.info(&format!(
                "no dbBranches on the MirrordSplitConfigs of `{target}` ({}), continuing without \
                 branch databases",
                if response.split_configs.is_empty() {
                    "none matches the workload".to_owned()
                } else {
                    format!("looked at `{}`", response.split_configs.join("`, `"))
                }
            ));
        } else {
            progress.info(&format!(
                "using {} dbBranches {} from MirrordSplitConfig `{}`",
                resolved.entries.len(),
                if resolved.entries.len() == 1 {
                    "entry"
                } else {
                    "entries"
                },
                response.split_configs.join("`, `"),
            ));
        }
        for warning in warnings {
            progress.warning(&warning);
        }
        Ok(resolved)
    }

    /// Prepare branch databases, and return database resource names.
    ///
    /// 1. List reusable branch databases.
    /// 2. Create new ones if any missing.
    /// 3. Wait for all new databases to be ready.
    ///
    /// `up_service` is the `mirrord up` service this session runs, if any. It is recorded on the
    /// branches the session creates from a `MirrordSplitConfig`, and the branches used are
    /// reported for `mirrord up` (see [`UP_DB_BRANCHES_REPORT_PREFIX`]).
    #[tracing::instrument(level = Level::TRACE, skip_all, err, ret)]
    pub async fn prepare_branch_dbs<P: Progress>(
        &self,
        layer_config: &mut LayerConfig,
        up_service: Option<&str>,
        progress: &P,
    ) -> OperatorApiResult<BranchDbNames> {
        let mut subtask = progress.subtask("preparing branch databases");

        // A `"*"` / ids request becomes inline entries here, before anything below reads them.
        let split_config = self
            .resolve_split_config_db_branches(layer_config, &subtask)
            .await?;

        // Fail fast with a clear message when a configured branch dialect is missing on the
        // operator, whether its license denies it, its Helm value is off or the version predates
        // it. Without this the CLI proceeds blindly: an operator with no branching serves no
        // branch CRD at all, so the create returns a bare `404 page not found`; an operator missing
        // just this dialect creates a CRD nothing reconciles, so the CLI times out waiting for
        // readiness. We only check the dialects whose feature has been advertised since it was
        // introduced (see `required_branching_feature`); the rest rely on the operator marking the
        // branch `Failed`.
        for branch_config in layer_config.feature.db_branches.iter() {
            if let Some(feature) = required_branching_feature(branch_config) {
                self.operator.spec.require_feature(feature)?;
            }
        }

        // Under a login the branches the operator provisions are created and watched through its
        // `branchdatabases` route (see `login_routes`), which older operators do not serve: their
        // URL answers a bare 404 for the stored kind, so name the missing feature instead. A
        // session whose branches are all local (local Redis) or that resolved to none needs no
        // route.
        if self.through_login()
            && layer_config
                .feature
                .db_branches
                .any_provisioned_by_operator()
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchRoutes)?;
        }

        let target = layer_config
            .target
            .path
            .clone()
            .unwrap_or(Target::Targetless);
        let target_namespace = layer_config
            .target
            .namespace
            .as_deref()
            .unwrap_or(self.client.default_namespace());

        // Checked here too, so a targetless `mirrord exec` is refused as early as a preview is.
        if matches!(target, Target::Targetless) {
            check_targetless_db_branches(&self.operator.spec, &layer_config.feature.db_branches)?;
        }

        // Management-only operators set operator_namespace so the sync controller can
        // pick up CRDs and forward them to the default cluster. When the user forces
        // single-cluster mode we skip that redirect and put CRDs straight into the
        // target namespace where the local branching controller will handle them.
        let use_operator_namespace = layer_config.multi_cluster != Some(false);
        let (api_namespace, target_ns_annotation) = match self
            .operator
            .spec
            .operator_namespace
            .as_deref()
            .filter(|_| use_operator_namespace)
        {
            Some(op_ns) => (op_ns, Some(target_namespace.to_owned())),
            None => (target_namespace, None),
        };

        let timeout_secs = layer_config
            .feature
            .db_branches
            .iter()
            .filter_map(|branch_config| Some(branch_config.base()?.creation_timeout_secs))
            .max()
            .unwrap_or(default_creation_timeout_secs());
        let timeout = std::time::Duration::from_secs(timeout_secs);

        // A custom image on a built-in engine must fail fast too: an older operator's CRD schema
        // doesn't have the `image` field, so the API server would prune it and the branch would
        // silently run the default image instead of the requested one. This is orthogonal to the
        // per-dialect gate above (it keys on the `image` field, not the engine). Generic branches
        // are exempt - their image lives in `genericOptions`, already covered by the dialect gate.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(|branch_config| {
                !matches!(branch_config, DatabaseBranchConfig::Generic(_))
                    && branch_config.pod().is_some_and(|pod| pod.image.is_some())
            })
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchCustomImage)?;
        }

        // Same fail-fast for `profile`: an older operator's CRD schema doesn't have the field,
        // so the API server would prune it and the branch would silently run the operator's
        // default branch config instead of the requested profile.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(|branch_config| {
                branch_config
                    .base()
                    .is_some_and(|base| base.profile.is_some())
            })
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchProfiles)?;
        }

        // Same fail-fast for MySQL and MariaDB `exclude_tables`: an older operator's CRD schema
        // prunes `excludeTables`, and the copy would then fail on the very tables the user
        // excluded when another service drops them mid-dump.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(|branch_config| !branch_config.exclude_tables().is_empty())
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::MysqlBranchExcludeTables)?;
        }

        // Same fail-fast for `namespace`: an older operator's CRD schema prunes
        // `dedicatedNamespaceKey`, so the branch would silently run in the target's namespace.
        let dedicated_namespace = layer_config
            .feature
            .db_branches
            .iter()
            .any(|branch_config| branch_config.base().is_some_and(|base| base.namespace));
        if dedicated_namespace {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchDedicatedNamespace)?;

            if !layer_config.key.is_provided() {
                subtask.warning(
                    "`feature.db_branches[].namespace` is set without a `key`, so this run's \
                     branches get a namespace of their own that the next run will not \
                     reuse; set `key` to keep one namespace per key",
                );
            }
        }

        // Same fail-fast for a generic branch's copy Job: an older operator's CRD schema would
        // prune `genericOptions.copy` and silently run the branch empty.
        if layer_config.feature.db_branches.iter().any(|branch_config| {
            matches!(
                branch_config,
                mirrord_config::feature::database_branches::DatabaseBranchConfig::Generic(generic)
                    if generic.copy.is_some()
            )
        }) {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::GenericDbCopy)?;
        }

        // A generic branch relying on the profile for image/port must fail fast too, but for
        // the opposite reason: on older operators those CRD fields are *required*, so the API
        // server would reject the CR outright and the user would get a confusing kube error.
        if layer_config.feature.db_branches.iter().any(|branch_config| {
            matches!(
                branch_config,
                mirrord_config::feature::database_branches::DatabaseBranchConfig::Generic(generic)
                    if generic.pod.image.is_none() || generic.port.is_none()
            )
        }) {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::GenericBranchProfileDefaults)?;
        }

        // Same fail-fast for pg `query_params` and the pg `sslmode` connection param: an older
        // operator's CRD schema prunes `queryParams` (the override silently never applies), and
        // its validation rejects a pg `sslmode` extra, failing the branch after creation instead
        // of before.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(|branch_config| match branch_config {
                mirrord_config::feature::database_branches::DatabaseBranchConfig::Pg(pg_config) => {
                    !pg_config.query_params.is_empty()
                        || matches!(
                            &pg_config.database.connection,
                            mirrord_config::feature::database_branches::ConnectionSource::Params(
                                params_config,
                            ) if params_config.params.extra.contains_key("sslmode")
                        )
                }
                _ => false,
            })
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::PgBranchQueryParams)?;
        }

        // Same fail-fast for pg `additional_databases`: an older operator's CRD schema prunes the
        // field, so the branch would come up with only its own database while the app's other
        // connections keep pointing at the source.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(|branch_config| !branch_config.pg_additional_databases().is_empty())
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::PgBranchAdditionalDatabases)?;
        }

        // A `configmap` connection param source needs an operator that resolves it: the branch
        // CRD schema lets the source kind through, and an older operator then fails to
        // deserialize the branch and never reconciles it, which would surface only as a
        // creation timeout.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(DatabaseBranchConfig::uses_config_map_source)
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchConfigMapSource)?;
        }

        // `value_selector` / `value_pattern` on a secret manager source need an operator that
        // applies them: an older one drops them and copies with the whole secret as the value.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(DatabaseBranchConfig::uses_secret_manager_extractor)
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchSecretManagerExtract)?;
        }

        // A Redis Cluster branch needs an operator that knows the `cluster` option: an older
        // one prunes it from the CRD and brings up a standalone server, and the app's cluster
        // client then fails on connect with no hint that the branch is the reason.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(DatabaseBranchConfig::uses_redis_cluster)
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::RedisClusterBranching)?;
        }

        // An `aws_ssm_parameter` source needs an operator that knows the source kind: an
        // older one fails to deserialize the branch and never reconciles it.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(DatabaseBranchConfig::uses_ssm_parameter_source)
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchSsmParameter)?;
        }

        // A `url` connection param needs an operator that layers the other params over it: an
        // older operator ignores the param and builds the source connection from whatever else
        // is declared, silently branching the wrong database.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(DatabaseBranchConfig::uses_url_param)
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::DbBranchUrlParam)?;
        }

        // The `liquibase` flavor is new to the branch CRD's migration schema; an older
        // operator's schema rejects the value outright, which surfaces as a bare API validation
        // error rather than a missing capability.
        if layer_config
            .feature
            .db_branches
            .iter()
            .any(DatabaseBranchConfig::uses_liquibase_migrations)
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::LiquibaseMigrations)?;
        }

        if layer_config
            .feature
            .db_branches
            .iter()
            .any(DatabaseBranchConfig::uploads_container_migrations)
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::ContainerMigrationsUpload)?;
        }

        let use_unified_crd = self
            .operator
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::UnifiedBranchDbCrd);

        if use_unified_crd {
            let mut db_branches = layer_config.feature.db_branches.clone();
            let UnifiedDatabaseBranchParams {
                branches: mut create_params,
            } = UnifiedDatabaseBranchParams::new(
                &mut db_branches,
                &target,
                target_namespace,
                layer_config.key.as_str(),
                &split_config.branch_ids,
                &subtask,
            )?;

            // For each branch that had literal `value` fields in its config,
            // create a K8s Secret and replace the CRD connection entries with
            // Secret references. Values were already extracted from the config
            // inside `new()` before CRD conversion.
            for (branch_name, params) in create_params.iter_mut() {
                if params.literal_values.is_empty() {
                    continue;
                }
                let secret_name = self
                    .create_credential_secret(
                        target_namespace,
                        branch_name,
                        params.literal_values.clone(),
                    )
                    .await?;
                database_branches::replace_spec_values_with_secret_refs(
                    &mut params.spec,
                    &secret_name,
                    &params.literal_values,
                );
            }

            if let Some(ref ns) = target_ns_annotation {
                for params in create_params.values_mut() {
                    params
                        .annotations
                        .insert(TARGET_NAMESPACE_ANNOTATION.to_owned(), ns.clone());
                }
            }

            // Branches resolved from a MirrordSplitConfig are shared by every service started
            // under the key, so they carry the key as a label (the sessions find each other's
            // branches through it) and their requested spec is kept for the attach check. The
            // key is any string the user typed, so the label holds its hash.
            let split_config_specs: HashMap<String, BranchDatabaseSpec> = create_params
                .iter()
                .filter(|(_, params)| split_config.branch_ids.contains(&params.spec.id))
                .map(|(name, params)| (name.clone(), params.spec.clone()))
                .collect();
            for (name, params) in create_params.iter_mut() {
                if split_config_specs.contains_key(name) {
                    params.labels.insert(
                        MIRRORD_SESSION_KEY_LABEL.to_owned(),
                        EnvKey::to_hashed_label_value(layer_config.key.as_str()),
                    );
                    if let Some(service) = up_service {
                        params
                            .annotations
                            .insert(UP_SERVICE_ANNOTATION.to_owned(), service.to_owned());
                    }
                }
            }

            // Single-cluster session on a multi-cluster Primary: mark the CRD so the
            // sync controller ignores it and the local branching controller picks it up.
            if layer_config.multi_cluster == Some(false) {
                for params in create_params.values_mut() {
                    params.labels.insert(
                        crate::types::MULTI_CLUSTER_SKIP_SYNC_LABEL.to_owned(),
                        "true".to_owned(),
                    );
                }
            }

            let branch_api: Api<BranchDatabase> =
                Api::namespaced(self.client.clone(), api_namespace);

            let existing = list_existing_branches(&branch_api, &create_params, &subtask).await?;

            // A failed branch still holds the resource name a fresh one would take, so creating
            // over it only collides and inherits the failure. Report it with the way out.
            if let Some(branch) = existing.failed.values().next() {
                let name = branch.meta().name.clone().unwrap_or_default();
                let id = &branch.spec.id;
                let reason = branch
                    .status
                    .as_ref()
                    .and_then(|status| status.error.clone())
                    .unwrap_or_else(|| "no failure reason recorded".to_owned());
                return Err(OperatorApiError::BranchCreationFailed {
                    operation: OperatorOperation::DbBranching,
                    message: format!(
                        "branch database `{name}` (id `{id}`) failed earlier: {reason}. {}",
                        destroy_branch_hint(Some(api_namespace), &name)
                    ),
                });
            }

            // Attaching to a branch another service created under the key: only its copy mode is
            // checked against this service's entry (see `check_attach_copy_mode`).
            for (name, branch) in existing.ready.iter().chain(existing.pending.iter()) {
                if let Some(requested) = split_config_specs.get(name) {
                    check_attach_copy_mode(branch, requested)?;
                }
            }

            // Where a branch runs, and for Redis whether it runs as a cluster node, is fixed when
            // it is created, so a session reusing it must ask for the same (see
            // `check_attach_namespace` and `check_attach_redis_cluster`).
            let requested_specs: HashMap<String, BranchDatabaseSpec> = create_params
                .iter()
                .map(|(name, params)| (name.clone(), params.spec.clone()))
                .collect();
            for (name, branch) in existing.ready.iter().chain(existing.pending.iter()) {
                if let Some(requested) = requested_specs.get(name) {
                    database_branches::check_attach_namespace(
                        branch,
                        requested.dedicated_namespace_key.as_deref(),
                        api_namespace,
                        &subtask,
                    )?;
                    database_branches::check_attach_redis_cluster(
                        branch,
                        requested,
                        api_namespace,
                    )?;
                    if let Some(warning) = database_branches::exclude_tables_mismatch_warning(
                        branch,
                        requested,
                        api_namespace,
                    ) {
                        subtask.warning(&warning);
                    }
                }
            }

            // Capture the migrations this session wants per branch before `create_params` is
            // consumed. They're re-applied to every branch below (a no-op for freshly-created ones,
            // whose archive is already on the spec).
            let desired_migrations: std::collections::HashMap<_, _> = create_params
                .iter()
                .filter_map(|(name, params)| {
                    params
                        .spec
                        .migrations
                        .clone()
                        .map(|spec| (name.clone(), spec))
                })
                .collect();

            // The connection mapping this session's config declares per branch, kept so reused
            // branches can carry it to the operator (see `reused_branch_connection_sources`).
            let requested_connection_sources: std::collections::HashMap<_, _> = create_params
                .iter()
                .map(|(id, params)| (id.clone(), params.spec.connection_source.clone()))
                .collect();

            create_params.retain(|name, _| {
                !existing.ready.contains_key(name) && !existing.pending.contains_key(name)
            });

            let waited_branches =
                wait_for_pending_branches(&branch_api, &existing.pending, timeout, &subtask)
                    .await?;

            let CreatedBranches {
                created: created_branches,
                reused: conflict_reused_branches,
            } = create_branches(&branch_api, create_params, timeout, &subtask).await?;

            // Two services asking for the same shared branch at once end up on one branch: the
            // loser of the create race attaches, under the same copy-mode rule as a later join.
            for (name, branch) in &conflict_reused_branches {
                if let Some(requested) = split_config_specs.get(name) {
                    check_attach_copy_mode(branch, requested)?;
                }
                if let Some(requested) = requested_specs.get(name) {
                    database_branches::check_attach_namespace(
                        branch,
                        requested.dedicated_namespace_key.as_deref(),
                        api_namespace,
                        &subtask,
                    )?;
                    database_branches::check_attach_redis_cluster(
                        branch,
                        requested,
                        api_namespace,
                    )?;
                    if let Some(warning) = database_branches::exclude_tables_mismatch_warning(
                        branch,
                        requested,
                        api_namespace,
                    ) {
                        subtask.warning(&warning);
                    }
                }
            }

            // A reused branch that already has migrations, joined by a session that specified none,
            // silently inherits whatever schema the branch's runs left. Flag it on every reuse
            // path so the mismatch is visible.
            for (name, branch) in existing
                .ready
                .iter()
                .chain(waited_branches.iter())
                .chain(conflict_reused_branches.iter())
            {
                if desired_migrations.contains_key(name) {
                    continue;
                }
                if let Some(warning) = database_branches::inherited_migrations_warning(name, branch)
                {
                    subtask.warning(&warning);
                }
            }

            // Bring each branch's migrations up to what this session asked for. Reused branches
            // re-run the tool (which no-ops, applies the delta, or fails on a conflict); an
            // unchanged archive is a no-op patch and returns at once.
            for (name, branch) in existing
                .ready
                .iter()
                .chain(waited_branches.iter())
                .chain(created_branches.iter())
                .chain(conflict_reused_branches.iter())
            {
                if let Some(migrations) = desired_migrations.get(name) {
                    ensure_branch_migrations(&branch_api, branch, migrations, timeout, &subtask)
                        .await?;
                }
            }

            // One line per branch, whichever path produced it, so the session always shows
            // which branch databases it runs against and whether they are shared.
            let origins = existing
                .ready
                .values()
                .map(|branch| (branch, "reused"))
                .chain(
                    waited_branches
                        .values()
                        .map(|branch| (branch, "reused once it finished initializing")),
                )
                .chain(
                    created_branches
                        .values()
                        .map(|branch| (branch, "created by this session")),
                )
                .chain(
                    conflict_reused_branches
                        .values()
                        .map(|branch| (branch, "created by another session meanwhile, reused")),
                );
            let mut up_report = Vec::new();
            for (branch, origin) in origins {
                let name = branch.name_any();
                let created = created_branches.contains_key(&name);
                // A branch resolved from a `MirrordSplitConfig` is shared by the sessions under
                // the key, so its line names the database and, under `mirrord up`, the service
                // that created it.
                if split_config_specs.contains_key(&name) {
                    let dialect = branch
                        .spec
                        .dialect()
                        .map(|dialect| DatabaseDialect::from(dialect).to_string())
                        .unwrap_or_default();
                    if created {
                        subtask.info(&format!("new {dialect} branch database ready ({name})"));
                    } else {
                        let creator = branch
                            .annotations()
                            .get(UP_SERVICE_ANNOTATION)
                            .filter(|creator| Some(creator.as_str()) != up_service);
                        subtask.info(&match creator {
                            Some(creator) => format!(
                                "reusing {dialect} branch database ({name}, shared with {creator})"
                            ),
                            None => format!("reusing {dialect} branch database ({name})"),
                        });
                    }
                } else {
                    subtask.info(&format!(
                        "using branch database {name} for id {}: {origin}",
                        branch.spec.id
                    ));
                }
                relay_source_compatibility_warnings(branch, &subtask);
                up_report.push(UpSessionDbBranch {
                    name,
                    created,
                    cluster: self.cluster_url().to_owned(),
                });
            }
            if up_service.is_some() {
                // `mirrord up` reads this line off the session's stdout, so it is printed as is,
                // past the progress tracker: `json` mode drops `print`, and `mirrord up` may ask
                // its sessions for `json`.
                println!(
                    "{UP_DB_BRANCHES_REPORT_PREFIX}{}",
                    serde_json::to_string(&up_report)
                        .expect("a branch report always serializes to JSON")
                );
            }

            // Two shared branches under this key copied from one database are usually one
            // entry that was meant to be shared. The operator records each branch's source once
            // it resolves it, so the check reads the branches back instead of the local copies,
            // whose status predates the pod.
            if split_config_specs.is_empty().not() {
                let siblings = branch_api
                    .list(&ListParams::default().labels(&format!(
                        "{MIRRORD_SESSION_KEY_LABEL}={},{}",
                        EnvKey::to_hashed_label_value(layer_config.key.as_str()),
                        ownership_label_selector(),
                    )))
                    .await
                    .map_err(|error| OperatorApiError::KubeError {
                        error,
                        operation: OperatorOperation::DbBranching,
                    })?
                    .items;
                let our_names: HashSet<String> = split_config_specs.keys().cloned().collect();
                let ours = siblings
                    .iter()
                    .filter(|branch| our_names.contains(&branch.name_any()));
                for warning in same_source_warnings(ours, &siblings) {
                    subtask.warning(&warning);
                }
            }

            subtask.success(None);

            let mut names = BranchDbNames {
                connection_sources: reused_branch_connection_sources(
                    &requested_connection_sources,
                    existing
                        .ready
                        .iter()
                        .chain(waited_branches.iter())
                        .chain(conflict_reused_branches.iter()),
                ),
                ..Default::default()
            };
            for branch in existing
                .ready
                .values()
                .chain(waited_branches.values())
                .chain(created_branches.values())
                .chain(conflict_reused_branches.values())
            {
                let name = branch
                    .meta()
                    .name
                    .clone()
                    .ok_or(KubeApiError::missing_field(branch, ".metadata.name"))?;

                let Some(dialect) = branch.spec.configured_dialects().next() else {
                    continue;
                };
                match dialect {
                    DialectConfig::Postgres(_) => names.pg.push(name),
                    DialectConfig::Mysql(_) => names.mysql.push(name),
                    DialectConfig::Mariadb(_) => names.mariadb.push(name),
                    DialectConfig::Dynamodb(_) => names.dynamodb.push(name),
                    DialectConfig::Mongodb(_) => names.mongodb.push(name),
                    DialectConfig::Mssql(_) => names.mssql.push(name),
                    DialectConfig::Redis(_) => names.redis.push(name),
                    DialectConfig::Spanner(_) => names.spanner.push(name),
                    DialectConfig::Clickhouse(_) => names.clickhouse.push(name),
                    DialectConfig::Cockroachdb(_) => names.cockroachdb.push(name),
                    DialectConfig::S3(_) => names.s3.push(name),
                    DialectConfig::Turbopuffer(_) => names.turbopuffer.push(name),
                    DialectConfig::Generic(_) => names.generic.push(name),
                }
            }
            Ok(names)
        } else {
            let DatabaseBranchParams {
                mongodb: mut create_mongodb_params,
                mysql: mut create_mysql_params,
                pg: mut create_pg_params,
            } = DatabaseBranchParams::new(&layer_config.feature.db_branches, &target);

            if let Some(ref ns) = target_ns_annotation {
                for params in create_pg_params.values_mut() {
                    params
                        .annotations
                        .insert(TARGET_NAMESPACE_ANNOTATION.to_owned(), ns.clone());
                }
                for params in create_mysql_params.values_mut() {
                    params
                        .annotations
                        .insert(TARGET_NAMESPACE_ANNOTATION.to_owned(), ns.clone());
                }
                for params in create_mongodb_params.values_mut() {
                    params
                        .annotations
                        .insert(TARGET_NAMESPACE_ANNOTATION.to_owned(), ns.clone());
                }
            }

            let pg_api: Api<PgBranchDatabase> = Api::namespaced(self.client.clone(), api_namespace);
            let mysql_api: Api<MysqlBranchDatabase> =
                Api::namespaced(self.client.clone(), api_namespace);
            let mongodb_api: Api<MongodbBranchDatabase> =
                Api::namespaced(self.client.clone(), api_namespace);

            let reusable_pg =
                list_reusable_pg_branches(&pg_api, &create_pg_params, &subtask).await?;
            create_pg_params.retain(|id, _| !reusable_pg.contains_key(id));
            let created_pg =
                create_pg_branches(&pg_api, create_pg_params, timeout, &subtask).await?;

            let reusable_mysql =
                list_reusable_mysql_branches(&mysql_api, &create_mysql_params, &subtask).await?;
            create_mysql_params.retain(|id, _| !reusable_mysql.contains_key(id));
            let created_mysql =
                create_mysql_branches(&mysql_api, create_mysql_params, timeout, &subtask).await?;

            let reusable_mongodb =
                list_reusable_mongodb_branches(&mongodb_api, &create_mongodb_params, &subtask)
                    .await?;
            create_mongodb_params.retain(|id, _| !reusable_mongodb.contains_key(id));
            let created_mongodb =
                create_mongodb_branches(&mongodb_api, create_mongodb_params, timeout, &subtask)
                    .await?;

            subtask.success(None);

            let pg_names = reusable_pg
                .values()
                .chain(created_pg.values())
                .map(|b| {
                    b.meta()
                        .name
                        .clone()
                        .ok_or(KubeApiError::missing_field(b, ".metadata.name"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mysql_names = reusable_mysql
                .values()
                .chain(created_mysql.values())
                .map(|b| {
                    b.meta()
                        .name
                        .clone()
                        .ok_or(KubeApiError::missing_field(b, ".metadata.name"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mongodb_names = reusable_mongodb
                .values()
                .chain(created_mongodb.values())
                .map(|b| {
                    b.meta()
                        .name
                        .clone()
                        .ok_or(KubeApiError::missing_field(b, ".metadata.name"))
                })
                .collect::<Result<Vec<_>, _>>()?;

            Ok(BranchDbNames {
                pg: pg_names,
                mysql: mysql_names,
                mariadb: Vec::new(),
                mongodb: mongodb_names,
                mssql: Vec::new(),
                redis: Vec::new(),
                dynamodb: Vec::new(),
                spanner: Vec::new(),
                clickhouse: Vec::new(),
                cockroachdb: Vec::new(),
                generic: Vec::new(),
                s3: Vec::new(),
                turbopuffer: Vec::new(),
                connection_sources: BTreeMap::new(),
            })
        }
    }

    /// Creates a base [`Config`] for creating kube [`Client`]s, and says which credentials it
    /// carries. This is the one place that decides how the operator is reached: through the
    /// operator login `mirrord login --url` selected, as a bearer token on the operator's URL, or
    /// else through the kubeconfig. The kubeconfig is not read while a login is selected.
    ///
    /// Adds extra headers that we send to the operator with each request:
    /// 1. [`MIRRORD_CLI_VERSION_HEADER`]
    /// 2. [`CLIENT_NAME_HEADER`]
    /// 3. [`CLIENT_HOSTNAME_HEADER`]
    /// 4. Configured baggage, when present.
    ///
    /// Every client built from it adds its own [`LayerConfig::startup_retry`] layer, so kube's
    /// default retry is turned off: nested under ours, its 15 retries turn a 503 from an
    /// unavailable operator into minutes of silent waiting.
    pub async fn base_client_config(
        layer_config: &LayerConfig,
    ) -> OperatorApiResult<(Config, OperatorAccess)> {
        let login = active_operator_login().await?;
        Self::client_config_with(layer_config, login).await
    }

    /// [`Self::base_client_config`] with the login decided by the caller: the selected one for a
    /// new run, the session's own for a reconnect ([`Self::session_client`]). `None` is the
    /// kubeconfig.
    async fn client_config_with(
        layer_config: &LayerConfig,
        login: Option<OperatorLogin>,
    ) -> OperatorApiResult<(Config, OperatorAccess)> {
        let (mut client_config, access) = match login {
            Some(login) => (
                Self::login_client_config(layer_config, &login)?,
                OperatorAccess::Login(login),
            ),
            None => {
                let (config, context) = create_kube_config_with_context(
                    layer_config.accept_invalid_certificates,
                    layer_config.kubeconfig.clone(),
                    layer_config.kube_context.clone(),
                )
                .await
                .map_err(OperatorApiError::CreateKubeClient)?;
                (config, OperatorAccess::Kubeconfig { context })
            }
        };
        client_config.default_retry = false;

        add_baggage_header(&mut client_config, layer_config.baggage.as_deref())?;

        client_config.headers.push((
            HeaderName::from_static(MIRRORD_CLI_VERSION_HEADER),
            HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
        ));

        let UserIdentity { name, hostname } = UserIdentity::load();

        let headers = [
            (CLIENT_NAME_HEADER, name),
            (CLIENT_HOSTNAME_HEADER, hostname),
        ];
        for (name, raw_value) in headers {
            // Replace non-ascii (not supported in headers) chars and trim.
            let cleaned = raw_value
                .replace(|c: char| !c.is_ascii(), "")
                .trim()
                .to_owned();
            let value = HeaderValue::from_str(&cleaned);
            match value {
                Ok(value) => client_config
                    .headers
                    .push((HeaderName::from_static(name), value)),
                Err(error) => {
                    tracing::debug!(%error, %name, raw_value = raw_value, cleaned, "Invalid header value");
                }
            }
        }

        Ok((client_config, access))
    }

    /// The client configuration of a run under `login`: the operator's URL with the login token,
    /// honoring `accept_invalid_certificates` the way the kubeconfig path does. Pure, so the test
    /// below proves the kubeconfig named by `layer_config` is never opened.
    fn login_client_config(
        layer_config: &LayerConfig,
        login: &OperatorLogin,
    ) -> Result<Config, OperatorAccessError> {
        let mut config = login
            .kube_config()
            .map_err(|error| OperatorAccessError::InvalidUrl {
                url: login.url.clone(),
                error,
            })?;
        if let Some(accept_invalid_certificates) = layer_config.accept_invalid_certificates {
            config.accept_invalid_certs = accept_invalid_certificates;
        }
        Ok(config)
    }

    /// Refuses a `split_queues` entry with no filter of its own when the operator cannot take the
    /// filter from the queue's `MirrordSplitConfig` entry. Such an operator rejects the entry with
    /// a generic error, so this names the missing feature instead. Multi-cluster sessions run it
    /// against the primary, which reads the request before any workload cluster sees it.
    fn check_split_config_filters_support(
        &self,
        layer_config: &LayerConfig,
    ) -> OperatorApiResult<()> {
        if layer_config
            .feature
            .split_queues
            .uses_split_config_filters()
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::SplitConfigQueueFilters)?;
        }

        Ok(())
    }

    /// Refuses `share` when the operator can't serve a share link, with an upgrade error instead of
    /// a session whose share link nothing creates. Multi-cluster sessions run it against the
    /// primary, which refuses a shared session itself once it supports share links.
    ///
    /// A session that doesn't steal also needs share links through the operator
    /// ([`NewOperatorFeature::LocalShareViaOperator`]). Otherwise its link would serve the
    /// target's responses.
    fn check_share_support(&self, layer_config: &LayerConfig) -> OperatorApiResult<()> {
        if layer_config.share.not() {
            return Ok(());
        }

        self.operator
            .spec
            .require_feature(NewOperatorFeature::LocalShare)?;

        if layer_config.feature.network.incoming.is_steal().not() {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::LocalShareViaOperator)?;
        }

        Ok(())
    }

    /// Check the operator supports all the operator features required by the user's configuration.
    pub fn check_feature_support(
        &self,
        layer_config: &LayerConfig,
        auto_queue_splitting: bool,
    ) -> OperatorApiResult<()> {
        self.check_share_support(layer_config)?;
        if matches!(layer_config.target.path, Some(Target::Label(_))) {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::LabelTargeting)?;
        }

        if layer_config.feature.copy_target.enabled {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::CopyTarget)?
        }

        if layer_config
            .feature
            .copy_target
            .exclude_containers
            .is_empty()
            .not()
            || layer_config
                .feature
                .copy_target
                .exclude_init_containers
                .is_empty()
                .not()
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::CopyTargetExcludeContainers)?
        }

        if layer_config.feature.kafka_branch {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::KafkaBranching)?;
        }

        // Checked before the auto-splitting early return: the splits `mirrord up` generates
        // always carry a jq filter, so a filterless entry can only come from the user's
        // `config_patch`, and an old operator must not be asked to run it.
        self.check_split_config_filters_support(layer_config)?;

        let split_queues = &layer_config.feature.split_queues;

        if auto_queue_splitting {
            return Ok(());
        }

        // Brokers added after the first ones were born with jq, so only the early ones gate jq
        // separately.
        const JQ_FEATURES: [(QueueKind, NewOperatorFeature); 3] = [
            (
                QueueKind::Sqs,
                NewOperatorFeature::SqsQueueSplittingWithJqFilter,
            ),
            (
                QueueKind::Kafka,
                NewOperatorFeature::KafkaQueueSplittingWithJqFilter,
            ),
            (
                QueueKind::Rmq,
                NewOperatorFeature::RmqQueueSplittingWithJqFilter,
            ),
        ];

        for kind in split_queues.kinds() {
            // Azure Service Bus shipped without a feature of its own, so older operators that
            // split it don't advertise one, and it has no gate.
            if kind == QueueKind::AzureServiceBus {
                continue;
            }
            if let Some(feature) = NewOperatorFeature::queue_splitting(kind) {
                self.operator.spec.require_feature(feature)?;
            }
        }
        for (kind, feature) in JQ_FEATURES {
            if split_queues
                .of_kind(kind)
                .any(|split| split.jq_filter.is_some())
            {
                self.operator.spec.require_feature(feature)?;
            }
        }
        if split_queues
            .of_kind(QueueKind::Kafka)
            .any(|split| split.payload_protobuf.is_some())
        {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::KafkaQueueSplittingWithProtobufDecoding)?;
        }
        if split_queues.uses_composed_filters() {
            self.operator
                .spec
                .require_feature(NewOperatorFeature::QueueSplittingWithComposedFilters)?;
        }

        Ok(())
    }

    /// Retrieves client [`Certificate`] from local credential store or requests one from the
    /// operator.
    #[tracing::instrument(level = Level::TRACE, err)]
    async fn get_client_certificate(&self) -> Result<Certificate, OperatorApiError> {
        let Some(fingerprint) = self.operator.spec.license.fingerprint.clone() else {
            return Err(OperatorApiError::ClientCertError(
                "license fingerprint is missing from the mirrord operator resource".to_owned(),
            ));
        };

        let subscription_id = self.operator.spec.license.subscription_id.clone();

        let mut credential_store = CredentialStoreSync::open().await.map_err(|error| {
            OperatorApiError::ClientCertError(format!(
                "failed to access local credential store: {error}"
            ))
        })?;

        credential_store
            .get_client_certificate::<MirrordOperatorCrd, MirrordClusterOperatorUserCredential>(
                &self.client,
                fingerprint,
                subscription_id,
                self.operator()
                    .spec
                    .supported_features()
                    .contains(&NewOperatorFeature::ExtendableUserCredentials),
            )
            .await
            .map_err(|error| Self::client_cert_error("failed to get client certificate", error))
    }

    /// Converts a [`CredentialStoreError`] encountered while preparing the client certificate
    /// into an [`OperatorApiError`], with some additional context.
    fn client_cert_error(context: &str, error: CredentialStoreError) -> OperatorApiError {
        match error {
            CredentialStoreError::Kube(error) => OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::PreparingClientCertificate,
            },
            error => OperatorApiError::ClientCertError(format!("{context}: {error}")),
        }
    }

    /// Transforms the given client [`Certificate`] into a [`HeaderValue`].
    fn make_client_cert_header(certificate: &Certificate) -> Result<HeaderValue, OperatorApiError> {
        let as_der = certificate.encode_der().map_err(|error| {
            OperatorApiError::ClientCertError(format!(
                "failed to encode client certificate: {error}"
            ))
        })?;
        let as_base64 = general_purpose::STANDARD.encode(as_der);
        HeaderValue::try_from(as_base64)
            .map_err(|error| OperatorApiError::ClientCertError(error.to_string()))
    }
}

/// The operator feature a configured branch dialect needs, or `None` when there's nothing safe to
/// check up front.
///
/// A disabled dialect gives no error on its own -- the branch CRD is created but never reconciled
/// (or the whole branch CRD isn't served) -- so we'd like to reject early. But "feature absent from
/// `supported_features`" is ambiguous: it can mean "disabled" or "operator too old to advertise
/// it". Only PostgreSQL, MySQL and MongoDB have been advertised since they were introduced, so for
/// those absence reliably means disabled. The other dialects started advertising more recently, so
/// pre-checking them would falsely reject dialects that actually work on operators already in the
/// field; those instead rely on the operator marking the branch `Failed` (see the branch database
/// controller's dispatch).
pub fn required_branching_feature(config: &DatabaseBranchConfig) -> Option<NewOperatorFeature> {
    match config {
        DatabaseBranchConfig::Pg(_) => Some(NewOperatorFeature::PgBranching),
        DatabaseBranchConfig::Mysql(_) => Some(NewOperatorFeature::MySqlBranching),
        DatabaseBranchConfig::Mongodb(_) => Some(NewOperatorFeature::MongodbBranching),
        DatabaseBranchConfig::Generic(_) => Some(NewOperatorFeature::GenericDbBranching),
        DatabaseBranchConfig::Mariadb(_) => Some(NewOperatorFeature::MariaDbBranching),
        DatabaseBranchConfig::Cockroachdb(_) => Some(NewOperatorFeature::CockroachdbBranching),
        DatabaseBranchConfig::S3(_) => Some(NewOperatorFeature::S3Branching),
        DatabaseBranchConfig::Turbopuffer(_) => Some(NewOperatorFeature::TurbopufferBranching),
        DatabaseBranchConfig::Mssql(_)
        | DatabaseBranchConfig::Dynamodb(_)
        | DatabaseBranchConfig::Spanner(_)
        | DatabaseBranchConfig::Clickhouse(_)
        | DatabaseBranchConfig::Redis(_) => None,
    }
}

/// Why a session started with `share` can't target a Job or a CronJob: mirrord would copy the
/// target, and the operator doesn't share a copied target.
const SHARE_JOB_TARGET_ERROR: &str = "Share links don't support Job or CronJob targets yet, because mirrord runs those targets in a copy of their pod (copy_target).";

/// Why a session started with `share` can't target a Deployment that should have pods but has
/// none available: mirrord would copy the target, and the operator doesn't share a copied target.
/// The deployment is assumed to be in a bad state only for a while, so a retry can work.
const SHARE_EMPTY_DEPLOYMENT_ERROR: &str = "The target deployment has no available pod, so mirrord would run the session in a copy of the target (copy_target), and share links aren't supported with copy_target yet. Retry once a pod of the deployment is ready.";

/// Why a session started with `share` can't target a Deployment scaled to zero replicas: mirrord
/// would copy the target, and the operator doesn't share a copied target. Unlike
/// [`SHARE_EMPTY_DEPLOYMENT_ERROR`], no pod is on its way, so a retry works only after someone
/// scales the deployment up.
const SHARE_SCALED_TO_ZERO_ERROR: &str = "The target deployment is scaled to zero replicas, so mirrord would run the session in a copy of the target (copy_target), and share links aren't supported with copy_target yet. Retry once the deployment is scaled up and a pod of it is ready.";

/// Why a session started with `share` can't split `broker` queues on an operator that splits
/// them only in a copy of the target.
fn share_splitting_error(broker: &str) -> String {
    format!(
        "Share links don't support {broker} queue splitting with this operator, because it splits queues only in a copy of the target (copy_target), and share links aren't supported with copy_target yet. Upgrade the operator to split {broker} queues without a copy."
    )
}

/// Warning shown when [`disable_unsupported_auto_splits`] removes the RabbitMQ splits from an
/// automatic queue splitting session.
const RMQ_AUTO_SPLITS_DISABLED_WARNING: &str = "The mirrord operator does not support RabbitMQ queue splitting for `mirrord up` sessions, so \
     RabbitMQ splitting is disabled for this session - messages from RabbitMQ queues will not \
     reach your local process. Upgrade the mirrord operator to enable it.";

/// Removes RabbitMQ splits from an automatic queue splitting session
/// when the operator does not advertise
/// [`NewOperatorFeature::RmqQueueSplittingWithJqFilter`].
///
/// Such an operator predates the `jq_filter` field on RMQ entries of
/// [`SplitQueuesConfig`], and sending it RMQ splits fails because
/// [`CopyTargetSpec::split_queues`] carries the config verbatim, and
/// the operator reads it with its own `mirrord-config`, where the
/// entry denies unknown fields and we get deserialization error.
///
/// Only the entries such an operator cannot deserialize are dropped:
/// ones carrying a `jq_filter` (unknown field) or carrying no filter
/// at all (missing `message_filter`, which the old shape requires).
/// Header-filter-only entries serialize exactly like the old shape,
/// so the operator reads and honors them.
fn disable_unsupported_auto_splits(
    split_queues: &SplitQueuesConfig,
    supported_features: &[NewOperatorFeature],
) -> Option<SplitQueuesConfig> {
    fn readable_by_old_operators(split: &QueueSplit) -> bool {
        split.queue_type != QueueKind::Rmq
            || (split.jq_filter.is_none() && split.message_filter.is_some())
    }

    if supported_features.contains(&NewOperatorFeature::RmqQueueSplittingWithJqFilter)
        || split_queues.splits().iter().all(readable_by_old_operators)
    {
        return None;
    }

    Some(SplitQueuesConfig::from_splits(
        split_queues
            .splits()
            .iter()
            .filter(|split| readable_by_old_operators(split))
            .cloned(),
    ))
}

impl OperatorApi<PreparedClientCert> {
    /// Requires `feature` like [`MirrordOperatorSpec::require_feature`], and reports a refusal by
    /// the operator's license to the operator, which never sees the request that stops here.
    pub async fn require_feature_or_report(
        &self,
        feature: NewOperatorFeature,
    ) -> Result<(), OperatorApiError> {
        let result = self.operator.spec.require_feature(feature);
        if matches!(
            result,
            Err(OperatorApiError::LocalFeatureNotLicensed { .. })
        ) {
            self.cli_gated_feature(feature).await;
        }
        result
    }

    /// Requests stopped by discovery checks never reach the operator's refusal telemetry.
    /// Reporting fills that gap without delaying the paid diagnosis indefinitely or authorizing
    /// a resource action.
    pub async fn cli_gated_feature(&self, feature: NewOperatorFeature) {
        if self
            .operator
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::LicenseGateReporting)
            .not()
        {
            return;
        }

        let report = FeatureGateHitRequest {
            event_id: Uuid::new_v4(),
            timestamp: Utc::now(),
            feature,
            machine_id: self.machine_id,
        };
        // Serialize once before the retry layer sees the request, so any replay retains its ID.
        let report_request = async {
            // API-aware proxies require Kubernetes type metadata; flat data keeps the operator's
            // report decoder compatible with requests that have no envelope.
            let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
                "operator.metalbear.co",
                "v1",
                "FeatureGateHit",
            ));
            let report = DynamicObject::new(&report.event_id.to_string(), &resource)
                .data(serde_json::to_value(&report)?);
            let body = serde_json::to_vec(&report)?;
            let request = Request::builder()
                .method("POST")
                .uri("/apis/operator.metalbear.co/v1/featuregatehits")
                .header("content-type", "application/json")
                .body(body)
                .map_err(OperatorApiError::ConnectRequestBuildError)?;
            self.client.request_text(request).await.map_err(|error| {
                OperatorApiError::KubeError {
                    error,
                    operation: OperatorOperation::ReportingFeatureGate,
                }
            })?;
            Ok::<(), OperatorApiError>(())
        };
        match tokio::time::timeout(Duration::from_secs(2), report_request).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::debug!(%feature, %error, "Could not report local paid-feature refusal")
            }
            Err(_) => tracing::debug!(%feature, "Reporting local paid-feature refusal timed out"),
        }
    }

    /// We allow copied pods to live only for 30 seconds before the internal proxy connects.
    const COPIED_POD_IDLE_TTL: u32 = 30;

    /// Prepares a new operator session for the given target: verifies feature support, prepares
    /// database branches, copies the target when required, and resolves the connect URL.
    ///
    /// No connection is made here - the session starts on the operator once a connection is made
    /// with [`OperatorApi::connect_to_session`].
    #[mirrord_macros::boxed_future]
    #[tracing::instrument(
        level = Level::TRACE,
        skip(layer_config, progress),
        fields(
            target_config = ?layer_config.target,
            copy_target_config = ?layer_config.feature.copy_target,
            on_concurrent_steal = ?layer_config.feature.network.incoming.on_concurrent_steal,
        ),
        err
    )]
    pub async fn prepare_session<P>(
        &self,
        target: ResolvedTarget<false>,
        layer_config: &mut LayerConfig,
        progress: &P,
        branch_name: Option<String>,
        session_ci_info: Option<SessionCiInfo>,
        up_session: Option<&UpSession>,
    ) -> OperatorApiResult<PreparedSession>
    where
        P: Progress,
    {
        let auto_queue_splitting = up_session
            .and_then(|up| up.info.auto_queue_splitting)
            .unwrap_or_default();
        if auto_queue_splitting
            && let Some(filtered) = disable_unsupported_auto_splits(
                &layer_config.feature.split_queues,
                &self.operator.spec.supported_features(),
            )
        {
            layer_config.feature.split_queues = filtered;
            progress.warning(RMQ_AUTO_SPLITS_DISABLED_WARNING);
        }
        if let Err(error) = self.check_feature_support(layer_config, auto_queue_splitting) {
            if let OperatorApiError::LocalFeatureNotLicensed { feature, .. } = &error {
                self.cli_gated_feature(*feature).await;
            }
            return Err(error);
        }
        let (do_copy_target, reason) = self
            .should_copy_target(layer_config, &target, progress, auto_queue_splitting)
            .await?;

        let use_proxy_api = self
            .operator
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::ProxyApi);

        let branch_db_names = if layer_config.feature.db_branches.is_empty().not() {
            match self
                .prepare_branch_dbs(
                    layer_config,
                    up_session.as_ref().map(|up| &*up.service),
                    progress,
                )
                .await
            {
                Ok(names) => names,
                Err(error) => {
                    if let OperatorApiError::LocalFeatureNotLicensed { feature, .. } = &error {
                        self.cli_gated_feature(*feature).await;
                    }
                    return Err(error);
                }
            }
        } else {
            BranchDbNames::default()
        };

        let (session, reused_copy, target_container_ports) = if do_copy_target {
            let mut copy_subtask = progress.subtask("preparing target copy");
            if let Some(reason) = reason {
                copy_subtask.info(&format!(
                    "The copy target feature is used for {reason} (even though `copy_target` was not explicitly set)."
                ));
            }

            let (copied, reused) = {
                let reused = self
                    .try_reuse_copy_target(layer_config, auto_queue_splitting, progress)
                    .await?;
                match reused {
                    Some(reused) => (reused, true),
                    None => (
                        self.copy_target(layer_config, auto_queue_splitting, progress)
                            .await?,
                        false,
                    ),
                }
            };
            copy_subtask.success(None);

            // This copy came from an older session that is already gone. Start as a
            // completely new session: if we send the old session's id, the operator
            // thinks we want to reconnect to that closed session and refuses with 410.
            let id = if reused {
                None
            } else {
                copied
                    .status
                    .as_ref()
                    .and_then(|copy_crd| copy_crd.creator_session().id.as_deref())
            };

            let connect_url = Self::copy_target_connect_url(
                &copied,
                use_proxy_api,
                layer_config.profile.as_deref(),
                branch_name.clone(),
                branch_db_names.clone(),
                session_ci_info.clone(),
                layer_config.key.as_str(),
                LocalShareRequest::from_config(layer_config),
                self.connect_startup_retry(layer_config),
            );
            let session = self.make_operator_session(
                id,
                connect_url,
                None,
                layer_config.traceparent.clone(),
                layer_config.baggage.clone(),
            )?;

            (session, reused, Vec::new())
        } else {
            let target = target.assert_valid_mirrord_target(self.client()).await?;

            // `targetless` has no `RuntimeData`!
            let target_container_ports = if matches!(target, ResolvedTarget::Targetless(_)).not() {
                let runtime_data = target
                    .runtime_data(self.client(), target.namespace())
                    .await?;

                if runtime_data.guessed_container {
                    progress.warning(
                        format!(
                            "Target has multiple containers, mirrord picked \"{}\".\
                     To target a different one, include it in the target path.",
                            runtime_data.container_name
                        )
                        .as_str(),
                    );
                }
                let stolen_probes = runtime_data
                    .containers_probe_ports
                    .iter()
                    .copied()
                    .filter(|port| {
                        layer_config
                            .feature
                            .network
                            .incoming
                            .steals_port_without_filter(*port, layer_config.shared_session_key())
                    })
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>();

                if stolen_probes.is_empty().not() {
                    progress.warning(&format!(
                        "Your mirrord config may steal HTTP/gRPC health checks configured on ports [{}], \
                        causing Kubernetes to terminate containers on the targeted pods. \
                        Use an HTTP filter to prevent this.",
                        stolen_probes.join(", "),
                    ));
                }

                runtime_data.container_ports
            } else {
                Vec::new()
            };

            let mut params = ConnectParams::new(
                layer_config,
                branch_name.clone(),
                branch_db_names.clone(),
                session_ci_info.clone(),
                up_session.map(|up| up.info.clone()),
                layer_config.key.as_str(),
            );
            params.startup_retry = self.connect_startup_retry(layer_config);
            params.multi_cluster = self.operator.spec.multi_cluster_param(
                layer_config.multi_cluster,
                layer_config.target.path.as_ref(),
            );
            let connect_url = Self::target_connect_url(use_proxy_api, &target, &params);

            let session = self.make_operator_session(
                None,
                connect_url,
                Some(target.namespace().unwrap_or("default").to_owned()),
                layer_config.traceparent.clone(),
                layer_config.baggage.clone(),
            )?;

            (session, false, target_container_ports)
        };

        Ok(PreparedSession {
            session,
            reused_copy,
            branch_db_names,
            target_container_ports,
        })
    }

    /// Starts a new operator session and connects to the target.
    /// Returned [`OperatorSessionConnection::session`] can be later used to create another
    /// connection in the same session with [`OperatorApi::connect_in_existing_session`].
    ///
    /// 2 connections are made to the operator (this means that we hit the target's
    /// `connect_resource` twice):
    ///
    /// 1. The 1st one is here;
    /// 2. The 2nd is on the `AgentConnection::new`;
    #[mirrord_macros::boxed_future]
    #[tracing::instrument(
        level = Level::TRACE,
        skip(layer_config, progress),
        fields(
            target_config = ?layer_config.target,
            copy_target_config = ?layer_config.feature.copy_target,
            on_concurrent_steal = ?layer_config.feature.network.incoming.on_concurrent_steal,
        ),
        ret,
        err
    )]
    pub async fn connect_in_new_session<P>(
        &self,
        target: ResolvedTarget<false>,
        layer_config: &mut LayerConfig,
        progress: &P,
        branch_name: Option<String>,
        session_ci_info: Option<SessionCiInfo>,
        up_session: Option<UpSession>,
    ) -> OperatorApiResult<OperatorSessionConnection>
    where
        P: Progress,
    {
        let PreparedSession {
            session,
            reused_copy,
            branch_db_names,
            target_container_ports,
        } = self
            .prepare_session(
                target,
                layer_config,
                progress,
                branch_name.clone(),
                session_ci_info.clone(),
                up_session.as_ref(),
            )
            .await?;

        let mut connection_subtask = progress.subtask("connecting to the target");
        let connection = self
            .connect_reporting_split(&session, layer_config, &connection_subtask)
            .await;
        let (conn, session) = match connection {
            Ok(conn) => {
                connection_subtask.success(Some("connected to the target"));
                (conn, session)
            }
            Err(OperatorApiError::KubeError {
                error: kube::Error::Api(response),
                operation: OperatorOperation::WebsocketConnection,
            }) if response.code == StatusCode::NOT_FOUND && reused_copy => {
                connection_subtask.failure(Some("copied target is gone"));
                self.reconnect_with_fresh_copy(
                    layer_config,
                    progress,
                    branch_name,
                    branch_db_names,
                    session_ci_info,
                    up_session.as_ref().map(|up| &up.info),
                )
                .await?
            }
            Err(error) => return Err(error),
        };

        Ok(OperatorSessionConnection {
            session: Box::new(session),
            conn,
            target_container_ports,
        })
    }

    /// Recovers the first connection of a session prepared over a reused copy target: the copy
    /// may exceed its idle TTL and be deleted between session preparation and connection, so a
    /// fresh copy is created and connected to instead.
    async fn reconnect_with_fresh_copy<P: Progress>(
        &self,
        layer_config: &LayerConfig,
        progress: &P,
        branch_name: Option<String>,
        branch_db_names: BranchDbNames,
        session_ci_info: Option<SessionCiInfo>,
        up_session_info: Option<&UpSessionInfo>,
    ) -> OperatorApiResult<(OperatorConnection, OperatorSession)> {
        let auto_queue_splitting = up_session_info
            .as_ref()
            .and_then(|info| info.auto_queue_splitting)
            .unwrap_or_default();

        let use_proxy_api = self
            .operator
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::ProxyApi);

        let copied = self
            .copy_target(layer_config, auto_queue_splitting, progress)
            .await?;

        let connect_url = Self::copy_target_connect_url(
            &copied,
            use_proxy_api,
            layer_config.profile.as_deref(),
            branch_name,
            branch_db_names,
            session_ci_info,
            layer_config.key.as_str(),
            LocalShareRequest::from_config(layer_config),
            self.connect_startup_retry(layer_config),
        );
        let session_id = copied
            .status
            .as_ref()
            .and_then(|copy_crd| copy_crd.creator_session().id.as_deref());
        let session = self.make_operator_session(
            session_id,
            connect_url,
            None,
            layer_config.traceparent.clone(),
            layer_config.baggage.clone(),
        )?;

        // The fresh copy's split is reported here and nowhere else: `copy_target` leaves that to
        // the connect that follows, and this is that connect.
        let mut connection_subtask = progress.subtask("connecting to the target");
        let conn = self
            .connect_reporting_split(&session, layer_config, &connection_subtask)
            .await?;
        connection_subtask.success(Some("connected to the target"));

        Ok((conn, session))
    }

    /// Prepares a new operator session using the target config directly (no K8s resolution).
    ///
    /// Used when the target may not exist locally, e.g., in multi-cluster mode
    /// where the primary cluster is management-only and targets exist only on
    /// workload clusters. The operator handles target resolution on the appropriate cluster.
    ///
    /// Sessions under an operator login take this path too, whatever the cluster layout: the
    /// login reaches only the operator's own API group, so the workload cannot be read from the
    /// CLI and the operator resolves it. Such a session still carries its target's namespace,
    /// because the operator serves its share link and start-up error under it.
    ///
    /// This method skips:
    /// - `assert_valid_mirrord_target` (operator validates on workload cluster)
    /// - `runtime_data` warnings (operator handles on workload cluster)
    /// - Replica-count auto-enable for copy_target (requires resolved target; operator validates)
    ///
    /// No connection is made here - the session starts on the operator once a connection is made
    /// with [`OperatorApi::connect_to_session`].
    pub async fn prepare_multi_cluster_session<P>(
        &self,
        layer_config: &mut LayerConfig,
        progress: &P,
        branch_name: Option<String>,
        session_ci_info: Option<SessionCiInfo>,
        up_session: Option<UpSession>,
    ) -> OperatorApiResult<OperatorSession>
    where
        P: Progress,
    {
        // Multi-cluster: CLI connects to Primary, which routes to the workload cluster
        // where the target is resolved and the session is created

        if layer_config.feature.kafka_branch {
            if self.through_login() {
                return Err(OperatorApiError::UnsupportedTargetConfig(
                    "Kafka branching is not available while logged in to the operator; run \
                     `mirrord logout` and use a kubeconfig for this session"
                        .to_owned(),
                ));
            }
            // The primary hands the branch to the Default cluster and checks that cluster's
            // operator itself, so only the primary's support is checked here.
            self.require_feature_or_report(NewOperatorFeature::MultiClusterKafkaBranching)
                .await?;
        }

        // Owned: branch preparation below edits the config while the target is still needed.
        let target = layer_config
            .target
            .path
            .clone()
            .unwrap_or(Target::Targetless);

        let auto_queue_splitting = up_session
            .as_ref()
            .and_then(|up| up.info.auto_queue_splitting)
            .unwrap_or_default();
        if auto_queue_splitting
            && let Some(filtered) = disable_unsupported_auto_splits(
                &layer_config.feature.split_queues,
                &self.operator.spec.supported_features(),
            )
        {
            layer_config.feature.split_queues = filtered;
            progress.warning(RMQ_AUTO_SPLITS_DISABLED_WARNING);
        }
        self.check_split_config_filters_support(layer_config)?;
        self.check_share_support(layer_config)?;
        // Owned: branch preparation below edits the config while the namespace is still needed.
        let namespace = layer_config.target.namespace.clone();

        tracing::info!(
            target_type = %target.type_(),
            target_name = %target.name(),
            namespace = ?namespace,
            "Connecting to multi-cluster primary - workload cluster will resolve target"
        );

        let do_copy_target = self.should_copy_target_mc(layer_config, auto_queue_splitting)?;
        // Refused before any branch or copy exists, so nothing is left behind.
        if do_copy_target && layer_config.feature.kafka_branch {
            let cause = if layer_config
                .target
                .path
                .as_ref()
                .is_some_and(Target::requires_copy)
            {
                "a Job or CronJob target always runs in a copy; run the session without \
                 `feature.kafka_branch`"
            } else if layer_config.feature.copy_target.enabled {
                "it sets `copy_target`, as `mirrord up` does for a `replace` service; turn off \
                 `copy_target`, or run the session without `feature.kafka_branch`"
            } else {
                "this primary runs its queue splits only on a copy; drop the queue split, or run \
                 the session without `feature.kafka_branch`"
            };
            return Err(OperatorApiError::UnsupportedTargetConfig(format!(
                "Kafka branching is not available in multi-cluster sessions that copy the target, \
                 and this one copies it: {cause}"
            )));
        }

        let use_proxy_api = self
            .operator
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::ProxyApi);

        // Create branch CRDs on the cluster CLI has access to:
        // - Single-cluster: CRDs created directly on target cluster, branching happens on the entry
        //   cluster.
        // - Multi-cluster: CRDs created on primary cluster. If Primary == Default, branching
        //   happens locally. If Primary != Default, a sync controller copies CRDs to Default where
        //   actual branching happens, then syncs status back.
        let branch_db_names = if layer_config.feature.db_branches.is_empty().not() {
            match self
                .prepare_branch_dbs(
                    layer_config,
                    up_session.as_ref().map(|up| &*up.service),
                    progress,
                )
                .await
            {
                Ok(names) => names,
                Err(error) => {
                    if let OperatorApiError::LocalFeatureNotLicensed { feature, .. } = &error {
                        self.cli_gated_feature(*feature).await;
                    }
                    return Err(error);
                }
            }
        } else {
            BranchDbNames::default()
        };

        if do_copy_target {
            let mut copy_subtask = progress.subtask("preparing target copy");

            let (copied, reused) = {
                let reused = self
                    .try_reuse_copy_target(layer_config, auto_queue_splitting, progress)
                    .await?;
                match reused {
                    Some(reused) => (reused, true),
                    None => (
                        self.copy_target(layer_config, auto_queue_splitting, progress)
                            .await?,
                        false,
                    ),
                }
            };
            copy_subtask.success(None);

            // This copy came from an older session that is already gone. Start as a
            // completely new session: if we send the old session's id, the operator
            // thinks we want to reconnect to that closed session and refuses with 410.
            let id = if reused {
                None
            } else {
                copied
                    .status
                    .as_ref()
                    .and_then(|copy_crd| copy_crd.creator_session().id.as_deref())
            };

            let connect_url = Self::copy_target_connect_url(
                &copied,
                use_proxy_api,
                layer_config.profile.as_deref(),
                branch_name.clone(),
                branch_db_names.clone(),
                session_ci_info.clone(),
                layer_config.key.as_str(),
                LocalShareRequest::from_config(layer_config),
                self.connect_startup_retry(layer_config),
            );

            self.make_operator_session(
                id,
                connect_url,
                None,
                layer_config.traceparent.clone(),
                layer_config.baggage.clone(),
            )
        } else {
            let mut params = ConnectParams::new(
                layer_config,
                branch_name,
                branch_db_names.clone(),
                session_ci_info,
                up_session.map(|up| up.info),
                layer_config.key.as_str(),
            );
            params.startup_retry = self.connect_startup_retry(layer_config);
            params.multi_cluster = self
                .operator
                .spec
                .multi_cluster_param(layer_config.multi_cluster, Some(&target));

            let namespace = namespace
                .as_deref()
                .unwrap_or_else(|| self.client.default_namespace());
            let connect_url =
                Self::target_connect_url_from_config(use_proxy_api, &target, namespace, &params);

            self.make_operator_session(
                None,
                connect_url,
                self.through_login().then(|| namespace.to_owned()),
                layer_config.traceparent.clone(),
                layer_config.baggage.clone(),
            )
        }
    }

    /// Starts a new multi-cluster operator session and connects to the target.
    ///
    /// See [`OperatorApi::prepare_multi_cluster_session`] for how such a session differs from a
    /// single-cluster one.
    #[mirrord_macros::boxed_future]
    pub async fn connect_in_multi_cluster_session<P>(
        &self,
        layer_config: &mut LayerConfig,
        progress: &P,
        branch_name: Option<String>,
        session_ci_info: Option<SessionCiInfo>,
        up_session: Option<UpSession>,
    ) -> OperatorApiResult<OperatorSessionConnection>
    where
        P: Progress,
    {
        let session = self
            .prepare_multi_cluster_session(
                layer_config,
                progress,
                branch_name,
                session_ci_info,
                up_session,
            )
            .await?;

        let mut connection_subtask = progress.subtask("connecting to the target");
        let conn = self
            .connect_reporting_split(&session, layer_config, &connection_subtask)
            .await?;
        connection_subtask.success(Some("connected to the target"));

        Ok(OperatorSessionConnection {
            session: Box::new(session),
            conn,
            target_container_ports: Vec::new(),
        })
    }

    /// Returns whether the `copy_target` feature should be used,
    /// with an optional reason (in case the feature is not explicitly enabled in the
    /// [`LayerConfig`]).
    ///
    /// A session started with `share` gets an error instead of an automatic copy_target: the
    /// operator refuses to share a copied target, and the user must learn the cause that turned
    /// copy_target on, before mirrord creates the copy. An explicit copy_target is refused
    /// earlier, by [`LayerConfig::verify`].
    async fn should_copy_target<P: Progress>(
        &self,
        config: &LayerConfig,
        target: &ResolvedTarget<false>,
        progress: &P,
        auto_queue_splitting: bool,
    ) -> OperatorApiResult<(bool, Option<&'static str>)> {
        if config.feature.copy_target.enabled {
            // Explicitly enabled.
            return Ok((true, None));
        }

        if matches!(
            target,
            ResolvedTarget::Job(..) | ResolvedTarget::CronJob(..)
        ) {
            // Job and CronJob targets have no long-running pod for the agent to attach to,
            // so they can only be reached through a copied pod.
            if config.share {
                return Err(OperatorApiError::LocalShare(
                    SHARE_JOB_TARGET_ERROR.to_owned(),
                ));
            }
            return Ok((true, Some("a Job or CronJob target")));
        }

        if auto_queue_splitting.not() {
            if config
                .feature
                .split_queues
                .of_kind(QueueKind::Sqs)
                .next()
                .is_some()
                && self
                    .operator
                    .spec
                    .supported_features()
                    .contains(&NewOperatorFeature::SqsQueueSplittingDirect)
                    .not()
            {
                // Operator does not support SQS splitting without copying the target.
                if config.share {
                    return Err(OperatorApiError::LocalShare(share_splitting_error("SQS")));
                }
                return Ok((true, Some("SQS splitting")));
            }

            if config
                .feature
                .split_queues
                .of_kind(QueueKind::Kafka)
                .next()
                .is_some()
                && self
                    .operator()
                    .spec
                    .supported_features()
                    .contains(&NewOperatorFeature::KafkaQueueSplittingDirect)
                    .not()
            {
                // Operator does not support Kafka splitting without copying the target.
                if config.share {
                    return Err(OperatorApiError::LocalShare(share_splitting_error("Kafka")));
                }
                return Ok((true, Some("Kafka splitting")));
            }
        }

        let ResolvedTarget::Deployment(ResolvedResource { resource, .. }) = target else {
            // We do replicas checks only for deployments.
            return Ok((false, None));
        };

        let available_replicas = resource
            .status
            .as_ref()
            .and_then(|status| status.available_replicas)
            .unwrap_or_default();
        if available_replicas > 0 {
            // Has available replicas, all good.
            return Ok((false, None));
        }

        let replicas = resource
            .spec
            .as_ref()
            .and_then(|spec| spec.replicas)
            .unwrap_or(1);
        if replicas > 0 {
            // Is configured to have replicas.
            // We assume that the deployment is in bad state only temporarily,
            // and enable copy_target to improve UX.
            if config.share {
                return Err(OperatorApiError::LocalShare(
                    SHARE_EMPTY_DEPLOYMENT_ERROR.to_owned(),
                ));
            }
            return Ok((true, Some("empty deployment")));
        }

        let deploy_name = resource
            .metadata
            .name
            .as_deref()
            .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".metadata.name"))?;
        let deploy_namespace =
            resource.metadata.namespace.as_deref().ok_or_else(|| {
                KubeApiError::missing_field(resource.as_ref(), ".metadata.namespace")
            })?;
        let api = Api::<Rollout>::namespaced(self.client.clone(), deploy_namespace);
        match api.get(deploy_name).await {
            // There is a rollout managing the target deployment via workload ref.
            // The user should target the rollout instead.
            Ok(Rollout {
                spec:
                    Some(RolloutSpec {
                        workload_ref:
                            Some(WorkloadRef {
                                api_version,
                                kind,
                                name,
                            }),
                        ..
                    }),
                ..
            }) if api_version == Deployment::api_version(&())
                && kind == Deployment::kind(&())
                && name == deploy_name =>
            {
                return Err(OperatorApiError::KubeApi(KubeApiError::invalid_state(
                    resource.as_ref(),
                    "deployment is an empty workload managed by a rollout with the same name, \
                    please target the rollout instead",
                )));
            }
            // There is a rollout with the same name, but it does not manage the target deployment.
            // This is weird, logging it on debug.
            Ok(rollout) => {
                tracing::debug!(
                    deployment = ?resource,
                    rollout = ?rollout,
                    "Target deployment is empty, and a rollout with the same name was found in the target namespace. \
                    However, the rollout does not manage the deployment. \
                    Copying the target for this session.",
                );
            }
            // The rollout does not exist.
            // It might be that rollouts are not even installed in the cluster.
            // Depending on how hardened the cluster is, we might get one of these error codes.
            Err(kube::Error::Api(response))
                if matches!(
                    StatusCode::from_u16(response.code),
                    Ok(StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED)
                ) => {}
            // A shared session is refused below without a copy, so saying that it will use
            // copy_target would be wrong.
            Err(error) if config.share.not() => {
                tracing::warn!(
                    deployment = ?resource,
                    %error,
                    "Failed to check if the targeted empty deployment is managed by a rollout. \
                    Copying the target for this session.",
                );
                progress.warning(&format!(
                    "The target deployment is empty, and mirrord failed to check if it is managed by a rollout. \
                    This session will use the copy_target feature. Error: {error}",
                ));
            }
            Err(_) => {}
        }

        if config.share {
            return Err(OperatorApiError::LocalShare(
                SHARE_SCALED_TO_ZERO_ERROR.to_owned(),
            ));
        }
        Ok((true, Some("empty deployment")))
    }

    /// Multi-cluster variant of [`OperatorApi::should_copy_target`]. The client cannot check
    /// replica count because the target lives on a remote cluster. Instead we
    /// only look at things we know on the cluster we are conencted to:
    /// explicit opt-in and queue-splitting config.
    ///
    /// Like [`OperatorApi::should_copy_target`], a session started with `share` gets an error
    /// instead of an automatic copy_target, before the copy is made.
    fn should_copy_target_mc(
        &self,
        config: &LayerConfig,
        auto_queue_splitting: bool,
    ) -> OperatorApiResult<bool> {
        if config.feature.copy_target.enabled {
            return Ok(true);
        }

        // Job and CronJob targets can only be reached through a copied pod. The target type is
        // known from the config even though the workload itself lives on a remote cluster.
        if config
            .target
            .path
            .as_ref()
            .is_some_and(Target::requires_copy)
        {
            if config.share {
                return Err(OperatorApiError::LocalShare(
                    SHARE_JOB_TARGET_ERROR.to_owned(),
                ));
            }
            return Ok(true);
        }

        if auto_queue_splitting.not() {
            if config
                .feature
                .split_queues
                .of_kind(QueueKind::Sqs)
                .next()
                .is_some()
                && self
                    .operator
                    .spec
                    .supported_features()
                    .contains(&NewOperatorFeature::SqsQueueSplittingDirect)
                    .not()
            {
                if config.share {
                    return Err(OperatorApiError::LocalShare(share_splitting_error("SQS")));
                }
                return Ok(true);
            }

            if config
                .feature
                .split_queues
                .of_kind(QueueKind::Kafka)
                .next()
                .is_some()
                && self
                    .operator()
                    .spec
                    .supported_features()
                    .contains(&NewOperatorFeature::KafkaQueueSplittingDirect)
                    .not()
            {
                if config.share {
                    return Err(OperatorApiError::LocalShare(share_splitting_error("Kafka")));
                }
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Creates a new [`OperatorSession`] with the given `id` and `connect_url`.
    ///
    /// If `id` is not passed, a random one is generated.
    #[tracing::instrument(level = Level::DEBUG, err, ret)]
    fn make_operator_session(
        &self,
        id: Option<&str>,
        connect_url: String,
        namespace: Option<String>,
        traceparent: Option<String>,
        baggage: Option<String>,
    ) -> OperatorApiResult<OperatorSession> {
        let id = id
            .map(|id| u64::from_str_radix(id, 16))
            .transpose()?
            .unwrap_or_else(rand::random);
        let operator_protocol_version = self
            .operator
            .spec
            .protocol_version
            .as_ref()
            .and_then(|version| version.parse().ok());
        let operator_version = self.operator.spec.operator_version.clone();
        let supported_features = self.operator.spec.supported_features();
        let allow_reconnect = supported_features.contains(&NewOperatorFeature::LayerReconnect);

        // Move the connect parameters out of the URL query string and into a header when the
        // operator supports it, so the websocket upgrade survives ingress proxies that reject the
        // percent-encoded JSON we put in query strings (e.g. GKE Connect Gateway). We keep only
        // `connect=true` in the query so the operator still routes the request as a connect.
        let (connect_url, connect_params_header) = match connect_url.split_once('?') {
            Some((path, query))
                if supported_features.contains(&NewOperatorFeature::ConnectParamsInHeader) =>
            {
                let header = general_purpose::STANDARD.encode(query);
                (format!("{path}?connect=true"), Some(header))
            }
            _ => (connect_url, None),
        };

        Ok(OperatorSession {
            id,
            connect_url,
            namespace,
            connect_params_header,
            client_cert: self.client_cert.cert.clone(),
            operator_license_fingerprint: self.operator.spec.license.fingerprint.clone(),
            operator_protocol_version,
            operator_version,
            allow_reconnect,
            traceparent,
            baggage,
            login_url: self.login_url.clone(),
            is_share_sink: false,
        })
    }

    /// Produces the URL for making a connection request to the operator.
    fn target_connect_url(
        use_proxy: bool,
        target: &ResolvedTarget<true>,
        connect_params: &ConnectParams<'_>,
    ) -> String {
        let name = {
            let mut urlfied_name = target.type_().to_owned();
            if let Some(target_name) = target.name() {
                urlfied_name.push('.');
                urlfied_name.push_str(target_name);
            }
            if let Some(target_container) = target.container()
                && matches!(target, ResolvedTarget::Label(_)).not()
            {
                urlfied_name.push_str(".container.");
                urlfied_name.push_str(target_container);
            }
            urlfied_name
        };

        let namespace = target.namespace().unwrap_or("default");

        if use_proxy {
            let api_version = TargetCrd::api_version(&());
            let plural = TargetCrd::plural(&());
            format!(
                "/apis/{api_version}/proxy/namespaces/{namespace}/{plural}/{name}?{connect_params}"
            )
        } else {
            let url_path = TargetCrd::url_path(&(), Some(namespace));
            format!("{url_path}/{name}?{connect_params}")
        }
    }

    /// Produces the URL from Target config directly (no K8s resolution needed).
    /// Used when the target may not exist locally (e.g., multi-cluster with management-only
    /// primary).
    fn target_connect_url_from_config(
        use_proxy: bool,
        target: &Target,
        namespace: &str,
        connect_params: &ConnectParams<'_>,
    ) -> String {
        use mirrord_config::target::TargetDisplay;

        let name = {
            let mut urlfied_name = target.type_().to_owned();
            // For targetless, name() returns "targetless" which would result in
            // "targetless.targetless" - so we skip this
            if matches!(target, Target::Targetless | Target::Label(_)).not() {
                urlfied_name.push('.');
                urlfied_name.push_str(target.name());
                if let Some(container) = target.container() {
                    urlfied_name.push_str(".container.");
                    urlfied_name.push_str(container);
                }
            }
            urlfied_name
        };

        if use_proxy {
            let api_version = TargetCrd::api_version(&());
            let plural = TargetCrd::plural(&());
            format!(
                "/apis/{api_version}/proxy/namespaces/{namespace}/{plural}/{name}?{connect_params}"
            )
        } else {
            let url_path = TargetCrd::url_path(&(), Some(namespace));
            format!("{url_path}/{name}?{connect_params}")
        }
    }

    /// Produces the URL for making a copied target connection request to the operator.
    #[allow(clippy::too_many_arguments)]
    fn copy_target_connect_url(
        crd: &CopyTargetCrd,
        use_proxy: bool,
        profile: Option<&str>,
        branch_name: Option<String>,
        mut branch_db_names: BranchDbNames,
        session_ci_info: Option<SessionCiInfo>,
        key: &str,
        local_share: Option<LocalShareRequest>,
        startup_retry: Option<&StartupRetryConfig>,
    ) -> String {
        let unified_branch_db_names = branch_db_names.unified();
        let name = crd
            .meta()
            .name
            .as_deref()
            .expect("CopyTargetCrd was fetched from the operator and should have a name");
        let namespace = crd
            .meta()
            .namespace
            .as_deref()
            .expect("CopyTargetCrd was fetched from the operator and should have a namespace");
        let api_version = CopyTargetCrd::api_version(&());
        let plural = CopyTargetCrd::plural(&());
        let url_path = CopyTargetCrd::url_path(&(), Some(namespace));

        let connect_params = ConnectParams {
            local_share,
            connect: true,
            on_concurrent_steal: None,
            profile,
            label_target: None,
            kafka_splits: Default::default(),
            kafka_jq_filters: Default::default(),
            kafka_protobuf_decoding: Default::default(),
            rmq_splits: Default::default(),
            rmq_jq_filters: Default::default(),
            gcp_pubsub_splits: Default::default(),
            sqs_splits: Default::default(),
            sqs_jq_filters: Default::default(),
            gcp_pubsub_jq_filters: Default::default(),
            azure_service_bus_splits: Default::default(),
            azure_service_bus_jq_filters: Default::default(),
            redis_pubsub_splits: Default::default(),
            redis_pubsub_jq_filters: Default::default(),
            temporal_splits: Default::default(),
            temporal_jq_filters: Default::default(),
            bullmq_splits: Default::default(),
            bullmq_jq_filters: Default::default(),
            nats_splits: Default::default(),
            nats_jq_filters: Default::default(),
            nats_pubsub_splits: Default::default(),
            nats_pubsub_jq_filters: Default::default(),
            queue_filters: Default::default(),
            queue_modes: Default::default(),
            kafka_branch: false,
            kafka_branch_elsewhere: false,
            branch_name,
            pg_branch_names: branch_db_names.pg,
            mysql_branch_names: branch_db_names.mysql,
            mongodb_branch_names: branch_db_names.mongodb,
            branch_db_names: unified_branch_db_names,
            branch_connection_sources: branch_db_names.connection_sources,
            session_ci_info,
            up_session_info: None,
            is_default_cluster: None,
            sqs_output_queues: Default::default(),
            rmq_output_queues: Default::default(),
            multi_cluster: None,
            output_tmp_resources: Default::default(),
            key: Some(key),
            header_filter: None,
            startup_retry,
        };

        if use_proxy {
            format!(
                "/apis/{api_version}/proxy/namespaces/{namespace}/{plural}/{name}?{connect_params}",
            )
        } else {
            format!("{url_path}/{name}?{connect_params}",)
        }
    }

    /// Returns client cert's public key in a base64 encoded string (no padding same like in
    /// operator logic)
    pub fn get_user_id_str(&self) -> String {
        general_purpose::STANDARD_NO_PAD.encode(self.client_cert.cert.public_key_data())
    }

    /// Builds the [`CopyTargetSpec`] describing this config's copy.
    ///
    /// [`Self::copy_target`] and [`Self::try_reuse_copy_target`] must build identical specs:
    /// reuse matches on spec equality, so any drift between them silently disables copy reuse.
    ///
    /// Only a user-provided session key goes into the spec. An auto-generated key differs on
    /// every run, and a per-run value in the spec would defeat the same equality check.
    fn copy_target_spec(layer_config: &LayerConfig, auto_queue_splitting: bool) -> CopyTargetSpec {
        // We do not validate the `target` here, it's up to the operator.
        let target = layer_config
            .target
            .path
            .clone()
            .unwrap_or(Target::Targetless);
        let split_queues = layer_config
            .feature
            .split_queues
            .is_set()
            .then(|| layer_config.feature.split_queues.clone());

        CopyTargetSpec {
            target,
            idle_ttl: Some(Self::COPIED_POD_IDLE_TTL),
            scale_down: layer_config.feature.copy_target.scale_down,
            split_queues,
            auto_queue_splitting: auto_queue_splitting.then_some(true),
            exclude_containers: layer_config.feature.copy_target.exclude_containers.clone(),
            exclude_init_containers: layer_config
                .feature
                .copy_target
                .exclude_init_containers
                .clone(),
            session_key: layer_config
                .key
                .is_provided()
                .then(|| layer_config.key.as_str().to_owned()),
            kafka_branch: layer_config.feature.kafka_branch.then_some(true),
        }
    }

    /// Creates a new [`CopyTargetCrd`] resource using the operator.
    ///
    /// This should create a new dummy pod out of the [`Target`] specified in the given
    /// [`LayerConfig`].
    ///
    /// # Returns
    ///
    /// The created [`CopyTargetCrd`].
    ///
    /// # Note
    ///
    /// `copy_target` feature is not available for all target types.
    /// Target type compatibility is checked by the operator.
    #[tracing::instrument(level = Level::TRACE, skip(layer_config, progress), err, ret)]
    async fn copy_target<P: Progress>(
        &self,
        layer_config: &LayerConfig,
        auto_queue_splitting: bool,
        progress: &P,
    ) -> OperatorApiResult<CopyTargetCrd> {
        let mut subtask = progress.subtask("copying target");

        let namespace = layer_config
            .target
            .namespace
            .as_deref()
            .unwrap_or(self.client.default_namespace());

        let copy_target_api: Api<CopyTargetCrd> = Api::namespaced(self.client.clone(), namespace);

        let copy_target_spec = Self::copy_target_spec(layer_config, auto_queue_splitting);
        let copy_target_name = TargetCrd::urlfied_name(&copy_target_spec.target);

        let copied = copy_target_api
            .create(
                &PostParams::default(),
                &CopyTargetCrd::new(&copy_target_name, copy_target_spec),
            )
            .await
            .map_err(|error| OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::CopyingTarget,
            })?;
        subtask.success(Some("target copy created"));

        // A fresh copy's split is also visible to the connect that follows, under the same
        // session id, and every caller connects through `connect_reporting_split`, which reports
        // it. Warning here too would name each queue it warns about twice.
        self.wait_for_copy_ready(copied, SplitWarnings::Deferred, progress)
            .await
    }

    async fn try_reuse_copy_target<P: Progress>(
        &self,
        layer_config: &LayerConfig,
        auto_queue_splitting: bool,
        progress: &P,
    ) -> OperatorApiResult<Option<CopyTargetCrd>> {
        let mut subtask = progress.subtask("checking for existing target copies");

        let namespace = layer_config
            .target
            .namespace
            .as_deref()
            .unwrap_or(self.client.default_namespace());

        let user_id = self.get_user_id_str();

        let copy_target_api: Api<CopyTargetCrd> = Api::namespaced(self.client.clone(), namespace);
        let copy_target_spec = Self::copy_target_spec(layer_config, auto_queue_splitting);

        let existing = copy_target_api
            .list(&ListParams::default())
            .await
            .map_err(|error| OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::CopyingTarget,
            })?
            .items
            .into_iter()
            .find(|copy_target| {
                copy_target.spec == copy_target_spec
                    && copy_target.status.as_ref().is_some_and(|status| {
                        status.creator_session().user_id.as_ref() == Some(&user_id)
                            && status.phase() != Some(&CopyTargetPhase::Failed)
                    })
            });

        // A reused copy's split belongs to the session that created the copy, so the connect that
        // follows (under a new session id) cannot see it; this wait is the only place to report
        // it.
        let warnings = SplitWarnings::printed(&layer_config.feature.split_queues);
        let existing = match existing {
            Some(existing) => match self.wait_for_copy_ready(existing, warnings, progress).await {
                Ok(copied) => Some(copied),
                Err(OperatorApiError::CopiedTargetFailed { .. }) => None,
                Err(error) => return Err(error),
            },
            None => None,
        };

        if existing.is_some() {
            subtask.success(Some("found an existing copy"));
        } else {
            subtask.failure(Some("no existing copy was found"));
        }

        Ok(existing)
    }

    /// Polls the given [`CopyTargetCrd`] for readiness, reporting its queue split meanwhile.
    /// `warnings` says whether this wait prints the warnings about the split's queues or leaves
    /// them to the connect that follows, see [`SplitWarnings`].
    async fn wait_for_copy_ready<P: Progress>(
        &self,
        mut copied: CopyTargetCrd,
        warnings: SplitWarnings,
        progress: &P,
    ) -> OperatorApiResult<CopyTargetCrd> {
        let namespace = copied
            .metadata
            .namespace
            .as_deref()
            .ok_or_else(|| KubeApiError::invalid_state(&copied, "no namespace"))?;
        let name = copied
            .metadata
            .name
            .clone()
            .ok_or_else(|| KubeApiError::invalid_state(&copied, "no name"))?;
        let api = Api::<CopyTargetCrd>::namespaced(self.client.clone(), namespace);
        let mut wait_subtask: Option<P> = None;
        let mut last_keep_alive = tokio::time::Instant::now();
        let mut split_progress = copied
            .spec
            .split_queues
            .as_ref()
            .is_some_and(SplitQueuesConfig::is_set)
            .then(|| copied.status.as_ref()?.creator_session().id.clone())
            .flatten()
            .map(|session| {
                QueueSplitProgress::new(self.client.clone(), namespace, session, warnings, progress)
            });

        loop {
            let phase = copied.status.as_ref().and_then(|status| status.phase());
            match phase {
                Some(CopyTargetPhase::InProgress) => match &wait_subtask {
                    None => {
                        wait_subtask.replace(progress.subtask("waiting for the copy to be ready"));
                    }
                    Some(subtask) if last_keep_alive.elapsed() >= KEEP_ALIVE_INTERVAL => {
                        split_progress
                            .as_ref()
                            .and_then(QueueSplitProgress::waiting_task)
                            .unwrap_or(subtask)
                            .keep_alive();
                        last_keep_alive = tokio::time::Instant::now();
                    }
                    Some(_) => {}
                },
                Some(CopyTargetPhase::Ready) | None => {
                    if let Some(split_progress) = split_progress {
                        split_progress.finish().await;
                    }
                    if let Some(mut subtask) = wait_subtask {
                        subtask.success(None);
                    }
                    break Ok(copied);
                }
                Some(CopyTargetPhase::Failed) => {
                    break Err(OperatorApiError::CopiedTargetFailed {
                        message: copied
                            .status
                            .and_then(|status| status.failure_message().map(str::to_owned)),
                    });
                }
                Some(CopyTargetPhase::Unknown(other)) => {
                    break Err(OperatorApiError::CopiedTargetFailed {
                        message: Some(format!("unknown phase `{other}`")),
                    });
                }
            }

            let wait = tokio::time::sleep(Duration::from_secs(5));
            match &mut split_progress {
                Some(split_progress) => {
                    tokio::join!(wait, split_progress.poll());
                }
                None => wait.await,
            }
            copied = api
                .get(&name)
                .await
                .map_err(|error| OperatorApiError::KubeError {
                    error,
                    operation: OperatorOperation::CopyingTarget,
                })?;
        }
    }

    /// Connects to the target, reusing the given [`OperatorSession`].
    #[tracing::instrument(level = Level::TRACE, skip(layer_config, reporter), ret, err)]
    pub async fn connect_in_existing_session<R>(
        layer_config: &LayerConfig,
        session: Box<OperatorSession>,
        reporter: &mut R,
    ) -> OperatorApiResult<OperatorSessionConnection>
    where
        R: Reporter,
    {
        reporter.set_operator_properties(AnalyticsOperatorProperties {
            client_hash: Some(SanitizedString::from_bytes(
                session.client_cert.public_key_data().as_ref(),
            )),
            license_hash: session
                .operator_license_fingerprint
                .as_ref()
                .map(|fingerprint| SanitizedString::from_base64(fingerprint)),
        });

        let client = Self::session_client(layer_config, &session).await?;
        let conn = Self::connect_target(&client, &session).await?;

        Ok(OperatorSessionConnection {
            conn,
            session,
            target_container_ports: Vec::new(),
        })
    }

    /// Builds a client that authenticates with the session's certificate, for a process that
    /// holds only the [`OperatorSession`] and not the [`OperatorApi`] that prepared it, such as
    /// the intproxy.
    ///
    /// The operator is the one the session was prepared on: its login, read from the store by
    /// [`OperatorSession::login_url`], or the kubeconfig when it had none. The login selected now
    /// is not consulted, so a `mirrord login --url` since the session started changes nothing here.
    async fn session_client(
        layer_config: &LayerConfig,
        session: &OperatorSession,
    ) -> OperatorApiResult<Client> {
        let login = match &session.login_url {
            Some(url) => Some(session_login(url).await?),
            None => None,
        };
        let through_login = login.is_some();
        let (mut config, _) = Self::client_config_with(layer_config, login).await?;
        let cert_header = Self::make_client_cert_header(&session.client_cert)?;
        config
            .headers
            .push((HeaderName::from_static(CLIENT_CERT_HEADER), cert_header));
        let retry = retry_policy_from_config(&layer_config.startup_retry)?;

        layered_client(config, retry, through_login).map_err(OperatorApiError::CreateKubeClient)
    }

    /// Makes a websocket connection to the target of the given [`OperatorSession`], reusing this
    /// API's certified client.
    ///
    /// Unlike [`OperatorApi::connect_in_existing_session`], this doesn't build a new client from
    /// the [`LayerConfig`], making it the right choice for the process that prepared the session
    /// (with [`OperatorApi::prepare_session`] or [`OperatorApi::prepare_multi_cluster_session`])
    /// to make its first connection or reconnect.
    pub async fn connect_to_session(
        &self,
        session: &OperatorSession,
    ) -> OperatorApiResult<OperatorConnection> {
        Self::connect_target(&self.client, session).await
    }

    /// [`OperatorApi::connect_to_session`], reporting what the session's queue split waits on
    /// while the operator starts it. The operator answers the connect only once it has started
    /// the session, which can take minutes when it restarts the target or splits its queues.
    async fn connect_reporting_split<P: Progress>(
        &self,
        session: &OperatorSession,
        layer_config: &LayerConfig,
        progress: &P,
    ) -> OperatorApiResult<OperatorConnection> {
        if layer_config.feature.split_queues.is_set().not() {
            return keep_alive_while(progress, self.connect_to_session(session)).await;
        }

        let namespace = layer_config
            .target
            .namespace
            .as_deref()
            .unwrap_or(self.client.default_namespace());

        QueueSplitProgress::new(
            self.client.clone(),
            namespace,
            format!("{:X}", session.id),
            SplitWarnings::printed(&layer_config.feature.split_queues),
            progress,
        )
        .run(self.connect_to_session(session))
        .await
    }

    /// Creates websocket connection to the operator target.
    #[tracing::instrument(level = Level::TRACE, skip(client), err)]
    async fn connect_target(
        client: &Client,
        session: &OperatorSession,
    ) -> OperatorApiResult<OperatorConnection> {
        let request_builder = Request::builder()
            .uri(&session.connect_url)
            .header(SESSION_ID_HEADER, session.id.to_string());
        let request_builder = if let Some(traceparent) = &session.traceparent {
            request_builder.header("traceparent", traceparent.clone())
        } else {
            request_builder
        };
        let request_builder = if let Some(baggage) = &session.baggage {
            request_builder.header(BAGGAGE_HEADER, baggage.clone())
        } else {
            request_builder
        };
        let request_builder = if let Some(header) = &session.connect_params_header {
            request_builder.header(CONNECT_PARAMS_HEADER, header.clone())
        } else {
            request_builder
        };
        let request_builder = if session.is_share_sink {
            request_builder.header(SHARE_SINK_HEADER, "true")
        } else {
            request_builder
        };

        let request = request_builder
            .body(vec![])
            .map_err(OperatorApiError::ConnectRequestBuildError)?;

        upgrade::connect_ws(client, request)
            .await
            .map_err(|error| OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::WebsocketConnection,
            })
            .map(OperatorConnection::new)
    }

    /// Opens a websocket to the operator's no-session ping endpoint, used by
    /// `mirrord diagnose latency` to measure client-to-operator latency.
    ///
    /// Unlike [`Self::connect_in_new_session`], this creates no session and spawns no agent - the
    /// operator answers `ClientMessage::Ping` with `DaemonMessage::Pong` directly. Only available
    /// when the operator advertises [`NewOperatorFeature::DiagnosticPing`].
    #[tracing::instrument(level = Level::TRACE, skip(self), err)]
    pub async fn connect_diagnostic_ping(&self) -> OperatorApiResult<OperatorConnection> {
        let url_path = MirrordOperatorCrd::url_path(&(), None);
        let connect_url = format!("{url_path}/{OPERATOR_STATUS_NAME}/ping");

        let cert_header = Self::make_client_cert_header(&self.client_cert.cert)?;
        let request = Request::builder()
            .uri(connect_url)
            .header(CLIENT_CERT_HEADER, cert_header)
            .body(vec![])
            .map_err(OperatorApiError::ConnectRequestBuildError)?;

        upgrade::connect_ws(&self.client, request)
            .await
            .map_err(|error| OperatorApiError::KubeError {
                error,
                operation: OperatorOperation::WebsocketConnection,
            })
            .map(OperatorConnection::new)
    }
}

/// Refuses `db_branches` that cannot be provisioned for a session without a target, against
/// the operator at `spec`. Without a target there is no pod to read connection values from, and
/// no service account for a branch pod to borrow for secret managers or IAM auth, so every
/// source must stand on its own; a Spanner branch reads the pod itself and can never run
/// targetless. A branch the operator provisions without a pod (S3, turbopuffer) fetches secret
/// manager values under the operator's own identity, so only values read off the pod count
/// against it (see [`DatabaseBranchConfig::target_pod_need`]). The branches are checked before
/// the operator's `TargetlessDbBranches` gate so a config that cannot work anywhere is reported
/// as such, not as a missing operator feature.
///
/// Pure, so `mirrord preview start` and `up` run it in `prepare`, before any running preview
/// under the same key is replaced: `up` prepares every service and only then starts them all,
/// so a refusal that waited for `start` would land after a targeted service already replaced
/// its preview. [`OperatorApi::prepare_branch_dbs`] runs it again for the branches a `"*"` / ids
/// request resolved to, and for `mirrord exec`.
///
/// Branches only mirrord itself runs (a local Redis branch) never reach the operator, so a
/// config made only of those passes whatever the operator supports.
pub fn check_targetless_db_branches(
    spec: &MirrordOperatorSpec,
    db_branches: &DatabaseBranchesConfig,
) -> OperatorApiResult<()> {
    if db_branches.any_provisioned_by_operator().not() {
        return Ok(());
    }
    if let Some((position, need)) = db_branches
        .iter()
        .enumerate()
        .find_map(|(position, branch)| Some((position, branch.target_pod_need()?)))
    {
        let message = match need {
            TargetPodNeed::ConnectionValues => format!(
                "`feature.db_branches[{position}]` needs the target pod (its env, a ConfigMap \
                 volume, or its cloud identity for a secret manager source or IAM auth of a \
                 branch that runs a pod), but this session has no target; give each connection \
                 value as a literal, a Kubernetes Secret, or a ConfigMap named directly, or set \
                 a `target`"
            ),
            TargetPodNeed::IamAuth => format!(
                "`feature.db_branches[{position}]` has `iam_auth`, which signs in with the target \
                 pod's cloud identity, but this session has no target; drop `iam_auth` and give \
                 the credentials as a literal or a Kubernetes Secret, or set a `target`"
            ),
            TargetPodNeed::Engine => format!(
                "`feature.db_branches[{position}]` is a Spanner branch, which always reads the \
                 app's emulator-host var and Google credentials off the target pod, but this \
                 session has no target; set a `target`"
            ),
        };
        return Err(OperatorApiError::UnsupportedTargetConfig(message));
    }
    spec.require_feature(NewOperatorFeature::TargetlessDbBranches)
}

#[cfg(test)]
mod test {
    use std::{
        collections::{BTreeMap, HashMap},
        io::Write,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use chrono::Utc;
    use http::{HeaderName, HeaderValue, Request, Response, StatusCode};
    use k8s_openapi::api::apps::v1::Deployment;
    use kube::{Client, Config, api::ObjectMeta, client::Body};
    use mirrord_analytics::NullReporter;
    use mirrord_config::{
        LayerFileConfig,
        config::{ConfigContext, MirrordConfig},
        env_key::EnvKey,
        feature::{
            database_branches::DatabaseBranchesConfig,
            network::incoming::{ConcurrentSteal, IncomingMode},
            split_queues::{QueueKind, QueueSplit, SplitQueuesConfig},
        },
        retry::StartupRetryConfig,
    };
    use mirrord_kube::resolved::{ResolvedResource, ResolvedTarget};
    use mirrord_progress::NullProgress;
    use rstest::rstest;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::{
        BAGGAGE_HEADER, NewOperatorFeature, NoClientCert, OperatorApi, OperatorSession,
        PreparedClientCert, SHARE_SINK_HEADER, add_baggage_header, check_targetless_db_branches,
        disable_unsupported_auto_splits,
    };
    use crate::{
        client::{
            connect_params::{BranchDbNames, ConnectParams},
            error::OperatorApiError,
        },
        crd::{MirrordOperatorCrd, session::SessionCiInfo},
        sso::OperatorLogin,
    };

    /// `mirrord preview up` prepares every service and only then starts them all, so a check
    /// that only ran while starting would land after a targeted service already replaced its
    /// running preview. The targetless refusals are therefore a pure check of the config against
    /// the operator spec, which `prepare` runs before anything is replaced: a Spanner branch
    /// (reads the pod itself), a branch reading `DATABASE_URL` off the pod, and an operator
    /// without `TargetlessDbBranches` are each refused, while a Secret-backed branch on an
    /// operator that has the feature passes.
    #[test]
    fn targetless_db_branches_are_refused_from_the_config_and_spec_alone() {
        let spec = |features: &[&str]| -> crate::crd::MirrordOperatorSpec {
            serde_json::from_value(serde_json::json!({
                "operator_version": "3.283.0",
                "default_namespace": "default",
                "supported_features": features,
                "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
            }))
            .unwrap()
        };
        let branches = |value: serde_json::Value| -> DatabaseBranchesConfig {
            serde_json::from_value(value).unwrap()
        };
        let secret_pg = serde_json::json!({
            "type": "pg",
            "connection": { "url": { "type": "secret", "name": "pg", "key": "url" } },
        });

        let spanner = branches(serde_json::json!([{
            "type": "spanner",
            "connection": { "url": { "type": "secret", "name": "spanner", "key": "url" } },
        }]));
        let error = check_targetless_db_branches(&spec(&["TargetlessDbBranches"]), &spanner)
            .expect_err("a Spanner branch always reads the target pod");
        assert!(
            matches!(&error, OperatorApiError::UnsupportedTargetConfig(message) if message.contains("Spanner")),
            "{error}"
        );

        let pod_url = branches(serde_json::json!([secret_pg, {
            "type": "pg",
            "connection": { "url": "DATABASE_URL" },
        }]));
        let error = check_targetless_db_branches(&spec(&["TargetlessDbBranches"]), &pod_url)
            .expect_err("a bare env var name is read off the target pod");
        assert!(
            matches!(&error, OperatorApiError::UnsupportedTargetConfig(message) if message.contains("db_branches[1]")),
            "{error}"
        );

        let secret_only = branches(serde_json::json!([secret_pg]));
        assert!(matches!(
            check_targetless_db_branches(&spec(&[]), &secret_only),
            Err(OperatorApiError::UnsupportedFeature {
                feature: NewOperatorFeature::TargetlessDbBranches,
                ..
            })
        ));
        check_targetless_db_branches(&spec(&["TargetlessDbBranches"]), &secret_only)
            .expect("Secret-backed values need no pod");

        // A local Redis branch is run by mirrord itself, so a targetless `mirrord exec` with
        // nothing else does not ask the operator for anything, whatever it supports.
        let local_only = branches(serde_json::json!([{
            "id": "scratch",
            "type": "redis",
            "location": "local",
            "connection": { "url": { "type": "env", "variable": "REDIS_URL" } },
        }]));
        check_targetless_db_branches(&spec(&[]), &local_only)
            .expect("a local branch needs nothing from the operator");
    }

    #[tokio::test]
    async fn sessions_manager_requires_advertised_support() {
        for supported_features in [
            serde_json::json!(["ServerlessSessionsManager"]),
            serde_json::json!([]),
            serde_json::Value::Null,
        ] {
            for required_plan in [None, Some("team"), Some("future_plan")] {
                let enabled = required_plan.is_none()
                    && supported_features == serde_json::json!(["ServerlessSessionsManager"]);
                let gated_features = match required_plan {
                    Some(plan) => serde_json::json!([{
                        "feature": "ServerlessSessionsManager", "required_plan": plan
                    }]),
                    None => serde_json::json!([]),
                };
                let config = Config::new("http://127.0.0.1:9669".parse().unwrap());
                let api = OperatorApi {
                client: kube::Client::try_from(config.clone()).unwrap(),
                cluster_url: config.cluster_url.to_string(),
                client_cert: NoClientCert { base_config: config },
                operator: serde_json::from_value(serde_json::json!({
                    "apiVersion": "operator.metalbear.co/v1",
                    "kind": "MirrordOperator",
                    "metadata": {"name": "operator"},
                    "spec": {
                        "operator_version": "3.214.0",
                        "default_namespace": "default",
                        "supported_features": supported_features,
                        "gated_features": gated_features,
                        "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
                    }
                })).unwrap(),
                kube_context: None,
                machine_id: None,
                login_url: None,
            };
                let result = api.check_serverless_sessions_manager_served();
                assert_eq!(result.is_ok(), enabled);
                match (required_plan, result) {
                    (
                        Some("team"),
                        Err(OperatorApiError::LocalFeatureNotLicensed { feature, gate }),
                    ) => {
                        assert_eq!(feature, NewOperatorFeature::ServerlessSessionsManager);
                        assert_eq!(gate.feature_config_key, "target.path");
                        assert_eq!(gate.required_plan, crate::types::RequiredPlan::Team);
                    }
                    (None, Ok(())) => {}
                    (None | Some("future_plan"), Err(error))
                        if error.is_sessions_manager_not_served() => {}
                    (plan, result) => {
                        panic!("unexpected serverless result for {plan:?}: {result:?}")
                    }
                }
            }
        }
    }

    /// A `mirror` or `off` session needs share links through the operator. Against an operator
    /// without them, it must be refused before it starts, or its link would serve the target's
    /// responses.
    #[rstest]
    #[case::steal_on_an_older_operator(IncomingMode::Steal, &["LocalShare"], None)]
    #[case::mirror_on_an_older_operator(
        IncomingMode::Mirror,
        &["LocalShare"],
        Some(NewOperatorFeature::LocalShareViaOperator)
    )]
    #[case::off_on_an_older_operator(
        IncomingMode::Off,
        &["LocalShare"],
        Some(NewOperatorFeature::LocalShareViaOperator)
    )]
    #[case::off_through_the_operator(
        IncomingMode::Off,
        &["LocalShare", "LocalShareViaOperator"],
        None
    )]
    #[case::steal_without_share_links(IncomingMode::Steal, &[], Some(NewOperatorFeature::LocalShare))]
    #[tokio::test]
    async fn sharing_a_session_that_does_not_steal_needs_delivery_through_the_operator(
        #[case] mode: IncomingMode,
        #[case] supported_features: &[&str],
        #[case] missing_feature: Option<NewOperatorFeature>,
    ) {
        let config = Config::new("http://127.0.0.1:9669".parse().unwrap());
        let api = OperatorApi {
            client: kube::Client::try_from(config.clone()).unwrap(),
            cluster_url: config.cluster_url.to_string(),
            client_cert: NoClientCert {
                base_config: config,
            },
            operator: serde_json::from_value(serde_json::json!({
                "apiVersion": "operator.metalbear.co/v1",
                "kind": "MirrordOperator",
                "metadata": {"name": "operator"},
                "spec": {
                    "operator_version": "3.296.0",
                    "default_namespace": "default",
                    "supported_features": supported_features,
                    "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
                }
            }))
            .unwrap(),
            kube_context: None,
            machine_id: None,
            login_url: None,
        };
        let mut layer_config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .unwrap();
        layer_config.share = true;
        layer_config.feature.network.incoming.mode = mode;

        match (api.check_share_support(&layer_config), missing_feature) {
            (Ok(()), None) => {}
            (Err(OperatorApiError::UnsupportedFeature { feature, .. }), Some(missing))
                if feature == missing => {}
            (result, missing) => {
                panic!("expected {missing:?} to be the missing feature, got {result:?}")
            }
        }
    }

    #[test]
    fn baggage_is_added_to_base_operator_client() {
        let mut config = Config::new("https://127.0.0.1:9669".parse().unwrap());
        let baggage = HeaderValue::from_static("mirrord-session=cor-1671");

        add_baggage_header(&mut config, baggage.to_str().ok()).unwrap();

        assert!(
            config
                .headers
                .contains(&(HeaderName::from_static(BAGGAGE_HEADER), baggage,))
        );
    }

    #[test]
    fn invalid_baggage_is_rejected() {
        let mut config = Config::new("https://127.0.0.1:9669".parse().unwrap());

        assert!(add_baggage_header(&mut config, Some("invalid\nvalue")).is_err());
    }

    /// A test case for the [`target_connect_url`] test.
    ///
    /// We have a lot of parameters for that case, and without this struct it's hard to
    /// see which parameter is which.
    #[derive(Debug)]
    struct TargetConnectUrlTestCase {
        use_proxy: bool,
        target: ResolvedTarget<true>,
        concurrent_steal: ConcurrentSteal,
        profile: Option<&'static str>,
        kafka_splits: HashMap<&'static str, BTreeMap<String, String>>,
        rmq_splits: HashMap<&'static str, BTreeMap<String, String>>,
        gcp_pubsub_splits: HashMap<&'static str, BTreeMap<String, String>>,
        sqs_splits: HashMap<&'static str, BTreeMap<String, String>>,
        sqs_jq_filters: HashMap<&'static str, &'static str>,
        branch_db_names: BranchDbNames,
        session_ci_info: Option<SessionCiInfo>,
        key: Option<&'static str>,
        expected: &'static str,
    }

    impl Default for TargetConnectUrlTestCase {
        fn default() -> Self {
            Self {
                use_proxy: Default::default(),
                target: ResolvedTarget::Deployment(ResolvedResource {
                    resource: Deployment {
                        metadata: ObjectMeta {
                            name: Some("py-serv-deployment".into()),
                            namespace: Some("default".into()),
                            ..Default::default()
                        },
                        spec: None,
                        status: None,
                    }
                    .into(),
                    container: None,
                }),
                concurrent_steal: Default::default(),
                profile: None,
                kafka_splits: Default::default(),
                rmq_splits: Default::default(),
                gcp_pubsub_splits: Default::default(),
                sqs_splits: Default::default(),
                sqs_jq_filters: Default::default(),
                branch_db_names: Default::default(),
                session_ci_info: Default::default(),
                key: Default::default(),
                expected: Default::default(),
            }
        }
    }

    fn deployment_with_container() -> ResolvedTarget<true> {
        ResolvedTarget::Deployment(ResolvedResource {
            resource: Deployment {
                metadata: ObjectMeta {
                    name: Some("py-serv-deployment".into()),
                    namespace: Some("default".into()),
                    ..Default::default()
                },
                spec: None,
                status: None,
            }
            .into(),
            container: Some("py-serv".into()),
        })
    }

    /// Verifies that [`OperatorApi::target_connect_url`] produces expected URLs.
    ///
    /// These URLs should not change for backward compatibility.
    #[rstest]
    #[case::deployment_no_container_no_proxy(
        TargetConnectUrlTestCase{
            expected: "/apis/operator.metalbear.co/v1/namespaces/default/targets/deployment.py-serv-deployment?connect=true&on_concurrent_steal=abort",
            ..Default::default()
        }
    )]
    #[case::deployment_no_container_proxy(
        TargetConnectUrlTestCase{
            use_proxy: true,
            key: Some("my-key"),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment?connect=true&on_concurrent_steal=abort&key=my-key",
            ..Default::default()
        }
    )]
    #[case::deployment_container_no_proxy(
        TargetConnectUrlTestCase{
            target: deployment_with_container(),
            expected: "/apis/operator.metalbear.co/v1/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv?connect=true&on_concurrent_steal=abort",
            ..Default::default()
        }
    )]
    #[case::deployment_container_proxy_key(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            key: Some("auth-token-123"),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv?connect=true&on_concurrent_steal=abort&key=auth-token-123",
            ..Default::default()
        }
    )]
    #[case::deployment_container_proxy_profile(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            profile: Some("no-steal"),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv?connect=true&on_concurrent_steal=abort&profile=no-steal",
            ..Default::default()
        }
    )]
    #[case::deployment_container_proxy_profile_escape(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            profile: Some("/should?be&escaped"),
            key: Some("key-value"),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv?connect=true&on_concurrent_steal=abort&profile=%2Fshould%3Fbe%26escaped&key=key-value",
            ..Default::default()
        }
    )]
    #[case::deployment_container_proxy_kafka_splits(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            kafka_splits: HashMap::from([(
                "topic-id",
                BTreeMap::from([
                    ("header-1".to_owned(), "filter-1".to_owned()),
                    ("header-2".to_owned(), "filter-2".to_owned()),
                ]),
            )]),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv\
        ?connect=true&on_concurrent_steal=abort&kafka_splits=%7B%22topic-id%22%3A%7B%22header-1%22%3A%22filter-1%22%2C%22header-2%22%3A%22filter-2%22%7D%7D",
            ..Default::default()
        }
    )]
    #[case::deployment_container_proxy_rmq_splits(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            rmq_splits: HashMap::from([(
                "topic-id",
                BTreeMap::from([
                    ("header-1".to_owned(), "filter-1".to_owned()),
                    ("header-2".to_owned(), "filter-2".to_owned()),
                ]),
            )]),
            key: Some("sqs-key"),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv\
            ?connect=true&on_concurrent_steal=abort&rmq_splits=%7B%22topic-id%22%3A%7B%22header-1%22%3A%22filter-1%22%2C%22header-2%22%3A%22filter-2%22%7D%7D&key=sqs-key",
            ..Default::default()
        }
    )]
    #[case::deployment_container_proxy_sqs_splits(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            sqs_splits: HashMap::from([(
                "topic-id",
                BTreeMap::from([
                    ("header-1".to_owned(), "filter-1".to_owned()),
                    ("header-2".to_owned(), "filter-2".to_owned()),
                ]),
            )]),
            key: Some("sqs-key"),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv\
            ?connect=true&on_concurrent_steal=abort&sqs_splits=%7B%22topic-id%22%3A%7B%22header-1%22%3A%22filter-1%22%2C%22header-2%22%3A%22filter-2%22%7D%7D&key=sqs-key",
            ..Default::default()
        }
    )]
    #[case::sqs_splits_and_sqs_jq_filters(
        TargetConnectUrlTestCase{
            sqs_splits: HashMap::from([(
                "some-topic-id",
                BTreeMap::from([
                    ("header-1".to_owned(), "filter-1".to_owned()),
                    ("header-2".to_owned(), "filter-2".to_owned()),
                ]),
            )]),
            sqs_jq_filters: HashMap::from([(
                "some-topic-id",
                r#".message_body | fromjson | .user_id | test("^(cookie|\\d+)$")"#
            )]),
            expected: "/apis/operator.metalbear.co/v1/namespaces/default/targets/\
            deployment.py-serv-deployment?connect=true&on_concurrent_steal=abort\
            &sqs_splits=%7B%22some-topic-id%22%3A%7B%22header-1%22%3A%22filter-1%22%2C%22\
            header-2%22%3A%22filter-2%22%7D%7D&sqs_jq_filters=%7B%22some-topic-id%22%3A%22\
            .message_body+%7C+fromjson+%7C+.user_id+%7C+test%28%5C%22%5E%28cookie%7C%5C%5C%5C%5Cd%2B%29%24%5C%22%29%22%7D",
            ..Default::default()
        }
    )]
    #[case::deployment_container_proxy_branch_dbs(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            branch_db_names: BranchDbNames {
                pg: vec!["pg-branch-1".into()],
                mysql: vec!["mysql-branch-1".into()],
                mariadb: vec![],
                mongodb: vec![],
                mssql: vec![],
                redis: vec![],
                dynamodb: vec![],
                spanner: vec![],
                clickhouse: vec![],
                cockroachdb: vec![],
                generic: vec![],
                s3: vec![],
                turbopuffer: vec![],
                connection_sources: BTreeMap::new(),
            },
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv\
            ?connect=true&on_concurrent_steal=abort\
            &mysql_branch_names=%5B%22mysql-branch-1%22%5D\
            &pg_branch_names=%5B%22pg-branch-1%22%5D",
            ..Default::default()
        }
    )]
    #[case::deployment_no_container_no_proxy_with_session_ci_info(
        TargetConnectUrlTestCase{
            session_ci_info: Some(SessionCiInfo {
                provider: Some("Krzysztof".into()),
                environment: Some("Kresy".into()),
                pipeline: Some("Wschodnie".into()),
                triggered_by: Some("Kononowicz".into())
            }),
            key: Some("ci-key-123"),
            expected: "/apis/operator.metalbear.co/v1/namespaces/default/targets/deployment.py-serv-deployment?connect=true&on_concurrent_steal=abort&session_ci_info=%7B%22provider%22%3A%22Krzysztof%22%2C%22environment%22%3A%22Kresy%22%2C%22pipeline%22%3A%22Wschodnie%22%2C%22triggeredBy%22%3A%22Kononowicz%22%7D&key=ci-key-123",
            ..Default::default()
        }
    )]
    #[case::deployment_with_key_none(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv?connect=true&on_concurrent_steal=abort",
            ..Default::default()
        }
    )]
    #[case::deployment_with_key_special_chars(
        TargetConnectUrlTestCase{
            use_proxy: true,
            target: deployment_with_container(),
            key: Some("key/with?special&chars=value"),
            expected: "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.py-serv-deployment.container.py-serv?connect=true&on_concurrent_steal=abort&key=key%2Fwith%3Fspecial%26chars%3Dvalue",
            ..Default::default()
        }
    )]
    #[test]
    fn target_connect_url(
        #[case] TargetConnectUrlTestCase {
            use_proxy,
            target,
            concurrent_steal,
            profile,
            kafka_splits,
            rmq_splits,
            gcp_pubsub_splits,
            sqs_splits,
            sqs_jq_filters,
            branch_db_names,
            session_ci_info,
            key,
            expected,
        }: TargetConnectUrlTestCase,
    ) {
        let kafka_splits = kafka_splits
            .iter()
            .map(|(topic_id, filters)| (*topic_id, filters))
            .collect();

        let rmq_splits = rmq_splits
            .iter()
            .map(|(topic_id, filters)| (*topic_id, filters))
            .collect();

        let gcp_pubsub_splits = gcp_pubsub_splits
            .iter()
            .map(|(topic_id, filters)| (*topic_id, filters))
            .collect();

        let sqs_splits = sqs_splits
            .iter()
            .map(|(topic_id, filters)| (*topic_id, filters))
            .collect();

        let params = ConnectParams {
            local_share: None,
            connect: true,
            on_concurrent_steal: Some(concurrent_steal),
            profile,
            label_target: None,
            kafka_splits,
            kafka_jq_filters: Default::default(),
            kafka_protobuf_decoding: Default::default(),
            rmq_splits,
            rmq_jq_filters: Default::default(),
            gcp_pubsub_splits,
            sqs_splits,
            sqs_jq_filters,
            gcp_pubsub_jq_filters: Default::default(),
            branch_name: None,
            pg_branch_names: branch_db_names.pg,
            mysql_branch_names: branch_db_names.mysql,
            mongodb_branch_names: branch_db_names.mongodb,
            branch_db_names: Vec::new(),
            branch_connection_sources: Default::default(),
            session_ci_info,
            is_default_cluster: None,
            sqs_output_queues: Default::default(),
            rmq_output_queues: Default::default(),
            azure_service_bus_splits: Default::default(),
            azure_service_bus_jq_filters: Default::default(),
            redis_pubsub_splits: Default::default(),
            redis_pubsub_jq_filters: Default::default(),
            temporal_splits: Default::default(),
            temporal_jq_filters: Default::default(),
            bullmq_splits: Default::default(),
            bullmq_jq_filters: Default::default(),
            nats_splits: Default::default(),
            nats_jq_filters: Default::default(),
            nats_pubsub_splits: Default::default(),
            nats_pubsub_jq_filters: Default::default(),
            queue_filters: Default::default(),
            up_session_info: None,
            multi_cluster: None,
            output_tmp_resources: Default::default(),
            key,
            header_filter: None,
            startup_retry: None,
            queue_modes: Default::default(),
            kafka_branch: false,
            kafka_branch_elsewhere: false,
        };

        let produced = OperatorApi::target_connect_url(use_proxy, &target, &params);
        assert_eq!(produced, expected)
    }

    /// Verifies that [`OperatorApi::target_connect_url_from_config`] produces expected URLs.
    ///
    /// These URLs should not change for backward compatibility.
    #[rstest]
    #[case::deployment_no_container_no_proxy(
        false,
        mirrord_config::target::Target::Deployment(
            mirrord_config::target::deployment::DeploymentTarget{
            deployment: "my-deployment".into(),
            container: None,
                }
        ),
        "my-namespace",
        None,
        "/apis/operator.metalbear.co/v1/namespaces/my-namespace/targets/deployment.my-deployment?connect=true&on_concurrent_steal=abort"
    )]
    #[case::deployment_with_container_no_proxy(
        false,
        mirrord_config::target::Target::Deployment(
            mirrord_config::target::deployment::DeploymentTarget{
            deployment: "my-deployment".into(),
            container: Some("my-container".into()),
                }
        ),
        "my-namespace",
        Some("auth-key-456"),
        "/apis/operator.metalbear.co/v1/namespaces/my-namespace/targets/deployment.my-deployment.container.my-container?connect=true&on_concurrent_steal=abort&key=auth-key-456"
    )]
    #[case::deployment_with_container_proxy(
        true,
        mirrord_config::target::Target::Deployment(
            mirrord_config::target::deployment::DeploymentTarget{
            deployment: "my-deployment".into(),
            container: Some("my-container".into()),
                }
        ),
        "my-namespace",
        None,
        "/apis/operator.metalbear.co/v1/proxy/namespaces/my-namespace/targets/deployment.my-deployment.container.my-container?connect=true&on_concurrent_steal=abort"
    )]
    #[case::targetless_no_proxy(
        false,
        mirrord_config::target::Target::Targetless,
        "default",
        Some("targetless-key"),
        "/apis/operator.metalbear.co/v1/namespaces/default/targets/targetless?connect=true&on_concurrent_steal=abort&key=targetless-key"
    )]
    #[case::targetless_proxy(
        true,
        mirrord_config::target::Target::Targetless,
        "default",
        None,
        "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/targetless?connect=true&on_concurrent_steal=abort"
    )]
    #[case::pod_no_proxy(
        false,
        mirrord_config::target::Target::Pod(mirrord_config::target::pod::PodTarget{
            pod: "my-pod".into(),
            container: None,
            }),
        "test-ns",
        Some("pod-access-key"),
        "/apis/operator.metalbear.co/v1/namespaces/test-ns/targets/pod.my-pod?connect=true&on_concurrent_steal=abort&key=pod-access-key"
    )]
    #[case::deployment_with_key_none(
        true,
        mirrord_config::target::Target::Deployment(
            mirrord_config::target::deployment::DeploymentTarget{
            deployment: "test-deployment".into(),
            container: Some("test-container".into()),
                }
        ),
        "default",
        None,
        "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.test-deployment.container.test-container?connect=true&on_concurrent_steal=abort"
    )]
    #[case::deployment_with_key_special_chars(
        true,
        mirrord_config::target::Target::Deployment(
            mirrord_config::target::deployment::DeploymentTarget{
            deployment: "test-deployment".into(),
            container: Some("test-container".into()),
                }
        ),
        "default",
        Some("key/with?special&chars=value"),
        "/apis/operator.metalbear.co/v1/proxy/namespaces/default/targets/deployment.test-deployment.container.test-container?connect=true&on_concurrent_steal=abort&key=key%2Fwith%3Fspecial%26chars%3Dvalue"
    )]
    #[test]
    fn target_connect_url_from_config(
        #[case] use_proxy: bool,
        #[case] target: mirrord_config::target::Target,
        #[case] namespace: &str,
        #[case] key: Option<&str>,
        #[case] expected: &str,
    ) {
        let params = ConnectParams {
            local_share: None,
            connect: true,
            on_concurrent_steal: Some(ConcurrentSteal::Abort),
            profile: None,
            label_target: None,
            kafka_splits: Default::default(),
            kafka_jq_filters: Default::default(),
            kafka_protobuf_decoding: Default::default(),
            rmq_splits: Default::default(),
            rmq_jq_filters: Default::default(),
            gcp_pubsub_splits: Default::default(),
            sqs_splits: Default::default(),
            sqs_jq_filters: Default::default(),
            gcp_pubsub_jq_filters: Default::default(),
            branch_name: None,
            pg_branch_names: Default::default(),
            mysql_branch_names: Default::default(),
            mongodb_branch_names: Default::default(),
            branch_db_names: Default::default(),
            branch_connection_sources: Default::default(),
            session_ci_info: None,
            is_default_cluster: None,
            sqs_output_queues: Default::default(),
            rmq_output_queues: Default::default(),
            azure_service_bus_splits: Default::default(),
            azure_service_bus_jq_filters: Default::default(),
            redis_pubsub_splits: Default::default(),
            redis_pubsub_jq_filters: Default::default(),
            temporal_splits: Default::default(),
            temporal_jq_filters: Default::default(),
            bullmq_splits: Default::default(),
            bullmq_jq_filters: Default::default(),
            nats_splits: Default::default(),
            nats_jq_filters: Default::default(),
            nats_pubsub_splits: Default::default(),
            nats_pubsub_jq_filters: Default::default(),
            queue_filters: Default::default(),
            up_session_info: None,
            multi_cluster: None,
            output_tmp_resources: Default::default(),
            key,
            header_filter: None,
            startup_retry: None,
            queue_modes: Default::default(),
            kafka_branch: false,
            kafka_branch_elsewhere: false,
        };
        let produced =
            OperatorApi::target_connect_url_from_config(use_proxy, &target, namespace, &params);
        assert_eq!(produced, expected)
    }

    /// Verifies which session keys make it into the [`CopyTargetSpec`]: user-provided keys are
    /// stamped into the spec, auto-generated ones are left out so a fresh run (with a fresh
    /// generated key) can still reuse an existing copy - reuse matches on spec equality.
    ///
    /// [`CopyTargetSpec`]: crate::crd::copy_target::CopyTargetSpec
    #[test]
    fn copy_target_spec_session_key_policy() {
        let mut ctx = ConfigContext::default().strict_env(true);
        let mut layer_config = LayerFileConfig::default()
            .generate_config(&mut ctx)
            .expect("default config generates");

        layer_config.key = EnvKey::Generated("run-specific-key".to_owned());
        let spec = OperatorApi::copy_target_spec(&layer_config, false);
        assert_eq!(spec.session_key, None);

        layer_config.key = EnvKey::Provided("user-key".to_owned());
        let spec = OperatorApi::copy_target_spec(&layer_config, false);
        assert_eq!(spec.session_key.as_deref(), Some("user-key"));

        // The invariant `try_reuse_copy_target` relies on: same config, same spec.
        assert_eq!(spec, OperatorApi::copy_target_spec(&layer_config, false));
    }

    /// Under a login the client goes to the operator's URL with the login token, and the
    /// kubeconfig the config names is never opened: here it does not even exist.
    #[test]
    fn login_client_config_uses_the_operator_url_and_leaves_the_kubeconfig_alone() {
        let mut ctx = ConfigContext::default().strict_env(true);
        let mut layer_config = LayerFileConfig::default()
            .generate_config(&mut ctx)
            .expect("default config generates");
        layer_config.kubeconfig = Some("/nonexistent/kubeconfig".to_owned());
        layer_config.kube_context = Some("nowhere".to_owned());
        layer_config.accept_invalid_certificates = Some(true);
        let login = OperatorLogin {
            url: "https://mirrord.corp.example.com".to_owned(),
            token: "secret-token".to_owned().into(),
            username: "dev@corp.example.com".to_owned(),
            account: "dev@corp.example.com".to_owned(),
            expires_at: Utc::now() + chrono::TimeDelta::hours(1),
        };

        let config = OperatorApi::<NoClientCert>::login_client_config(&layer_config, &login)
            .expect("a valid login URL builds a client config");

        assert_eq!(
            config.cluster_url.to_string(),
            "https://mirrord.corp.example.com/"
        );
        assert!(
            config.auth_info.token.is_some(),
            "the login token is the bearer token"
        );
        assert!(config.accept_invalid_certs);
        assert!(
            !config.default_retry,
            "startup_retry stays the only retry under a login too"
        );
    }

    /// Answers like a cluster whose operator `APIService` has no endpoints: 503 for the operator
    /// object, 404 for its group's discovery. Counts the requests for the operator object.
    async fn serve_unavailable_operator(
        listener: TcpListener,
        operator_requests: Arc<AtomicUsize>,
    ) {
        while let Ok((mut stream, _)) = listener.accept().await {
            let operator_requests = operator_requests.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                while request.windows(4).all(|window| window != b"\r\n\r\n") {
                    if let Ok(0) | Err(_) = stream.read_buf(&mut request).await {
                        return;
                    }
                }

                let path = String::from_utf8_lossy(&request)
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let (status, reason) = if path.starts_with("/apis/operator.metalbear.co/v1/") {
                    operator_requests.fetch_add(1, Ordering::SeqCst);
                    (503, "ServiceUnavailable")
                } else {
                    (404, "NotFound")
                };
                let body = serde_json::json!({
                    "kind": "Status",
                    "apiVersion": "v1",
                    "metadata": {},
                    "status": "Failure",
                    "message": reason,
                    "reason": reason,
                    "code": status,
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    }

    /// An operator the cluster answers 503 for (its `APIService` has no endpoints) costs one round
    /// of `startup_retry`, not minutes: `try_new` asks for it `max_retries + 1` times, then finds
    /// its group isn't served and reports no operator.
    #[tokio::test]
    async fn an_unavailable_operator_is_asked_for_only_as_often_as_startup_retry_allows() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free local port");
        let address = listener
            .local_addr()
            .expect("a bound listener has an address");
        let operator_requests = Arc::new(AtomicUsize::new(0));
        tokio::spawn(serve_unavailable_operator(
            listener,
            operator_requests.clone(),
        ));

        let mut kubeconfig = tempfile::NamedTempFile::new().expect("a temp kubeconfig");
        write!(
            kubeconfig,
            "apiVersion: v1\nkind: Config\ncurrent-context: fake\n\
             clusters: [{{name: fake, cluster: {{server: 'http://{address}'}}}}]\n\
             contexts: [{{name: fake, context: {{cluster: fake, user: fake}}}}]\n\
             users: [{{name: fake, user: {{token: fake}}}}]\n"
        )
        .expect("the kubeconfig is written");

        let mut ctx = ConfigContext::default().strict_env(true);
        let mut layer_config = LayerFileConfig::default()
            .generate_config(&mut ctx)
            .expect("default config generates");
        layer_config.kubeconfig = Some(kubeconfig.path().to_string_lossy().into_owned());
        layer_config.startup_retry = StartupRetryConfig {
            min_ms: 1,
            max_ms: 5,
            max_retries: 2,
        };

        let found = tokio::time::timeout(
            Duration::from_secs(30),
            OperatorApi::try_new(&layer_config, &mut NullReporter::default(), &NullProgress),
        )
        .await
        .expect("with `startup_retry` as the only retry, the lookup ends long before 30 s")
        .expect("a 503, then a group discovery 404, means no operator, not an error");

        assert!(found.is_none(), "the operator's group isn't served");
        assert_eq!(
            operator_requests.load(Ordering::SeqCst),
            3,
            "2 retries allowed, so the operator is asked for 3 times and no more"
        );
    }

    #[test]
    fn auto_disable_drops_all_rmq_when_unsupported() {
        let wildcard =
            SplitQueuesConfig::all_wildcard_default_mode(&EnvKey::Provided("session".to_owned()));

        let filtered =
            disable_unsupported_auto_splits(&wildcard, &[]).expect("RMQ splits should be dropped");

        assert_eq!(filtered.of_kind(QueueKind::Rmq).count(), 0);
        assert_eq!(filtered.splits().len(), wildcard.splits().len() - 1);
        // Every other broker is left alone.
        for kind in [QueueKind::Sqs, QueueKind::Kafka, QueueKind::BullMq] {
            assert_eq!(
                filtered
                    .of_kind(kind)
                    .filter(|split| split.jq_filter.is_some())
                    .count(),
                1
            );
        }
    }

    /// Header-filter-only entries serialize exactly like the pre-jq shape, so operators without
    /// jq support still read and honor them - they must be kept.
    #[test]
    fn auto_disable_keeps_message_filter_rmq() {
        let config = SplitQueuesConfig::from_splits([QueueSplit {
            message_filter: Some([("region".to_owned(), "^eu".to_owned())].into()),
            ..QueueSplit::new("orders", QueueKind::Rmq)
        }]);

        assert_eq!(disable_unsupported_auto_splits(&config, &[]), None);
    }

    /// An RMQ entry with no filter at all serializes without the `message_filter` field the old
    /// shape requires, so old operators cannot read it either - dropped like jq entries.
    #[test]
    fn auto_disable_drops_filterless_rmq() {
        let config = SplitQueuesConfig::from_splits([QueueSplit::new("orders", QueueKind::Rmq)]);

        let filtered = disable_unsupported_auto_splits(&config, &[])
            .expect("filterless RMQ splits should be dropped");

        assert_eq!(filtered.of_kind(QueueKind::Rmq).count(), 0);
    }

    #[test]
    fn auto_disable_noop_when_jq_supported() {
        let wildcard =
            SplitQueuesConfig::all_wildcard_default_mode(&EnvKey::Provided("session".to_owned()));

        let filtered = disable_unsupported_auto_splits(
            &wildcard,
            &[NewOperatorFeature::RmqQueueSplittingWithJqFilter],
        );

        assert_eq!(filtered, None);
    }

    /// Without any RMQ entries there is nothing to disable, and the caller must not warn.
    #[test]
    fn auto_disable_noop_without_rmq_entries() {
        let config = SplitQueuesConfig::from_splits([QueueSplit {
            jq_filter: Some(".Body".to_owned()),
            ..QueueSplit::new("orders", QueueKind::Sqs)
        }]);

        assert_eq!(disable_unsupported_auto_splits(&config, &[]), None);
    }

    /// A connect's params carry the client's `startup_retry` only to an operator that takes the
    /// params in a header: in an older operator's query string its percent-encoded JSON would
    /// fail every connect behind a proxy that refuses such a query, as GKE Connect Gateway does.
    #[rstest]
    #[case::query_only(&[], false)]
    #[case::header(&["ConnectParamsInHeader"], true)]
    #[tokio::test]
    async fn startup_retry_goes_only_to_an_operator_taking_params_in_a_header(
        #[case] features: &[&str],
        #[case] sent: bool,
    ) {
        let spec = serde_json::from_value(serde_json::json!({
            "operator_version": "3.240.0",
            "default_namespace": "default",
            "supported_features": features,
            "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
        }))
        .unwrap();
        let api = OperatorApi {
            client: Client::new(
                tower_test::mock::pair::<Request<Body>, Response<Body>>().0,
                "default",
            ),
            client_cert: NoClientCert {
                base_config: Config::new("https://127.0.0.1:9669".parse().unwrap()),
            },
            operator: MirrordOperatorCrd::new("operator", spec),
            kube_context: None,
            machine_id: None,
            login_url: None,
            cluster_url: "https://127.0.0.1:9669/".to_owned(),
        };
        let config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .expect("default config generates");

        let mut params =
            ConnectParams::new(&config, None, BranchDbNames::default(), None, None, "key");
        params.startup_retry = api.connect_startup_retry(&config);
        let params = params.to_string();

        let params: HashMap<String, String> =
            serde_urlencoded::from_str(&params).expect("the params are a query string");
        assert_eq!(params.contains_key("startup_retry"), sent, "{params:?}");
    }

    /// A session as the CLI hands it to the intproxy.
    fn handed_off_session() -> OperatorSession {
        serde_json::from_str(
            r#"{
                "id": 1,
                "connect_url": "/apis/operator.metalbear.co/v1/namespaces/default/targets/deployment.app?connect=true",
                "client_cert": "-----BEGIN CERTIFICATE-----\r\nMIICGTCCAcmgAwIBAgIBATAHBgMrZXAFADBwMUIwQAYDVQQDDDlUaGUgTWljaGHF\r\ngiBTbW9sYXJlayBPcmdhbml6YXRpb25gcyBUZWFtcyBMaWNlbnNlIChUcmlhbCkx\r\nKjAoBgNVBAoMIVRoZSBNaWNoYcWCIFNtb2xhcmVrIE9yZ2FuaXphdGlvbjAeFw0y\r\nNDAyMDgxNTUwNDFaFw0yNDEyMjQwMDAwMDBaMBsxGTAXBgNVBAMMEHJheno0Nzgw\r\nLW1hY2hpbmUwLDAHBgMrZW4FAAMhAAfxTouyk5L5lB3eFwC5Rg9iI4KmQaFpnGVM\r\n2sYpv9HOo4HYMIHVMIHSBhcvbWV0YWxiZWFyL2xpY2Vuc2UvaW5mbwEB/wSBs3si\r\ndHlwZSI6InRlYW1zIiwibWF4X3NlYXRzIjpudWxsLCJzdWJzY3JpcHRpb25faWQi\r\nOiJmMWIxZDI2ZS02NGQzLTQ4YjYtYjVkMi05MzAxMzAwNWE3MmUiLCJvcmdhbml6\r\nYXRpb25faWQiOiIzNTdhZmE4MS0yN2QxLTQ3YjEtYTFiYS1hYzM1ZjlhM2MyNjMi\r\nLCJ0cmlhbCI6dHJ1ZSwidmVyc2lvbiI6IjMuNzMuMCJ9MAcGAytlcAUAA0EAJbbo\r\nu42KnHJBbPMYspMdv9ZdTQMixJgQUheNEs/o4+XfwgYOaRjCVQTzYs1m9f720WQ9\r\n4J04GdQvcu7B/oTgDQ==\r\n-----END CERTIFICATE-----\r\n",
                "operator_license_fingerprint": null,
                "operator_version": "3.296.0",
                "operator_protocol_version": null,
                "allow_reconnect": true,
                "traceparent": null,
                "baggage": null
            }"#,
        )
        .expect("the session the CLI hands to the intproxy decodes")
    }

    /// The operator resolves the target of a session under an operator login, but the session
    /// must still carry the target's namespace, or [`SessionShareReader`](super::SessionShareReader)
    /// refuses to read its share link, and `mirrord exec --share` fails after connecting.
    #[rstest]
    #[case::steal(IncomingMode::Steal)]
    #[case::off(IncomingMode::Off)]
    #[tokio::test]
    async fn shared_session_under_a_login_keeps_its_target_namespace(#[case] mode: IncomingMode) {
        let spec = serde_json::from_value(serde_json::json!({
            "operator_version": "3.296.0",
            "default_namespace": "default",
            "supported_features": ["LocalShare", "LocalShareViaOperator"],
            "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
        }))
        .unwrap();
        let api = OperatorApi {
            client: Client::new(
                tower_test::mock::pair::<Request<Body>, Response<Body>>().0,
                "default",
            ),
            client_cert: PreparedClientCert {
                cert: handed_off_session().client_cert,
            },
            operator: MirrordOperatorCrd::new("operator", spec),
            kube_context: None,
            machine_id: None,
            login_url: Some("https://operator.example.com".to_owned()),
            cluster_url: "https://operator.example.com/".to_owned(),
        };
        let mut layer_config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .unwrap();
        layer_config.share = true;
        layer_config.target.path = Some("deployment/app".parse().unwrap());
        layer_config.target.namespace = Some("staging".to_owned());
        layer_config.feature.network.incoming.mode = mode;

        let session = api
            .prepare_multi_cluster_session(&mut layer_config, &NullProgress, None, None, None)
            .await
            .expect("the shared session is prepared");

        assert_eq!(session.namespace.as_deref(), Some("staging"));
    }

    /// Only a session the intproxy marked sends [`SHARE_SINK_HEADER`]. A mark on every connection
    /// would let the operator pick one that can't answer visitors.
    #[rstest]
    #[case::marked_by_the_intproxy(true)]
    #[case::unmarked(false)]
    #[tokio::test]
    async fn only_a_marked_session_connects_as_the_share_sink(#[case] marked: bool) {
        let mut session = handed_off_session();
        if marked {
            session.mark_share_sink();
        }
        let (service, mut handle) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        let client = Client::new(service, "default");

        let (result, request) = tokio::join!(
            OperatorApi::<PreparedClientCert>::connect_target(&client, &session),
            async {
                let (request, send) = handle
                    .next_request()
                    .await
                    .expect("the connect request reaches the cluster");
                send.send_response(
                    Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .body(Body::empty())
                        .unwrap(),
                );
                request
            },
        );

        assert!(result.is_err(), "the cluster refused the upgrade");
        let expected = marked.then(|| HeaderValue::from_static("true"));
        assert_eq!(request.headers().get(SHARE_SINK_HEADER), expected.as_ref());
    }

    const NAMESPACED_CREDENTIALS: &str =
        "/apis/operator.metalbear.co/v1/namespaces/team/branchcredentials";
    const CLUSTER_CREDENTIALS: &str = "/apis/operator.metalbear.co/v1/branchcredentials";

    /// Exercises the production request through a local Teleport connected to staging.
    /// The reproduction harness owns the temporary namespace and cleans up the Secret.
    #[tokio::test]
    #[ignore = "requires the branchcredentials staging/Teleport reproduction harness"]
    async fn credential_secret_through_staging_teleport() {
        let namespace = std::env::var("BRANCHCREDENTIALS_TEST_NAMESPACE").unwrap();
        assert!(namespace.starts_with("branchcreds-repro-"));
        let config = Config::infer().await.unwrap();
        assert_eq!(config.cluster_url.host(), Some("localhost"));
        let client = Client::try_from(config.clone()).unwrap();
        let spec = serde_json::from_value(serde_json::json!({
            "operator_version": "3.219.0",
            "default_namespace": "default",
            "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
        }))
        .unwrap();
        let api = OperatorApi {
            client,
            cluster_url: config.cluster_url.to_string(),
            client_cert: NoClientCert {
                base_config: config,
            },
            operator: MirrordOperatorCrd::new("operator", spec),
            kube_context: None,
            machine_id: None,
            login_url: None,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            api.create_credential_secret(
                &namespace,
                "client-test",
                HashMap::from([("DATABASE_NAME".to_owned(), "test_database".to_owned())]),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Credential creation through Teleport timed out after 60 seconds in namespace {namespace}"
            )
        })
        .unwrap_or_else(|error| {
            panic!(
                "Credential creation through Teleport failed in namespace {namespace}: {error}"
            )
        });
    }

    /// Only a 404 from the namespaced route sends the request on to the cluster-scoped route.
    #[rstest]
    #[case::served(StatusCode::OK, &[NAMESPACED_CREDENTIALS], true)]
    #[case::not_served(
        StatusCode::NOT_FOUND,
        &[NAMESPACED_CREDENTIALS, CLUSTER_CREDENTIALS],
        true,
    )]
    #[case::forbidden(StatusCode::FORBIDDEN, &[NAMESPACED_CREDENTIALS], false)]
    #[tokio::test]
    async fn credential_secret_falls_back_only_without_namespaced_route(
        #[case] namespaced_status: StatusCode,
        #[case] expected_paths: &[&str],
        #[case] succeeds: bool,
        #[values(false, true)] typed_response: bool,
    ) {
        let (service, mut handle) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        let spec = serde_json::from_value(serde_json::json!({
            "operator_version": "3.218.0",
            "default_namespace": "default",
            "license": {"name": "test", "organization": "test", "expire_at": "2099-01-01"}
        }))
        .unwrap();
        let api = OperatorApi {
            client: Client::new(service, "default"),
            client_cert: NoClientCert {
                base_config: Config::new("https://127.0.0.1:9669".parse().unwrap()),
            },
            operator: MirrordOperatorCrd::new("operator", spec),
            kube_context: None,
            machine_id: None,
            login_url: None,
            cluster_url: "https://127.0.0.1:9669/".to_owned(),
        };

        let values = HashMap::from([("password".to_owned(), "secret".to_owned())]);
        let mut paths = Vec::new();
        let mut bodies = Vec::new();
        let result = tokio::select! {
            result = api.create_credential_secret("team", "branch", values) => result,
            () = async {
                while let Some((request, send)) = handle.next_request().await {
                    let path = request.uri().path().to_owned();
                    let status = if path == NAMESPACED_CREDENTIALS {
                        namespaced_status
                    } else {
                        StatusCode::OK
                    };
                    let body = request.into_body().collect_bytes().await.unwrap();

                    paths.push(path);
                    bodies.push(serde_json::from_slice::<serde_json::Value>(&body).unwrap());
                    let response = if typed_response {
                        serde_json::json!({
                            "apiVersion": "operator.metalbear.co/v1",
                            "kind": "BranchCredential",
                            "metadata": {"name": "branch", "namespace": "team"},
                            "secret_name": "creds",
                        })
                    } else {
                        serde_json::json!({"secret_name": "creds"})
                    };
                    send.send_response(
                        Response::builder()
                            .status(status)
                            .body(Body::from(serde_json::to_vec(&response).unwrap()))
                            .unwrap(),
                    );
                }
            } => unreachable!("the mock service lives as long as the client"),
        };

        let expected_body = serde_json::json!({
            "apiVersion": "operator.metalbear.co/v1",
            "kind": "BranchCredential",
            "metadata": {"name": "branch", "namespace": "team"},
            "namespace": "team",
            "branch_id": "branch",
            "values": {"password": "secret"},
        });

        assert_eq!(paths, expected_paths);
        assert!(
            bodies.iter().all(|body| *body == expected_body),
            "{bodies:?}"
        );
        assert_eq!(result.is_ok(), succeeds, "{result:?}");
    }
}
