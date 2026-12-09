//! Implementation of `proxy <-> agent` connection through [`mpsc`](tokio::sync::mpsc) channels
//! created in different mirrord crates.

use std::{fmt, io, net::SocketAddr, ops::ControlFlow, path::PathBuf, sync::Arc, time::Duration};

use mirrord_analytics::{NullReporter, Reporter};
use mirrord_config::{LayerConfig, container::MIRRORD_EXTERNAL_PROXY_HOSTNAME};
use mirrord_kube::{api::kubernetes::AgentKubernetesConnectInfo, error::KubeApiError, kube};
use mirrord_nightly_polyfill::error::Report;
use mirrord_operator::{
    client::{
        OperatorApi, OperatorSession,
        error::{OperatorApiError, OperatorOperation},
    },
    types::{RECONNECT_NOT_POSSIBLE_CODE, RECONNECT_NOT_POSSIBLE_REASON},
};
#[cfg(test)]
use mirrord_protocol::DaemonMessage;
#[cfg(test)]
use mirrord_protocol_io::ConnectionOutput;
use mirrord_protocol_io::{Client, Connection, ProtocolError};
use mirrord_sessions_manager_client::{
    IntproxyClient, IntproxyConnection, LoginTokenSource, OperatorTransport,
    SessionsManagerClientError, SessionsManagerConnectInfo, SessionsManagerEndpoint,
    TargetPlatform,
};
#[cfg(not(test))]
use serde::Deserialize;
use serde::Serialize;
use strum::IntoDiscriminant;
use strum_macros::EnumDiscriminants;
use thiserror::Error;
pub use tls::ConnectionTlsError;
use tokio::net::{TcpSocket, TcpStream};
#[cfg(test)]
use tokio::sync::mpsc;
use tokio_retry::{Retry, RetryIf, strategy::ExponentialBackoff};
use tracing::Level;

use crate::{
    background_tasks::{BackgroundTask, MessageBus, RestartableBackgroundTask},
    main_tasks::{ConnectionRefresh, ProxyMessage},
    sidecar_protocol,
};

mod portforward;
mod tls;

/// Errors that can occur when the internal proxy tries to establish a connection with the agent.
#[derive(Error, Debug)]
pub enum AgentConnectionError {
    /// IO failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// mirrord operator API failed.
    #[error(transparent)]
    Operator(#[from] OperatorApiError),
    /// mirrord kube API failed.
    #[error(transparent)]
    Kube(#[from] KubeApiError),
    /// Making a TLS connection to the mirrord-extproxy failed.
    #[error("failed to prepare TLS communication with mirrord-extproxy: {0}")]
    Tls(#[from] ConnectionTlsError),
    /// An error happened while communicating with the agent
    #[error("protocol error: {0}")]
    ProtocolError(#[from] ProtocolError),
    #[error("Session Manager error")]
    SessionsManagerClient(#[from] SessionsManagerClientError),
}

/// Directive for the proxy on how to connect to the agent.
#[derive(Debug, Clone, Serialize, EnumDiscriminants)]
#[cfg_attr(not(test), derive(Deserialize))]
pub enum AgentConnectInfo {
    /// Connect to agent through `mirrord extproxy`.
    ExternalProxy {
        proxy_addr: SocketAddr,
        tls_pem: Option<PathBuf>,
        /// Whether the external proxy understands the
        /// [`sidecar_protocol`].
        ///
        /// Absent in connect info made by a CLI that does not know the protocol.
        #[serde(default)]
        sidecar_protocol: bool,
    },
    /// Connect to the agent through the operator.
    Operator(
        /// Boxed due to large size.
        Box<OperatorSession>,
    ),
    /// Connect directly to the agent by name and port using k8s port forward.
    DirectKubernetes(AgentKubernetesConnectInfo),
    /// Connect directly to the agent through SessionsManager.
    SessionsManager(SessionsManagerConnectInfo),
    /// Connect to the agent through the sessions-manager hosted by the operator, authenticating
    /// with the user's kubeconfig.
    OperatorSessionsManager(SessionsManagerConnectInfo),
    /// Use a dummy connection. The sender is used for
    /// sending the new dummy connection to the driver code.
    ///
    /// For tests only.
    #[cfg(test)]
    Dummy(#[serde(skip)] mpsc::Sender<(mpsc::Sender<DaemonMessage>, ConnectionOutput<Client>)>),
}

impl AgentConnectInfo {
    pub fn is_operator(&self) -> bool {
        matches!(self, Self::Operator(_) | Self::OperatorSessionsManager(_))
    }
}

impl fmt::Display for AgentConnectInfoDiscriminants {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let as_str = match self {
            Self::ExternalProxy => "external proxy",
            Self::Operator => "operator",
            Self::DirectKubernetes => "agent",
            Self::SessionsManager => "sessions_manager",
            Self::OperatorSessionsManager => "operator_sessions_manager",
            #[cfg(test)]
            Self::Dummy => "dummy",
        };

        f.write_str(as_str)
    }
}

pub enum ReconnectFlow {
    ConnectInfo {
        /// Boxed due to large size.
        config: Box<LayerConfig>,
        /// Boxed due to large size.
        connect_info: Box<AgentConnectInfo>,
        login_tokens: Option<Arc<dyn LoginTokenSource>>,
    },

    Break(AgentConnectInfoDiscriminants),
}

impl ReconnectFlow {
    fn kind(&self) -> AgentConnectInfoDiscriminants {
        match self {
            Self::ConnectInfo { connect_info, .. } => connect_info.discriminant(),
            Self::Break(kind) => *kind,
        }
    }
}

impl ReconnectFlow {
    const fn reconnectable(&self) -> bool {
        matches!(self, ReconnectFlow::ConnectInfo { .. })
    }
}

impl fmt::Debug for ReconnectFlow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectInfo { connect_info, .. } => {
                f.debug_tuple("ConnectInfo").field(connect_info).finish()
            }
            Self::Break(connect_info_kind) => {
                f.debug_tuple("Break").field(connect_info_kind).finish()
            }
        }
    }
}

#[derive(Debug)]
pub enum AgentConnectionMessage {
    RequestReconnect,
}

/// Handles logic of the `proxy <-> agent` connection as a [`BackgroundTask`].
///
/// # Note
/// The raw IO is managed in a separate [`tokio::task`] created in mirrord_protocol_io.
/// This differs from the [`LayerConnection`](crate::layer_conn::LayerConnection) implementation,
/// but this logic was already implemented elsewhere. This struct simply wraps the
/// [`mpsc`](tokio::sync::mpsc) channels returned from other functions and implements the
/// [`BackgroundTask`] trait.
pub struct AgentConnection {
    pub connection: Connection<Client>,
    pub reconnect: ReconnectFlow,
    /// What the agent reported about its target's platform. Only an agent paired through
    /// sessions-manager reports one.
    pub platform: Option<TargetPlatform>,
}

impl AgentConnection {
    /// Creates a new agent connection based on the provided [`LayerConfig`] and optional
    /// [`AgentConnectInfo`].
    ///
    /// `login_tokens` supplies the developer's `mirrord login` token, with which
    /// [`AgentConnectInfo::SessionsManager`] authenticates to a standalone sessions-manager.
    #[tracing::instrument(level = Level::INFO, skip(config, login_tokens, analytics), ret, err)]
    pub async fn new<R: Reporter>(
        config: &LayerConfig,
        connect_info: AgentConnectInfo,
        login_tokens: Option<Arc<dyn LoginTokenSource>>,
        analytics: &mut R,
    ) -> Result<Self, AgentConnectionError> {
        let kind = connect_info.discriminant();

        let mut platform = None;
        let (connection, reconnect) = match connect_info {
            AgentConnectInfo::Operator(session) => {
                let connection =
                    OperatorApi::connect_in_existing_session(config, session.clone(), analytics)
                        .await?;
                (
                    Connection::from_channel(connection.conn),
                    if session.allow_reconnect {
                        ReconnectFlow::ConnectInfo {
                            config: Box::new(config.clone()),
                            connect_info: Box::new(AgentConnectInfo::Operator(session)),
                            login_tokens,
                        }
                    } else {
                        ReconnectFlow::Break(kind)
                    },
                )
            }

            AgentConnectInfo::ExternalProxy {
                proxy_addr,
                tls_pem,
                sidecar_protocol,
            } => {
                // Right after the sidecar container is created, cross-network port forwarding
                // (e.g. WSL2's docker bridge) may not be fully established yet, so the first
                // connection attempt(s) can fail even though the external proxy is listening.
                //
                // 450ms, 1.35s, 3s (capped): 4.5s of backoff spread over 3 retries.
                let retry_strategy = ExponentialBackoff::from_millis(3)
                    .factor(150)
                    .max_delay(Duration::from_secs(3))
                    .take(3);

                let conn = Retry::start(retry_strategy, || async {
                    let stream = if config.container.host_gateway_detection {
                        // The sidecar container is always started with
                        // `--add-host mirrord-external-proxy:host-gateway`, so this resolves
                        // through `/etc/hosts` rather than a detected host IP.
                        let stream = TcpStream::connect((
                            MIRRORD_EXTERNAL_PROXY_HOSTNAME,
                            proxy_addr.port(),
                        ))
                        .await?;
                        stream.set_nodelay(true)?;
                        stream
                    } else {
                        let socket = TcpSocket::new_v4()?;
                        socket.set_keepalive(true)?;
                        socket.set_nodelay(true)?;
                        socket.connect(proxy_addr).await?
                    };

                    let conn = match &tls_pem {
                        Some(tls_pem) => {
                            let stream =
                                tls::wrap_raw_connection(stream, tls_pem.as_path()).await?;
                            sidecar_protocol::connect(stream, sidecar_protocol)
                        }
                        None => sidecar_protocol::connect(stream, sidecar_protocol),
                    };

                    Ok::<_, AgentConnectionError>(conn)
                })
                .await?;

                (conn, ReconnectFlow::Break(kind))
            }

            AgentConnectInfo::DirectKubernetes(connect_info) => {
                let conn = portforward::create_connection(config, connect_info.clone()).await?;
                (conn, ReconnectFlow::Break(kind))
            }

            // A session with a selector names the replica the CLI's own connection reached, in
            // `assigned_replica`, and reconnects keep it: the session stays on the task it
            // attached to, and ends when that task is gone, as one targeting a gone pod does.
            AgentConnectInfo::SessionsManager(connect_info) => {
                let endpoint =
                    SessionsManagerEndpoint::resolve(config.sessions_manager.url.as_deref())?;
                tracing::info!(
                    url = %endpoint,
                    source = ?endpoint.source,
                    "Connecting through a standalone sessions-manager"
                );
                let proxy_client =
                    IntproxyClient::new(connect_info.clone(), endpoint, login_tokens.clone())?;
                let IntproxyConnection {
                    connection: conn,
                    platform: reported,
                    ..
                } = Box::pin(proxy_client.connect(Duration::from_secs(60))).await?;
                platform = reported;
                (
                    Connection::from_channel(conn),
                    ReconnectFlow::ConnectInfo {
                        config: Box::new(config.clone()),
                        connect_info: Box::new(AgentConnectInfo::SessionsManager(connect_info)),
                        login_tokens,
                    },
                )
            }

            AgentConnectInfo::OperatorSessionsManager(connect_info) => {
                let transport = OperatorTransport::new(
                    OperatorApi::serverless_sessions_manager_client(
                        config,
                        connect_info.login_url.as_deref(),
                    )
                    .await?,
                );
                let proxy_client = IntproxyClient::with_transport(connect_info.clone(), transport)?;
                let IntproxyConnection {
                    connection: conn,
                    platform: reported,
                    ..
                } = Box::pin(proxy_client.connect(Duration::from_secs(60))).await?;
                platform = reported;
                (
                    Connection::from_channel(conn),
                    ReconnectFlow::ConnectInfo {
                        config: Box::new(config.clone()),
                        connect_info: Box::new(AgentConnectInfo::OperatorSessionsManager(
                            connect_info,
                        )),
                        login_tokens,
                    },
                )
            }

            #[cfg(test)]
            AgentConnectInfo::Dummy(sender) => {
                let (conn, tx, rx) = Connection::dummy();
                sender.send((tx, rx)).await.unwrap();

                let reconnect = ReconnectFlow::ConnectInfo {
                    config: Box::new(config.clone()),
                    connect_info: Box::new(AgentConnectInfo::Dummy(sender)),
                    login_tokens,
                };

                (conn, reconnect)
            }
        };

        Ok(Self {
            connection,
            reconnect,
            platform,
        })
    }

    pub async fn new_for_raw_address(address: SocketAddr) -> Result<Self, AgentConnectionError> {
        let stream = TcpStream::connect(address).await?;
        if let Err(error) = stream.set_nodelay(true) {
            tracing::warn!(%error, %address, "Failed to set TCP_NODELAY on the agent connection");
        }
        let connection = Connection::<Client>::from_stream(stream);

        Ok(Self {
            connection,
            reconnect: ReconnectFlow::Break(AgentConnectInfoDiscriminants::DirectKubernetes),
            platform: None,
        })
    }

    pub fn reconnectable(&self) -> bool {
        self.reconnect.reconnectable()
    }
}

impl fmt::Debug for AgentConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentConnection")
            .field("reconnect", &self.reconnect)
            .field("platform", &self.platform)
            .finish()
    }
}

#[derive(Error, Debug)]
pub enum AgentConnectionTaskError {
    #[error("{0} connection was requested to reconnect")]
    RequestedReconnect(AgentConnectInfoDiscriminants),
    /// This error occurs when the [`AgentConnection`] fails to communicate with the inner
    /// [`tokio::task`], which handles raw IO. The original (e.g. some IO error) is not available.
    #[error("{0} unexpectedly closed connection")]
    ChannelError(AgentConnectInfoDiscriminants),
    /// The connection closed, and reconnecting failed for good: with an error no retry can fix,
    /// such as the operator's 410 for a gone target pod or the sessions-manager's `gone` for the
    /// task a session is pinned to, or after every retry. Carries that error, so that the proxy's
    /// failover, which terminates the session's processes, names the reason.
    #[error("{kind} closed the connection, and reconnecting failed: {reason}", reason = Report::new(.1.as_ref()), kind = .0)]
    ReconnectFailed(AgentConnectInfoDiscriminants, Box<AgentConnectionError>),
}

impl BackgroundTask for AgentConnection {
    type Error = AgentConnectionTaskError;
    type MessageIn = AgentConnectionMessage;
    type MessageOut = ProxyMessage;

    #[tracing::instrument(level = Level::INFO, name = "agent_connection_main_loop", skip_all, ret, err)]
    async fn run(&mut self, message_bus: &mut MessageBus<Self>) -> Result<(), Self::Error> {
        loop {
            tokio::select! {
                msg = message_bus.recv() => match msg {
                    None => {
                        tracing::trace!("message bus closed, exiting");
                        break Ok(());
                    },
                    Some(AgentConnectionMessage::RequestReconnect) => {
                        break Err(AgentConnectionTaskError::RequestedReconnect(self.reconnect.kind()))
                    }
                },

                msg = self.connection.recv() => match msg {
                    None => {
                        tracing::error!("failed to receive message from the {}, inner task down", self.reconnect.kind());
                        break Err(AgentConnectionTaskError::ChannelError(self.reconnect.kind()));
                    }
                    Some(msg) => message_bus.send(ProxyMessage::FromAgent(msg)).await,
                },
            }
        }
    }
}

/// Whether a reconnect that failed with `error` is worth another attempt.
///
/// It isn't when the operator answered with an explicit 410, as the session is gone for good, or
/// when the sessions-manager said that the replica a pinned session reconnects to is gone.
fn can_retry_reconnect(error: &AgentConnectionError) -> bool {
    match error {
        AgentConnectionError::Operator(OperatorApiError::KubeError {
            error: kube::Error::Api(error),
            operation: OperatorOperation::WebsocketConnection,
        }) => {
            error.code != RECONNECT_NOT_POSSIBLE_CODE
                || error.reason != RECONNECT_NOT_POSSIBLE_REASON
        }
        AgentConnectionError::SessionsManagerClient(
            SessionsManagerClientError::PinnedReplicaGone,
        ) => false,
        _ => true,
    }
}

impl RestartableBackgroundTask for AgentConnection {
    #[tracing::instrument(level = Level::INFO, skip(self, message_bus), ret)]
    async fn restart(
        &mut self,
        error: Self::Error,
        message_bus: &mut MessageBus<Self>,
    ) -> ControlFlow<Self::Error> {
        match &self.reconnect {
            ReconnectFlow::Break(..) => ControlFlow::Break(error),
            ReconnectFlow::ConnectInfo {
                config,
                connect_info,
                login_tokens,
            } => {
                match &error {
                    AgentConnectionTaskError::RequestedReconnect(..) => {
                        tracing::warn!(
                            ?connect_info,
                            "AgentConnection was requested to perform reconnect, attempting to reconnect"
                        );
                    }
                    _ => {
                        tracing::warn!(%error, ?connect_info, "AgentConnection experienced an error, attempting to reconnect");
                    }
                }

                message_bus
                    .send(ProxyMessage::ConnectionRefresh(ConnectionRefresh::Start))
                    .await;

                // 1s, 2s, 4s, 8s, 8s, ...
                let retry_strategy = ExponentialBackoff::from_millis(2)
                    .factor(500)
                    .max_delay(Duration::from_secs(8))
                    .take(10);
                let connection = RetryIf::start(
                    retry_strategy,
                    || async {
                        message_bus
                            .closed_token()
                            .run_until_cancelled(AgentConnection::new(
                                config,
                                AgentConnectInfo::clone(connect_info),
                                login_tokens.clone(),
                                &mut NullReporter::default(),
                            ))
                            .await
                            .transpose()
                            .inspect_err(|error| {
                                tracing::error!(
                                    error = %Report::new(error),
                                    "Failed to reconnect to the {}",
                                    connect_info.discriminant(),
                                );
                            })
                    },
                    can_retry_reconnect,
                )
                .await;

                match connection {
                    Ok(Some(connection)) => {
                        *self = connection;
                        message_bus
                            .send(ProxyMessage::ConnectionRefresh(ConnectionRefresh::End(
                                self.connection.tx_handle(),
                            )))
                            .await;

                        ControlFlow::Continue(())
                    }
                    Ok(None) => ControlFlow::Break(AgentConnectionTaskError::ChannelError(
                        self.reconnect.kind(),
                    )),
                    Err(error) => ControlFlow::Break(AgentConnectionTaskError::ReconnectFailed(
                        self.reconnect.kind(),
                        Box::new(error),
                    )),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mirrord_sessions_manager_client::SessionsManagerClientError;

    use super::{AgentConnectionError, can_retry_reconnect};

    /// A session pinned to a task ends once the sessions-manager says the task is gone, rather
    /// than reconnecting to another task that matches its selector.
    #[test]
    fn a_reconnect_stops_when_the_pinned_replica_is_gone() {
        assert!(!can_retry_reconnect(
            &AgentConnectionError::SessionsManagerClient(
                SessionsManagerClientError::PinnedReplicaGone
            )
        ));
    }

    #[test]
    fn a_reconnect_retries_other_sessions_manager_errors() {
        assert!(can_retry_reconnect(
            &AgentConnectionError::SessionsManagerClient(
                SessionsManagerClientError::OperationTimeout
            )
        ));
    }
}
