//! Queue splitting for serverless targets.
//!
//! No operator splits the queues of a serverless service, so the session asks the environment's
//! resource manager for its split over a connection of its own, through the sessions-manager. The
//! CLI opens it and waits until the service reads a temporary queue ([`start`]). The local
//! application then gets the address of the session's queue in its environment
//! ([`StartedSplit::apply_env`]).
//!
//! The split lasts as long as somebody holds the connection: first the CLI ([`StartedSplit`]),
//! then the proxy that outlives it ([`HeldSplit`]). The grace period of the sessions-manager covers
//! the moment between them. A proxy that loses the split ends the session, since the local
//! application would wait for messages that go to the deployed one.

use std::{
    collections::{BTreeMap, HashMap},
    ops::{ControlFlow, Not},
    sync::Arc,
    time::Duration,
};

use mirrord_config::{
    LayerConfig,
    feature::split_queues::{QueueKind, QueueSplit},
    target::Target,
};
use mirrord_operator::{client::keep_alive_while, crd::queue_filter::MessageFilter};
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
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use uuid::Uuid;

use crate::{
    CliResult, MirrordCi,
    connection::{api_key_client, serverless_scope, warn_without_login_token},
    data::StoredLogin,
    error::CliError,
};

/// Environment variable that carries the [`ReadySplit`] as JSON from the CLI to the proxy that
/// holds it.
pub(crate) const SPLIT_SESSION_ENV: &str = "MIRRORD_SERVERLESS_SPLIT_SESSION";

/// How long the CLI waits until the service reads a temporary queue. Long enough for a platform
/// that replaces the service's tasks one at a time.
const READY_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long a session that just connected waits for a resource manager. After a restart of the
/// sessions-manager, the resource manager takes a moment to connect again.
const RESOURCE_MANAGER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to try to reach a sessions-manager that hasn't answered yet, which covers its restart.
/// Past it, its address is probably wrong.
const FIRST_CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait before connecting again after the connection was lost.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// Longest wait before another attempt while the proxy can't connect. It stays well under the
/// sessions-manager's grace period, so that a short outage doesn't end the split.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// How long the end of the session waits for the sessions-manager to hear about it. Past it, the
/// split ends with the sessions-manager's grace period.
const END_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum ServerlessSplitError {
    #[error("No queue splitter is running for environment {environment}.")]
    #[diagnostic(help(
        "Remove `feature.split_queues` from the mirrord config, or ask your platform team whether \
         the environment has a queue splitter."
    ))]
    NoResourceManager { environment: String },

    /// The resource manager's message, which is written for the developer.
    #[error("{0}")]
    Failed(String),

    #[error(
        "{service} didn't move to its split queue within {} minutes: {reason}",
        READY_TIMEOUT.as_secs() / 60,
    )]
    Timeout {
        service: String,
        reason: String,
        /// Why the connection was down when the wait ended, if it was.
        #[source]
        connection: Option<Box<SessionsManagerClientError>>,
    },

    #[error(
        "`feature.env.{setting}` names {variable}, which the queue split sets for your local \
         application."
    )]
    #[diagnostic(help(
        "Remove {variable} from `feature.env.{setting}`, or remove `feature.split_queues`."
    ))]
    EnvConflict {
        setting: &'static str,
        variable: String,
    },

    #[error("failed to split the queues of the serverless target")]
    Connection(#[from] SessionsManagerClientError),

    #[error("failed to read the queue filters")]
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

/// A split that is ready, as the proxy needs it to take it over.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReadySplit {
    session: SplitSession,
    /// What the local application reads its queues from, by environment variable.
    env: BTreeMap<String, String>,
}

/// A split that the CLI holds until the proxy runs. Dropping it closes the connection, and the
/// split stays for the sessions-manager's grace period.
pub(crate) struct StartedSplit {
    ready: ReadySplit,
    /// Reads the connection that the split was started over, which keeps it open.
    _held: AbortOnDropHandle<()>,
}

impl StartedSplit {
    /// The value of [`SPLIT_SESSION_ENV`] for the proxy.
    pub(crate) fn for_proxy(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.ready)
    }

    /// Points the local application at the session's queues: sets their addresses in `env_vars`,
    /// the environment it starts with. They stay out of `config`, which the proxies log.
    ///
    /// With `feature.env.load_from_process`, the layer loads the remote environment over the one
    /// the application starts with, and only the config's overrides come after it. The addresses
    /// go there then.
    ///
    /// The addresses get the fixes that the environment fetched from the target gets
    /// ([`LayerConfig::sanitize_remote_env`]).
    pub(crate) fn apply_env(
        &self,
        config: &mut LayerConfig,
        env_vars: &mut HashMap<String, String>,
    ) {
        let mut env = self.ready.env.clone().into_iter().collect();
        config.sanitize_remote_env(&mut env);
        if config.feature.env.load_from_process.unwrap_or(false) {
            config
                .feature
                .env
                .r#override
                .get_or_insert_default()
                .extend(env);
        } else {
            env_vars.extend(env);
        }
    }
}

/// Splits the queues of `feature.split_queues` when the target is serverless, and waits until the
/// service reads a temporary queue. [`None`] when there is nothing to split.
///
/// The caller gives the local application the session's queues with [`StartedSplit::apply_env`].
#[mirrord_macros::boxed_future]
pub(crate) async fn start<P: Progress>(
    config: &LayerConfig,
    progress: &P,
    mirrord_for_ci: Option<&MirrordCi>,
) -> CliResult<Option<StartedSplit>> {
    let Some(Target::Serverless(target)) = &config.target.path else {
        return Ok(None);
    };
    // A shared session can't target a serverless service, which the connection refuses.
    if config.feature.split_queues.is_set().not() || config.share {
        return Ok(None);
    }

    let endpoint = SessionsManagerEndpoint::resolve(config.sessions_manager.url.as_deref())
        .map_err(CliError::SessionsManagerUrl)?;
    let api_key_client =
        api_key_client(mirrord_for_ci).map_err(CliError::SessionsManagerConnect)?;
    if api_key_client.not() {
        warn_without_login_token(progress, &endpoint).await?;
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
            key: Some(config.key.as_str().to_owned()),
        },
        api_key_client,
    };

    let mut subtask = progress.subtask(&format!(
        "splitting the queues of {}",
        session.scope.service
    ));
    let (mut socket, env) = wait_until_ready(&session, config, &subtask).await?;
    if let Err(conflict) = check_env(config, &env) {
        // Nobody will read the session's queue, so the split ends now and not with the grace
        // period.
        if let Err(error) = socket.send(&SplitClientMessage::End).await {
            tracing::debug!(%error, "Failed to end the queue split, so it ends by itself");
        }
        return Err(conflict.into());
    }
    let service = session.scope.service.clone();
    let held = AbortOnDropHandle::new(tokio::spawn(
        async move { while socket.recv().await.is_ok() {} },
    ));
    subtask.success(Some(&format!("{service} reads its split queue")));

    Ok(Some(StartedSplit {
        ready: ReadySplit { session, env },
        _held: held,
    }))
}

/// Warns that `command` splits no queues of a serverless target. Only a session that runs a local
/// application splits them, since nothing else would read the session's queue.
pub(crate) fn warn_not_split<P: Progress>(config: &LayerConfig, progress: &P, command: &str) {
    if matches!(config.target.path, Some(Target::Serverless(_)))
        && config.feature.split_queues.is_set()
    {
        progress.warning(&format!(
            "`mirrord {command}` splits no queues of a serverless target, so \
             `feature.split_queues` has no effect."
        ));
    }
}

/// Fails when the config sets or unsets a variable that holds a queue address of the session,
/// since both can't hold: without the session's address nobody reads its queue.
fn check_env(
    config: &LayerConfig,
    env: &BTreeMap<String, String>,
) -> Result<(), ServerlessSplitError> {
    let unset = config.feature.env.unset.as_deref().unwrap_or_default();
    let overrides = config.feature.env.r#override.as_ref();
    for variable in env.keys() {
        // Windows takes two spellings of a name for one variable.
        let overridden = overrides
            .into_iter()
            .flat_map(HashMap::keys)
            .any(|name| name == variable || cfg!(windows) && name.eq_ignore_ascii_case(variable));
        let setting = if overridden {
            "override"
        // The layer unsets a variable whatever its case.
        } else if unset
            .iter()
            .any(|name| name.to_lowercase() == variable.to_lowercase())
        {
            "unset"
        } else {
            continue;
        };
        return Err(ServerlessSplitError::EnvConflict {
            setting,
            variable: variable.clone(),
        });
    }
    Ok(())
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
            // `LayerConfig::verify` lets no other kind through for a serverless target.
            QueueKind::Kafka
            | QueueKind::Rmq
            | QueueKind::GcpPubSub
            | QueueKind::RedisPubSub
            | QueueKind::AzureServiceBus
            | QueueKind::Temporal
            | QueueKind::BullMq
            | QueueKind::Nats
            | QueueKind::NatsPubSub
            | QueueKind::Unknown => SplitQueueKind::Unknown,
        },
        mirror: split.queue_mode.is_steal().not(),
        message_filter,
        jq_filter: split.jq_filter.clone(),
    })
}

/// What a [`SplitStatus::Moving`] says, the one status that the wait shows.
#[derive(Clone, PartialEq, Eq)]
struct Moving {
    moved: usize,
    total: usize,
    blocked: Option<String>,
}

/// How far the wait for a split is, over all the connections it takes.
enum Waited {
    /// The sessions-manager wasn't reached yet.
    Unreached,
    /// The sessions-manager was reached, and it said nothing about the split yet.
    Unanswered,
    /// The sessions-manager said that no resource manager is connected for the environment, and
    /// none answered this session before. The wait gives up at `until`.
    NoResourceManager { until: Instant },
    /// A resource manager answered. Holds what the developer was shown last.
    Answered(Moving),
    /// The resource manager that answered isn't connected any more. Holds what the developer was
    /// shown last, so that the same isn't shown again if it comes back.
    Away(Moving),
}

impl Waited {
    /// Why the split wasn't ready in time, for [`ServerlessSplitError::Timeout`].
    fn timeout_reason(self) -> String {
        match self {
            Self::Answered(Moving {
                blocked: Some(reason),
                ..
            }) => reason,
            Self::Answered(Moving { moved: 0, .. }) => {
                "none of its tasks read the split queue in time. Check that its deployment \
                 starts new tasks, and their log for a warning from mirrord."
                    .to_owned()
            }
            Self::Answered(Moving { moved, total, .. }) => format!(
                "{moved} of {total} tasks read the split queue, but the queue of this session \
                 wasn't ready. Ask your platform team for the queue splitter's log."
            ),
            Self::Away(Moving {
                blocked: Some(reason),
                ..
            }) => format!(
                "the queue splitter disconnected and didn't come back. It last reported: {reason}"
            ),
            Self::Away(_) => "the queue splitter disconnected and didn't come back. Ask your \
                              platform team whether it runs."
                .to_owned(),
            Self::NoResourceManager { .. } => {
                "no queue splitter answered for its environment. Ask your platform team whether \
                 one runs."
                    .to_owned()
            }
            Self::Unreached | Self::Unanswered => {
                "the queue splitter didn't answer for this session. Ask your platform team for \
                 its log."
                    .to_owned()
            }
        }
    }
}

/// What the wait for a split keeps over all the connections it takes.
struct Wait {
    waited: Waited,
    /// Why the connection is down, while it is.
    connection_error: Option<SessionsManagerClientError>,
    /// How long to wait before the next connection. It grows while connections bring no status,
    /// so that a sessions-manager that closes each one isn't asked every second.
    delay: Duration,
    /// When the wait gives up on a sessions-manager that it never reached.
    first_connection_deadline: Instant,
}

/// The connection the split became ready on, and the environment the local application reads the
/// session's queues from.
async fn wait_until_ready<P: Progress>(
    session: &SplitSession,
    config: &LayerConfig,
    progress: &P,
) -> Result<(SplitSessionSocket, BTreeMap<String, String>), ServerlessSplitError> {
    let mut wait = Wait {
        waited: Waited::Unreached,
        connection_error: None,
        delay: RECONNECT_DELAY,
        first_connection_deadline: Instant::now() + FIRST_CONNECTION_TIMEOUT,
    };
    // The service's restart can take minutes, with nothing printed meanwhile.
    let ready = keep_alive_while(progress, timeout(READY_TIMEOUT, async {
        loop {
            match watch_until_ready(session, config, progress, &mut wait).await {
                Err(ServerlessSplitError::Connection(error))
                    if error.is_retryable()
                        && (matches!(wait.waited, Waited::Unreached).not()
                            || Instant::now() < wait.first_connection_deadline) =>
                {
                    if matches!(wait.waited, Waited::Unreached) {
                        tracing::warn!(
                            %error,
                            "Failed to connect for the queue split, trying again"
                        );
                    } else {
                        tracing::warn!(%error, "Lost the queue splitting connection, reconnecting");
                    }
                    wait.connection_error = Some(error);
                    sleep(wait.delay).await;
                    wait.delay = (wait.delay * 2).min(MAX_RECONNECT_DELAY);
                }
                result => break result,
            }
        }
    }))
    .await;

    ready.unwrap_or_else(|_| {
        Err(ServerlessSplitError::Timeout {
            service: session.scope.service.clone(),
            reason: match &wait.connection_error {
                Some(_) => "the connection to the sessions-manager was lost.".to_owned(),
                None => wait.waited.timeout_reason(),
            },
            connection: wait.connection_error.map(Box::new),
        })
    })
}

async fn watch_until_ready<P: Progress>(
    session: &SplitSession,
    config: &LayerConfig,
    progress: &P,
    wait: &mut Wait,
) -> Result<(SplitSessionSocket, BTreeMap<String, String>), ServerlessSplitError> {
    let service = &session.scope.service;
    let mut socket = match wait.waited {
        // The client's own limit for one attempt is longer than the whole wait for the first.
        Waited::Unreached => timeout_at(wait.first_connection_deadline, session.connect(config))
            .await
            .map_err(|_| SessionsManagerClientError::WebSocketUpgradeTimeout)??,
        _ => session.connect(config).await?,
    };
    wait.connection_error = None;
    match &mut wait.waited {
        Waited::Unreached => wait.waited = Waited::Unanswered,
        // The sessions-manager that answers on this connection may have started just now, and
        // gets as long for its resource manager as the first one did.
        Waited::NoResourceManager { until } => {
            *until = Instant::now() + RESOURCE_MANAGER_TIMEOUT;
        }
        Waited::Unanswered | Waited::Answered(_) | Waited::Away(_) => {}
    }
    loop {
        let status =
            match wait.waited {
                Waited::NoResourceManager { until } => timeout_at(until, socket.recv())
                    .await
                    .map_err(|_| ServerlessSplitError::NoResourceManager {
                        environment: session.scope.environment.clone(),
                    })?,
                _ => socket.recv().await,
            }?;
        wait.delay = RECONNECT_DELAY;
        wait.waited = match (status, &wait.waited) {
            (SplitStatus::Ready { env }, _) => return Ok((socket, env)),
            (SplitStatus::Failed { message }, _) => {
                return Err(ServerlessSplitError::Failed(message));
            }
            // A status of a newer build, which this one can't act on.
            (SplitStatus::Unknown, _) => continue,
            (SplitStatus::NoResourceManager, Waited::Unreached | Waited::Unanswered) => {
                Waited::NoResourceManager {
                    until: Instant::now() + RESOURCE_MANAGER_TIMEOUT,
                }
            }
            (
                SplitStatus::NoResourceManager,
                Waited::NoResourceManager { .. } | Waited::Away(_),
            ) => {
                continue;
            }
            // It answered before, so the wait goes on: a new one continues the split.
            (SplitStatus::NoResourceManager, Waited::Answered(shown)) => {
                Waited::Away(shown.clone())
            }
            (
                SplitStatus::Moving {
                    moved,
                    total,
                    blocked,
                },
                waited,
            ) => {
                let moving = Moving {
                    moved,
                    total,
                    blocked,
                };
                let shown = match waited {
                    Waited::Answered(shown) | Waited::Away(shown) => Some(shown),
                    Waited::Unreached | Waited::Unanswered | Waited::NoResourceManager { .. } => {
                        None
                    }
                };
                if shown.map(|shown| (shown.moved, shown.total)) != Some((moved, total)) {
                    progress.info(&format!(
                        "Moving {service} to its split queue: {moved} of {total} tasks read it. \
                         Your app starts when the first one is ready."
                    ));
                }
                if let Some(blocked) = &moving.blocked
                    && shown.and_then(|shown| shown.blocked.as_ref()) != Some(blocked)
                {
                    progress.warning(blocked);
                }
                Waited::Answered(moving)
            }
        };
    }
}

/// A split that this proxy holds while the local application runs.
pub(crate) struct HeldSplit {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl HeldSplit {
    /// Takes over the split the CLI started, if there is one. Cancels `end_session` when the
    /// split is lost, which is the proxy's signal to end the session.
    pub(crate) fn from_env(config: &LayerConfig, end_session: CancellationToken) -> Option<Self> {
        let value = std::env::var(SPLIT_SESSION_ENV).ok()?;
        match serde_json::from_str(&value) {
            Ok(ready) => {
                let stop = CancellationToken::new();
                let task = tokio::spawn(hold(ready, config.clone(), stop.clone(), end_session));
                Some(Self { stop, task })
            }
            Err(error) => {
                tracing::error!(
                    %error,
                    "Failed to read the session's queue split from {SPLIT_SESSION_ENV}, so the \
                     split ends soon and the session with it"
                );
                end_session.cancel();
                None
            }
        }
    }

    /// Ends the split now. Without a connection at this moment, it ends with the
    /// sessions-manager's grace period.
    pub(crate) async fn end(self) {
        self.stop.cancel();
        if timeout(END_TIMEOUT, self.task).await.is_err() {
            tracing::warn!("Failed to end the queue split in time, so it ends by itself");
        }
    }
}

/// Holds the split until `stop`, or until the local application can't get its messages any more.
/// It doesn't hold it then, so that the messages go to the deployed application, and cancels
/// `lost`.
async fn hold(
    ready: ReadySplit,
    config: LayerConfig,
    stop: CancellationToken,
    lost: CancellationToken,
) {
    let mut delay = RECONNECT_DELAY;
    while stop.is_cancelled().not() {
        let mut socket = match stop
            .run_until_cancelled(ready.session.connect(&config))
            .await
        {
            Some(Ok(socket)) => socket,
            Some(Err(error)) if error.is_retryable() => {
                tracing::warn!(%error, "Failed to hold the queue split, trying again");
                stop.run_until_cancelled(sleep(delay)).await;
                delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                continue;
            }
            Some(Err(error)) => {
                tracing::error!(
                    %error,
                    "Can't hold the queue split any more, so the local application would get no \
                     more messages. Ending the session: start it again"
                );
                lost.cancel();
                return;
            }
            None => return,
        };

        let over = loop {
            match stop.run_until_cancelled(socket.recv()).await {
                Some(Ok(status)) => {
                    // Only a connection that brings a status is one that works.
                    delay = RECONNECT_DELAY;
                    if ready.check(&status).is_break() {
                        lost.cancel();
                        break true;
                    }
                }
                Some(Err(error)) => {
                    tracing::warn!(%error, "Lost the queue splitting connection, reconnecting");
                    break false;
                }
                None => break true,
            }
        };
        if over {
            let ended = async {
                socket.send(&SplitClientMessage::End).await?;
                socket.close().await
            };
            if let Err(error) = ended.await {
                tracing::warn!(%error, "Failed to end the queue split, so it ends by itself");
            }
            return;
        }
        stop.run_until_cancelled(sleep(delay)).await;
        delay = (delay * 2).min(MAX_RECONNECT_DELAY);
    }
}

impl ReadySplit {
    /// Breaks when the split no longer serves the local application.
    fn check(&self, status: &SplitStatus) -> ControlFlow<()> {
        match status {
            SplitStatus::Failed { message } => {
                tracing::error!(
                    message,
                    "The queue split failed, so the local application would get no more \
                     messages. Ending the session"
                );
                ControlFlow::Break(())
            }
            // After an outage longer than the grace period, the split started over with another
            // queue, and a running application can't be told about it.
            SplitStatus::Ready { env } if *env != self.env => {
                tracing::error!(
                    "The queue split ended while this machine was offline, so the local \
                     application would get no more messages. Ending the session: start it again"
                );
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    }
}
