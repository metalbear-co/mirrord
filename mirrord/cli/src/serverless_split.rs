//! Queue splitting for serverless targets.
//!
//! No operator stands behind a serverless target, so the session asks the environment's resource
//! manager for its split over a connection of its own, through the sessions-manager. The CLI opens
//! it, waits until the service reads a temporary queue, and points the local application at the
//! session's queue ([`start`]). The split lasts as long as somebody holds the connection, so the
//! proxy that outlives the CLI takes it over ([`HeldSplit`]), within the grace period the
//! sessions-manager gives a session whose connection closed.

use std::{collections::HashMap, ops::Not, sync::Arc, time::Duration};

use mirrord_config::{
    LayerConfig,
    feature::split_queues::{QueueKind, QueueSplit},
    target::Target,
};
use mirrord_operator::crd::queue_filter::MessageFilter;
use mirrord_progress::Progress;
use mirrord_sessions_manager_client::{
    DirectTransport, ServiceScope, SessionsManagerClientError, SessionsManagerEndpoint,
    SplitClientMessage, SplitQueueKind, SplitQueueRequest, SplitRequest, SplitSessionSocket,
    SplitStatus, login_tokens,
};
use serde::{Deserialize, Serialize};
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    CliResult, MirrordCi,
    connection::{api_key_client, serverless_scope},
    data::StoredLogin,
    error::CliError,
};

/// Environment variable that carries the [`SplitSession`] as JSON from the CLI to the proxy that
/// holds it.
pub(crate) const SPLIT_SESSION_ENV: &str = "MIRRORD_SERVERLESS_SPLIT_SESSION";

/// How long the CLI waits until the service reads a temporary queue. Long enough for a platform
/// that replaces the service's tasks one at a time.
const READY_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long to wait before connecting again after the connection was lost.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// How long the end of the session waits for the sessions-manager to hear about it. Past it, the
/// split ends with the sessions-manager's grace period.
const END_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum ServerlessSplitError {
    #[error("No queue splitter is running for environment {environment}.")]
    #[diagnostic(help(
        "Ask your platform team to install it, or remove `feature.split_queues` from the mirrord \
         config."
    ))]
    NoResourceManager { environment: String },

    /// The resource manager's message, which is written for the developer.
    #[error("{0}")]
    Failed(String),

    #[error(
        "{service} didn't move to its split queue within {} minutes{}",
        READY_TIMEOUT.as_secs() / 60,
        .blocked.as_ref().map(|reason| format!(": {reason}")).unwrap_or_default(),
    )]
    #[diagnostic(help(
        "Check the deployment of {service} on its platform: its new tasks may fail to start."
    ))]
    Timeout {
        service: String,
        blocked: Option<String>,
    },

    #[error("failed to split the queues of the serverless target: {0}")]
    Connection(#[from] SessionsManagerClientError),

    #[error("failed to read the queue filters: {0}")]
    Filter(#[from] serde_json::Error),
}

/// Everything it takes to open the connection of one session's split, and to open it again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SplitSession {
    scope: ServiceScope,
    /// Stays the same for the whole session, since it names the split.
    session_id: String,
    request: SplitRequest,
    /// See [`mirrord_sessions_manager_client::SessionsManagerConnectInfo::api_key_client`].
    api_key_client: bool,
}

impl SplitSession {
    async fn connect(
        &self,
        config: &LayerConfig,
    ) -> Result<SplitSessionSocket, SessionsManagerClientError> {
        let transport = DirectTransport::intproxy_from_env(
            SessionsManagerEndpoint::resolve(config.sessions_manager.url.as_deref())?,
            login_tokens(self.api_key_client, Some(Arc::new(StoredLogin)))?,
        )?;
        let mut socket = transport
            .split_session(&self.scope, &self.session_id)
            .await?;
        socket
            .send(&SplitClientMessage::Start(self.request.clone()))
            .await?;
        Ok(socket)
    }
}

/// Splits the queues of `feature.split_queues` when the target is serverless, and waits until the
/// service reads a temporary queue. [`None`] when there is nothing to split.
///
/// Points the environment overrides of `config` at the session's queues, so the local application
/// reads those.
#[mirrord_macros::boxed_future]
pub(crate) async fn start<P: Progress>(
    config: &mut LayerConfig,
    progress: &P,
    mirrord_for_ci: Option<&MirrordCi>,
) -> CliResult<Option<SplitSession>> {
    let Some(Target::Serverless(target)) = &config.target.path else {
        return Ok(None);
    };
    // A shared session can't target a serverless service, which the connection refuses.
    if config.feature.split_queues.is_set().not() || config.share {
        return Ok(None);
    }

    let session = SplitSession {
        scope: serverless_scope(config, target)?,
        session_id: Uuid::new_v4().to_string(),
        request: SplitRequest {
            queues: config
                .feature
                .split_queues
                .splits()
                .iter()
                .map(queue_request)
                .collect::<Result<_, _>>()
                .map_err(ServerlessSplitError::Filter)?,
        },
        api_key_client: api_key_client(mirrord_for_ci).map_err(CliError::SessionsManagerConnect)?,
    };

    let mut subtask = progress.subtask(&format!(
        "splitting the queues of {}",
        session.scope.service
    ));
    let env = wait_until_ready(&session, config, &subtask).await?;
    config
        .feature
        .env
        .r#override
        .get_or_insert_with(HashMap::new)
        .extend(env);
    subtask.success(Some(&format!(
        "{} reads its split queue",
        session.scope.service
    )));

    Ok(Some(session))
}

fn queue_request(split: &QueueSplit) -> Result<SplitQueueRequest, serde_json::Error> {
    let message_filter = split
        .filter
        .as_ref()
        .map(MessageFilter::from)
        .or_else(|| split.message_filter.as_ref().map(MessageFilter::from))
        .map(serde_json::to_value)
        .transpose()?;

    Ok(SplitQueueRequest {
        id: split.queue_id.clone(),
        kind: match split.queue_type {
            QueueKind::Sqs => SplitQueueKind::Sqs,
            // `LayerConfig::verify` lets no other kind through.
            _ => SplitQueueKind::Unknown,
        },
        mirror: split.queue_mode.is_steal().not(),
        message_filter,
        jq_filter: split.jq_filter.clone(),
    })
}

/// The environment the local application reads the session's queues from.
async fn wait_until_ready<P: Progress>(
    session: &SplitSession,
    config: &LayerConfig,
    progress: &P,
) -> Result<HashMap<String, String>, ServerlessSplitError> {
    let service = &session.scope.service;
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut last_status = None;

    let ready = timeout_at(deadline, async {
        loop {
            match watch_until_ready(session, config, progress, &mut last_status).await {
                Err(ServerlessSplitError::Connection(error)) if error.is_retryable() => {
                    tracing::warn!(%error, "Lost the queue splitting connection, reconnecting");
                    sleep(RECONNECT_DELAY).await;
                }
                result => break result,
            }
        }
    })
    .await;

    ready.unwrap_or_else(|_| {
        Err(ServerlessSplitError::Timeout {
            service: service.clone(),
            blocked: match last_status {
                Some(SplitStatus::Moving { blocked, .. }) => blocked,
                _ => None,
            },
        })
    })
}

async fn watch_until_ready<P: Progress>(
    session: &SplitSession,
    config: &LayerConfig,
    progress: &P,
    last_status: &mut Option<SplitStatus>,
) -> Result<HashMap<String, String>, ServerlessSplitError> {
    let service = &session.scope.service;
    let mut socket = session.connect(config).await?;
    loop {
        let status = socket.recv().await?;
        if last_status.as_ref() == Some(&status) {
            continue;
        }
        match &status {
            SplitStatus::Ready { env } => return Ok(env.clone().into_iter().collect()),
            SplitStatus::Failed { message } => {
                return Err(ServerlessSplitError::Failed(message.clone()));
            }
            SplitStatus::NoResourceManager if last_status.is_none() => {
                return Err(ServerlessSplitError::NoResourceManager {
                    environment: session.scope.environment.clone(),
                });
            }
            SplitStatus::Moving {
                moved,
                total,
                blocked,
            } => {
                progress.info(&format!(
                    "Moving {service} to its split queue: {moved} of {total} tasks restarted. \
                     Your app starts when the first one is ready."
                ));
                if let Some(blocked) = blocked {
                    progress.warning(blocked);
                }
            }
            // It answered before, so it only restarts, and goes on with the split then.
            SplitStatus::NoResourceManager => {
                progress.info("The queue splitter is restarting. Waiting for it to come back.");
            }
            SplitStatus::Unknown => {}
        }
        *last_status = Some(status);
    }
}

/// A split that this proxy keeps alive for as long as the local application runs.
pub(crate) struct HeldSplit {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl HeldSplit {
    /// Takes over the split the CLI started, if there is one.
    pub(crate) fn from_env(config: &LayerConfig) -> Option<Self> {
        let session = std::env::var(SPLIT_SESSION_ENV).ok()?;
        let session = match serde_json::from_str::<SplitSession>(&session) {
            Ok(session) => session,
            Err(error) => {
                tracing::error!(%error, "Failed to read the session's queue split");
                return None;
            }
        };
        let stop = CancellationToken::new();
        let task = tokio::spawn(hold(session, config.clone(), stop.clone()));
        Some(Self { stop, task })
    }

    /// Ends the split now rather than after the sessions-manager's grace period.
    pub(crate) async fn end(self) {
        self.stop.cancel();
        if timeout(END_TIMEOUT, self.task).await.is_err() {
            tracing::warn!("Failed to end the queue split in time, so it ends by itself");
        }
    }
}

async fn hold(session: SplitSession, config: LayerConfig, stop: CancellationToken) {
    while stop.is_cancelled().not() {
        let mut socket = match stop.run_until_cancelled(session.connect(&config)).await {
            Some(Ok(socket)) => socket,
            Some(Err(error)) => {
                tracing::warn!(%error, "Failed to hold the queue split, trying again");
                stop.run_until_cancelled(sleep(RECONNECT_DELAY)).await;
                continue;
            }
            None => break,
        };

        loop {
            match stop.run_until_cancelled(socket.recv()).await {
                Some(Ok(SplitStatus::Failed { message })) => {
                    tracing::error!(message, "The queue split failed");
                }
                Some(Ok(status)) => tracing::debug!(?status, "The queue split changed"),
                Some(Err(error)) => {
                    tracing::warn!(%error, "Lost the queue splitting connection, reconnecting");
                    stop.run_until_cancelled(sleep(RECONNECT_DELAY)).await;
                    break;
                }
                None => {
                    let ended = async {
                        socket.send(&SplitClientMessage::End).await?;
                        socket.close().await
                    };
                    if let Err(error) = ended.await {
                        tracing::warn!(%error, "Failed to end the queue split, so it ends by itself");
                    }
                    return;
                }
            }
        }
    }
}
