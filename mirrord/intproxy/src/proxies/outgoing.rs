//! Handles the logic of the `outgoing` feature.

use std::{
    collections::{HashMap, HashSet},
    fmt, io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    ops::Not,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use mirrord_intproxy_protocol::{
    LayerId, MessageId, NetProtocol, OutgoingConnMetadataResponse, OutgoingConnectRequest,
    OutgoingConnectResponse, OutgoingRequest, OutgoingResponse, ProxyToLayerMessage,
};
#[cfg(target_os = "linux")]
use mirrord_protocol::outgoing::OUTGOING_SEQPACKET;
use mirrord_protocol::{
    ConnectionId, DaemonMessage, RemoteResult, ResponseError,
    outgoing::{
        DaemonConnect, DaemonConnectV2, DaemonRead, OUTGOING_CONNECT_V2, SocketAddress,
        seqpacket::DaemonSeqpacket, tcp::DaemonTcpOutgoing, udp::DaemonUdpOutgoing,
    },
    uid::Uid,
};
use semver::Version;
use thiserror::Error;
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tracing::Level;

use self::interceptor::{
    Interceptor, InterceptorCommand, WRITE_BUDGET_BYTES, read_queue::InterceptorReadQueue,
    write_queue::AgentWriteQueue,
};
use crate::{
    ProxyMessage,
    background_tasks::{BackgroundTask, BackgroundTasks, MessageBus, TaskError, TaskUpdate},
    error::{UnexpectedAgentMessage, agent_lost_io_error},
    main_tasks::{ConnectionRefresh, LayerClosed, LayerForked, ToLayer},
    proxies::outgoing::net_protocol_ext::{NetProtocolExt, PreparedSocket},
    remote_resources::RemoteResources,
    request_queue::RequestQueue,
    session_monitor::{
        MonitorEvent, MonitorTx,
        chaos::{ChaosWatcherRx, rules::ConnectionErrorType},
    },
};

mod chaos;
mod interceptor;
mod net_protocol_ext;

/// Name of the directory below `TMPDIR` that holds Unix listener pathnames.
///
/// The container CLI uses this to mount the directory into both the internal proxy sidecar and
/// the application container, because Unix sockets require their pathname to be on a shared
/// filesystem.
pub const UNIX_STREAMS_DIRNAME: &str = "mirrord-unix-sockets";

/// Errors that can occur when handling the `outgoing` feature.
#[derive(Error, Debug)]
pub enum OutgoingProxyError {
    /// The agent sent an error not bound to any [`ConnectionId`].
    /// This is assumed to be a general agent error.
    /// Originates only from the [`RemoteResult<DaemonRead>`] message.
    #[error("agent error: {0}")]
    ResponseError(#[from] ResponseError),
    /// The agent sent a [`DaemonConnect`] response, but the [`RequestQueue`] for layer's connec
    /// requests was empty. This should never happen.
    #[error(transparent)]
    UnexpectedAgentMessage(#[from] UnexpectedAgentMessage),
    /// The proxy failed to prepare a new local socket for the intercepted connection.
    #[error("failed to prepare local socket: {0}")]
    SocketSetupError(#[from] io::Error),

    /// The agent sent a queue-based seqpacket connect response. Seqpacket supports only ConnectV2.
    ///
    /// Should never really happen, it should not be possible to start a mirrord managed
    /// `SOCK_SEQPACKET` socket with a mix of mirrord-cli and mirrord-agent versions that do not
    /// support `ConnectV2`.
    #[error("agent sent an unexpected seqpacket Connect response")]
    UnexpectedSeqpacketConnect,
}

/// Id of a single [`Interceptor`] task.
/// Used to manage [`Interceptor`]s with the [`BackgroundTasks`] struct.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct InterceptorId {
    /// Id of the intercepted connection.
    pub connection_id: ConnectionId,
    /// Network protocol used.
    pub protocol: NetProtocol,
}

impl fmt::Display for InterceptorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "outgoing interceptor {}-{}",
            self.connection_id, self.protocol
        )
    }
}

/// Lightweight (no allocations) [`ProxyMessage`] to be returned when connection with the
/// mirrord-agent is lost. Must be converted into real [`ProxyMessage`] via [`From`].
pub struct AgentLostOutgoingResponse(LayerId, MessageId);

impl From<AgentLostOutgoingResponse> for ToLayer {
    fn from(value: AgentLostOutgoingResponse) -> Self {
        let AgentLostOutgoingResponse(layer_id, message_id) = value;
        let error = agent_lost_io_error();

        ToLayer {
            layer_id,
            message_id,
            message: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Err(error))),
        }
    }
}

#[derive(Debug)]
struct ConnectInProgress {
    prepared_listener: Option<TcpListener>,
    remote_address: SocketAddress,
    hostname: Option<String>,
    requested_at: Instant,
    layer_id: LayerId,
    message_id: MessageId,
    id: u128,
}

pub struct DeferredConnection {
    request: OutgoingConnectRequest,
    message_id: MessageId,
    layer_id: LayerId,
}

/// Original connection metadata requested by the layer.
///
/// Say the user app wants to make a connection to `https://www.przepisy.pl/`,
/// the `remote_address` has the ip + port, and the `hostname` is `www.przepisy.pl`.
#[derive(Debug)]
struct InterceptorConnectionInfo {
    /// Ip or Unix address of this connection (as originally requested).
    remote_address: SocketAddress,
    /// Hostname of this connection, if any (as originally requested).
    hostname: Option<String>,
}

/// Handles logic and state of the `outgoing` feature.
///
/// Run as a [`BackgroundTask`].
///
/// # Standard flow
///
/// 1. Proxy receives an [`OutgoingConnectRequest`] from the layer and sends a corresponding
///    [`LayerConnect`](mirrord_protocol::outgoing::LayerConnect) to the agent.
/// 2. Proxy receives a confirmation from the agent.
/// 3. Proxy creates a new socket and starts a new outgoing [`Interceptor`] background task to
///    manage it.
/// 4. Proxy sends a confirmation to the layer.
/// 5. The layer connects to the socket managed by the [`Interceptor`] task.
/// 6. The proxy passes the data between the agent and the [`Interceptor`] task.
/// 7. If the layer closes the connection, the [`Interceptor`] exits and the proxy notifies the
///    agent. If the agent closes the connection, the proxy shuts down the [`Interceptor`].
///
/// # TCP non blocking flow
///
/// Experimental and disabled by default.
///
/// 1. Proxy receives an [`OutgoingConnectRequest`] from the layer.
/// 2. Proxy sends a corresponding [`LayerConnect`](mirrord_protocol::outgoing::LayerConnect) to the
///    agent.
/// 3. Proxy creates a new [`TcpListener`], and sends confirmation to the layer.
/// 4. The layer connects to the socket immediately.
/// 5. Proxy receives a confirmation from the agent.
/// 6. Proxy starts a new outgoing [`Interceptor`] background task to manage the connection.
/// 7. The proxy passes the data between the agent and the [`Interceptor`] task.
/// 8. If the layer closes the connection, the [`Interceptor`] exits and the proxy notifies the
///    agent. If the agent closes the connection, the proxy shuts down the [`Interceptor`].
///
/// The downside here is that the proxying of outgoing connections
/// stops being "transparent" to the app, i.e. the existence of a TCP
/// proxy becomes observable to the app. (e.g. if the agent <-> target
/// connection fails, this will appear to the app as the connection
/// getting accepted and subsequently dropped, when it was never
/// accepted in the first place). Thankfully this should not affect
/// the operation of any app unless it's doing something *very*
/// nonstandard, in which case they can just use the blocking flow.
///
/// ## Why?
///
/// In the regular flow, the user app's thread is unconditionally **blocked** during intproxy's
/// exchange with the agent (this includes making the actual remote connection on the agent
/// side). If the user app's socket is blocking, this is perfectly fine.
///
/// However, if the user app's socket is non-blocking, this is not what is expected.
/// The user app expects the `connect` call to return instantly with `EINPROGRESS`,
/// so that the socket can later be polled for write readiness, and the thread can do other work.
/// The most extreme case here is NodeJS, which is single threaded by design.
///
/// Consider the following scenario:
/// 1. mirrord steals an HTTP request for the user app (NodeJS) to handle.
/// 2. To handle the request, the app makes multiple HTTP requests to downstream services.
/// 3. For each request, a new outgoing connection is made.
/// 4. If the [`OutgoingProxy`] does not use the non-blocking flow, each outgoing connect attempt
///    will effectively *freeze* the NodeJS reactor for some time (observed in real life to be over
///    200ms). Latency goes through the roof. Also, it affects all other async tasks/promises.
pub struct OutgoingProxy {
    /// In progress [`OutgoingConnectRequest`]s originating from
    /// [`LayerConnect`](mirrord_protocol::outgoing::LayerConnect), related to
    /// [`NetProtocol::Datagrams`].
    ///
    /// These are processed sequentially by the agent.
    datagrams_reqs: RequestQueue<ConnectInProgress>,
    /// In progress [`OutgoingConnectRequest`]s originating from
    /// [`LayerConnect`](mirrord_protocol::outgoing::LayerConnect), related to
    /// [`NetProtocol::Stream`].
    ///
    /// These are processed sequentially by the agent.
    stream_reqs: RequestQueue<ConnectInProgress>,
    /// In progress [`OutgoingConnectRequest`]s originating from
    /// [`LayerConnectV2`](mirrord_protocol::outgoing::LayerConnectV2).
    ///
    /// These are processed in parallel by the agent.
    v2_reqs: HashMap<(Uid, NetProtocol), ConnectInProgress>,

    /// Per-interceptor FIFO queues for messages sent to the layer.
    interceptor_read_queues: HashMap<InterceptorId, InterceptorReadQueue>,
    /// For managing [`Interceptor`] tasks.
    background_tasks:
        Option<BackgroundTasks<InterceptorId, (Bytes, OwnedSemaphorePermit), io::Error>>,
    /// Per-interceptor FIFO queues for messages sent to the agent.
    agent_write_queues: HashMap<InterceptorId, AgentWriteQueue>,

    /// Whether TCP connect requests should be handled in a non-blocking way.
    ///
    /// See struct level docs for more info.
    non_blocking_tcp_connect: bool,
    /// Established version of the [`mirrord_protocol`].
    protocol_version: Option<Version>,

    /// Delay to apply to receive operations (Agent → Layer), in milliseconds.
    receive_delay_ms: u64,

    /// Delay to apply to transmit operations (Layer → Agent), in milliseconds.
    transmit_delay_ms: u64,

    /// Outgoing connection local IDs, by layer instance.
    ///
    /// Local IDs are random and generated in this proxy.
    /// We can't use [`ConnectionId`] returned from the agent,
    /// because we need some ID as soon as we receive the connect request from the layer.
    connections_in_layers: RemoteResources<u128>,
    /// Maps outgoing connection local IDs to local addresses of corresponding agent sockets.
    agent_local_addresses: HashMap<u128, SocketAddr>,
    /// Original connection metadata requested by the layer, keyed by active interceptor id.
    interceptor_connection_info: HashMap<InterceptorId, InterceptorConnectionInfo>,
    /// Connections that should no longer exchange bytes with the layer due to chaos.
    ///
    /// Translating: we have some chaos connection errors that can happen for ongoing connections,
    /// and there's no way to send back to the layer something like "Hey bro, timeout the
    /// connection on this socket.", so we block the interceptor, meaning the layer keeps sending
    /// `write`s, thinking everything is fine, until the user's app reaches a timeout on its own.
    chaos_blocked_interceptors: HashSet<InterceptorId>,

    /// State where we hold all the `ChaosRule`s for this intproxy.
    chaos_rx: ChaosWatcherRx,

    /// Session monitor event sender.
    monitor_tx: MonitorTx,
}

impl OutgoingProxy {
    /// Used when registering new [`Interceptor`] tasks in the [`BackgroundTasks`] struct.
    pub(crate) const CHANNEL_SIZE: usize = 512;

    /// Gets the [`InterceptorConnectionInfo`] for this connection with `interceptor_id`.
    ///
    /// We can use this to get connection information about ongoing connections, after they have
    /// been established (i.e. to get this information when we received a write message for this
    /// connection).
    fn connection_info(&self, interceptor_id: InterceptorId) -> Option<&InterceptorConnectionInfo> {
        self.interceptor_connection_info.get(&interceptor_id)
    }

    fn supports_connect_v2(&self) -> bool {
        self.protocol_version
            .as_ref()
            .is_some_and(|version| OUTGOING_CONNECT_V2.matches(version))
    }

    /// Creates a new instance, ready to run.
    ///
    /// # Params
    ///
    /// * `non_blocking_tcp_connect` - see struct level docs
    /// * `receive_delay_ms` - delay in milliseconds for receive operations (Agent → Layer)
    /// * `transmit_delay_ms` - delay in milliseconds for transmit operations (Layer → Agent)
    pub fn new(
        non_blocking_tcp_connect: bool,
        receive_delay_ms: u64,
        transmit_delay_ms: u64,
        chaos_rx: ChaosWatcherRx,
        monitor_tx: MonitorTx,
    ) -> Self {
        Self {
            datagrams_reqs: Default::default(),
            stream_reqs: Default::default(),
            v2_reqs: Default::default(),
            interceptor_read_queues: Default::default(),
            background_tasks: Default::default(),
            agent_write_queues: Default::default(),
            non_blocking_tcp_connect,
            protocol_version: Default::default(),
            receive_delay_ms,
            transmit_delay_ms,
            connections_in_layers: Default::default(),
            agent_local_addresses: Default::default(),
            interceptor_connection_info: Default::default(),
            chaos_blocked_interceptors: Default::default(),
            chaos_rx,
            monitor_tx,
        }
    }

    /// Emits the session monitor event for an outgoing connection, tagged with the chaos rule
    /// that targets it.
    ///
    /// Resolved here rather than in the session monitor because a selector is matched against
    /// the hostname the app asked for as well as the resolved address, and only the address
    /// survives into the event. Picks the winner by priority, the same way
    /// [`Self::chaos_effect_for_address`] does, so the two agree on which rule owns a connection.
    fn emit_outgoing_event(&self, request: &OutgoingConnectRequest) {
        let chaos_rule = self
            .chaos_rx
            .borrow()
            .iter()
            .filter(|rule| {
                rule.applies_to_address(
                    &request.remote_address,
                    request.protocol,
                    request.hostname(),
                )
            })
            .max_by_key(|rule| rule.priority)
            .map(|rule| rule.id);

        self.monitor_tx.emit(MonitorEvent::OutgoingConnection {
            address: format!("{}", request.remote_address),
            port: request.remote_address.get_port().unwrap_or(0),
            chaos_rule,
        });
    }

    /// Retrieves correct [`RequestQueue`] for the given [`NetProtocol`].
    fn queue(&mut self, protocol: NetProtocol) -> &mut RequestQueue<ConnectInProgress> {
        match protocol {
            NetProtocol::Datagrams => &mut self.datagrams_reqs,
            NetProtocol::Stream => &mut self.stream_reqs,
            NetProtocol::Seqpacket => unreachable!(
                "BUG: should not be possible to create a `SOCK_SEQPACKET` socket connection using this outdated queue!"
            ),
        }
    }

    /// Passes the data to the correct [`Interceptor`] task.
    /// Fails when the agent sends an error, because this error cannot be traced back to an exact
    /// connection.
    #[tracing::instrument(level = Level::TRACE, skip(self))]
    async fn handle_agent_read(
        &mut self,
        read: RemoteResult<DaemonRead>,
        protocol: NetProtocol,
    ) -> Result<(), OutgoingProxyError> {
        let DaemonRead {
            connection_id,
            bytes,
        } = read?;

        let id = InterceptorId {
            connection_id,
            protocol,
        };

        if self.chaos_blocked_interceptors.contains(&id) {
            return Ok(());
        }

        let delay = self
            .chaos_read_latency_for_connection(id)
            .unwrap_or_else(|| Duration::from_millis(self.receive_delay_ms));
        if self
            .queue_interceptor_command(id, InterceptorCommand::Data(bytes.0), delay)
            .await
            .not()
        {
            tracing::trace!(
                "{id} does not exist, received data for connection that is already closed"
            );
        }

        Ok(())
    }

    /// Handles agent's response to a connection request.
    /// Prepares a local socket and registers a new [`Interceptor`] task for this connection.
    /// Replies to the layer's request.
    #[tracing::instrument(level = Level::DEBUG, skip(self, message_bus), ret, err)]
    async fn handle_connect_response(
        &mut self,
        connect: RemoteResult<DaemonConnect>,
        protocol: NetProtocol,
        uid: Option<Uid>,
        message_bus: &mut MessageBus<Self>,
    ) -> Result<(), OutgoingProxyError> {
        let in_progress = match uid {
            Some(uid) => self.v2_reqs.remove(&(uid, protocol)),
            None => self
                .queue(protocol)
                .pop_front_with_data()
                .map(|(_, _, in_progress)| in_progress),
        };
        let Some(in_progress) = in_progress else {
            let message =
                match (uid, protocol) {
                    (Some(uid), NetProtocol::Datagrams) => {
                        DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::ConnectV2(DaemonConnectV2 {
                            uid,
                            connect,
                        }))
                    }
                    (None, NetProtocol::Datagrams) => {
                        DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Connect(connect))
                    }
                    (Some(uid), NetProtocol::Stream) => {
                        DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::ConnectV2(DaemonConnectV2 {
                            uid,
                            connect,
                        }))
                    }
                    (None, NetProtocol::Stream) => {
                        DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Connect(connect))
                    }
                    (Some(uid), NetProtocol::Seqpacket) => DaemonMessage::SeqpacketOutgoing(
                        DaemonSeqpacket::ConnectV2(DaemonConnectV2 { uid, connect }),
                    ),
                    (None, NetProtocol::Seqpacket) => {
                        return Err(OutgoingProxyError::UnexpectedSeqpacketConnect);
                    }
                };
            return Err(UnexpectedAgentMessage(message.into()).into());
        };

        let DaemonConnect {
            connection_id,
            remote_address,
            local_address,
        } = match connect {
            Ok(connect) => {
                tracing::info!(
                    address = %in_progress.remote_address,
                    elapsed = ?in_progress.requested_at.elapsed(),
                    "Outgoing connect request succeeded",
                );
                connect
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    address = %in_progress.remote_address,
                    elapsed = ?in_progress.requested_at.elapsed(),
                    "Outgoing connect request failed",
                );

                if in_progress.prepared_listener.is_none() {
                    message_bus
                        .send(ToLayer {
                            message: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Err(
                                error,
                            ))),
                            message_id: in_progress.message_id,
                            layer_id: in_progress.layer_id,
                        })
                        .await;
                }

                return Ok(());
            }
        };

        if let SocketAddress::Ip(addr) = &local_address {
            self.agent_local_addresses.insert(in_progress.id, *addr);
        }

        let prepared_socket = match in_progress.prepared_listener {
            Some(listener) => PreparedSocket::TcpListener(listener),
            None => {
                let prepared_socket = protocol.prepare_socket(remote_address).await?;
                let layer_address = prepared_socket.local_address()?;

                message_bus
                    .send(ToLayer {
                        message: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Ok(
                            OutgoingConnectResponse {
                                connection_id: in_progress.id,
                                layer_address,
                                in_cluster_address: Some(local_address),
                            },
                        ))),
                        message_id: in_progress.message_id,
                        layer_id: in_progress.layer_id,
                    })
                    .await;

                prepared_socket
            }
        };

        let id = InterceptorId {
            connection_id,
            protocol,
        };

        tracing::debug!(
            %id,
            remote_address = %in_progress.remote_address,
            "Starting interceptor task"
        );
        let write_budget = Arc::new(Semaphore::new(WRITE_BUDGET_BYTES));
        let interceptor = self.background_tasks.as_mut().unwrap().register(
            Interceptor::new(id, prepared_socket, write_budget),
            id,
            Self::CHANNEL_SIZE,
        );
        let agent_write_queue = AgentWriteQueue::new(message_bus.clone_agent_tx());
        let interceptor_read_queue = InterceptorReadQueue::new(interceptor);
        self.interceptor_connection_info.insert(
            id,
            InterceptorConnectionInfo {
                remote_address: in_progress.remote_address,
                hostname: in_progress.hostname,
            },
        );
        self.agent_write_queues.insert(id, agent_write_queue);
        self.interceptor_read_queues
            .insert(id, interceptor_read_queue);

        Ok(())
    }

    /// Saves the layer's request id and sends the connection request to the agent.
    async fn handle_connect_request(
        &mut self,
        message_id: MessageId,
        session_id: LayerId,
        request: OutgoingConnectRequest,
        message_bus: &mut MessageBus<Self>,
    ) -> Result<(), OutgoingProxyError> {
        let supports_connect_v2 = self.supports_connect_v2();

        #[cfg(target_os = "linux")]
        let supports_seqpacket = self
            .protocol_version
            .as_ref()
            .is_some_and(|version| OUTGOING_SEQPACKET.matches(version));

        #[cfg(not(target_os = "linux"))]
        let supports_seqpacket = false;

        // The intproxy serves no datagrams over Unix sockets, see `NetProtocolExt::prepare_socket`,
        // so it refuses them before the agent connects anything.
        let unix_datagrams = request.protocol == NetProtocol::Datagrams
            && matches!(request.remote_address, SocketAddress::Unix(..));
        if unix_datagrams
            || ((request.protocol == NetProtocol::Seqpacket) && supports_seqpacket.not())
        {
            message_bus
                .send(ToLayer {
                    message: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Err(
                        ResponseError::NotImplemented,
                    ))),
                    message_id,
                    layer_id: session_id,
                })
                .await;
            return Ok(());
        }

        // The chance for collision here is negligible.
        let connection_id = rand::random::<u128>();
        self.connections_in_layers.add(session_id, connection_id);

        let prepared_stream = if self.non_blocking_tcp_connect
            && request.protocol == NetProtocol::Stream
            && let SocketAddress::Ip(ip) = request.remote_address
        {
            let bind_addr = if ip.is_ipv4() {
                SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0)
            } else {
                SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0)
            };

            let listener = TcpListener::bind(bind_addr).await?;
            let addr = listener.local_addr()?;
            let to_layer = ToLayer {
                message_id,
                layer_id: session_id,
                message: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Ok(
                    OutgoingConnectResponse {
                        connection_id,
                        layer_address: addr.into(),
                        in_cluster_address: None,
                    },
                ))),
            };

            message_bus.send(to_layer).await;
            Some(listener)
        } else {
            None
        };

        let uid = if supports_connect_v2 {
            let request_uid = Uid::new_v4();
            self.v2_reqs.insert(
                (request_uid, request.protocol),
                ConnectInProgress {
                    prepared_listener: prepared_stream,
                    remote_address: request.remote_address.clone(),
                    hostname: request.hostname().cloned(),
                    requested_at: Instant::now(),
                    layer_id: session_id,
                    message_id,
                    id: connection_id,
                },
            );
            Some(request_uid)
        } else {
            self.queue(request.protocol).push_back_with_data(
                message_id,
                session_id,
                ConnectInProgress {
                    id: connection_id,
                    prepared_listener: prepared_stream,
                    remote_address: request.remote_address.clone(),
                    hostname: request.hostname().cloned(),
                    requested_at: Instant::now(),
                    layer_id: session_id,
                    message_id,
                },
            );
            None
        };

        let msg = request
            .protocol
            .wrap_agent_connect(request.remote_address, uid);

        message_bus.send_agent(msg).await;

        Ok(())
    }

    #[tracing::instrument(level = Level::INFO, skip_all, ret)]
    async fn handle_connection_refresh(
        &mut self,
        message_bus: &mut MessageBus<Self>,
        refresh: ConnectionRefresh,
    ) {
        match refresh {
            ConnectionRefresh::Start => {
                tracing::debug!("Closing all local connections");
                self.interceptor_connection_info.clear();
                self.chaos_blocked_interceptors.clear();
                self.background_tasks.as_mut().unwrap().clear();
                self.abort_all_agent_write_queues();
                self.abort_all_interceptor_read_queues();
                self.protocol_version = None;

                tracing::debug!(
                    responses = self.datagrams_reqs.len(),
                    "Flushing error responses to UDP connect requests"
                );
                while let Some((message_id, layer_id)) = self.datagrams_reqs.pop_front() {
                    message_bus
                        .send(ToLayer::from(AgentLostOutgoingResponse(
                            layer_id, message_id,
                        )))
                        .await;
                }

                tracing::debug!(
                    responses = self.stream_reqs.len(),
                    "Flushing error responses to TCP connect requests"
                );
                while let Some((message_id, layer_id)) = self.stream_reqs.pop_front() {
                    message_bus
                        .send(ToLayer::from(AgentLostOutgoingResponse(
                            layer_id, message_id,
                        )))
                        .await;
                }

                tracing::debug!(
                    responses = self.v2_reqs.len(),
                    "Flushing error responses to V2 connect requests"
                );
                for in_progress in std::mem::take(&mut self.v2_reqs).into_values() {
                    message_bus
                        .send(ToLayer::from(AgentLostOutgoingResponse(
                            in_progress.layer_id,
                            in_progress.message_id,
                        )))
                        .await;
                }

                // Reset protocol version since we'll need another negotiation
                // round for the new connection.
                self.protocol_version = None;
            }
            ConnectionRefresh::End(tx_handle) => {
                message_bus.set_agent_tx(tx_handle);
            }
            ConnectionRefresh::Request => {}
        }
    }

    #[tracing::instrument(level = Level::DEBUG, skip(self, message_bus), ret, err(level = Level::DEBUG))]
    async fn handle_layer_request(
        &mut self,
        request: OutgoingRequest,
        layer_id: LayerId,
        message_id: MessageId,
        message_bus: &mut MessageBus<Self>,
    ) -> Result<(), OutgoingProxyError> {
        match request {
            OutgoingRequest::Connect(req) => {
                self.handle_connect_request(message_id, layer_id, req, message_bus)
                    .await
            }
            OutgoingRequest::ConnMetadata(req) => {
                let response =
                    self.agent_local_addresses.get(&req.conn_id).copied().map(
                        |in_cluster_address| OutgoingConnMetadataResponse { in_cluster_address },
                    );
                let to_layer = ToLayer {
                    message_id,
                    layer_id,
                    message: ProxyToLayerMessage::Outgoing(OutgoingResponse::ConnMetadata(
                        response,
                    )),
                };
                message_bus.send(to_layer).await;
                Ok(())
            }
            OutgoingRequest::Close(req) => {
                if self.connections_in_layers.remove(layer_id, req.conn_id) {
                    self.agent_local_addresses.remove(&req.conn_id);
                }
                Ok(())
            }
        }
    }
}

/// Messages consumed by the [`OutgoingProxy`] running as a [`BackgroundTask`].
pub enum OutgoingProxyMessage {
    AgentStream(DaemonTcpOutgoing),
    AgentDatagrams(DaemonUdpOutgoing),
    AgentSeqpacket(DaemonSeqpacket),
    AgentProtocolVersion(Version),
    Layer(OutgoingRequest, MessageId, LayerId),
    DeferredConnect(DeferredConnection),
    ConnectionRefresh(ConnectionRefresh),
    LayerForked(LayerForked),
    LayerClosed(LayerClosed),
}

impl BackgroundTask for OutgoingProxy {
    type Error = OutgoingProxyError;
    type MessageIn = OutgoingProxyMessage;
    type MessageOut = ProxyMessage;

    #[tracing::instrument(level = Level::INFO, name = "outgoing_proxy_main_loop", skip_all, ret, err)]
    async fn run(&mut self, message_bus: &mut MessageBus<Self>) -> Result<(), Self::Error> {
        match &mut self.background_tasks {
            Some(tasks) => tasks.set_agent_tx(message_bus.clone_agent_tx()),
            None => {
                self.background_tasks = Some(BackgroundTasks::new(message_bus.clone_agent_tx()))
            }
        };

        loop {
            tokio::select! {
                msg = message_bus.recv() => match msg {
                    None => {
                        tracing::debug!("Message bus closed, exiting");
                        break Ok(());
                    },
                    Some(OutgoingProxyMessage::AgentStream(req)) => match req {
                        DaemonTcpOutgoing::Close(close) => {
                            let id = InterceptorId { connection_id: close, protocol: NetProtocol::Stream};
                            self.abort_agent_write_queue(&id);
                            if self.chaos_blocked_interceptors.contains(&id).not() {
                                self.interceptor_connection_info.remove(&id);
                                self.finish_interceptor_read_queue(id, InterceptorCommand::Shutdown, Duration::ZERO).await;
                            }
                        },
                        DaemonTcpOutgoing::Read(read) => self.handle_agent_read(read, NetProtocol::Stream).await?,
                        DaemonTcpOutgoing::Connect(connect) => self.handle_connect_response(connect, NetProtocol::Stream, None, message_bus).await?,
                        DaemonTcpOutgoing::ConnectV2(connect) => self.handle_connect_response(
                            connect.connect,
                            NetProtocol::Stream,
                            Some(connect.uid),
                            message_bus,
                        ).await?,
                    }
                    Some(OutgoingProxyMessage::AgentDatagrams(req)) => match req {
                        DaemonUdpOutgoing::Close(close) => {
                            let id = InterceptorId { connection_id: close, protocol: NetProtocol::Datagrams};
                            self.abort_agent_write_queue(&id);
                            if self.chaos_blocked_interceptors.contains(&id).not() {
                                self.interceptor_connection_info.remove(&id);
                                self.finish_interceptor_read_queue(id, InterceptorCommand::Shutdown, Duration::ZERO).await;
                            }
                        }
                        DaemonUdpOutgoing::Read(read) => self.handle_agent_read(read, NetProtocol::Datagrams).await?,
                        DaemonUdpOutgoing::Connect(connect) => self.handle_connect_response(connect, NetProtocol::Datagrams, None, message_bus).await?,
                        DaemonUdpOutgoing::ConnectV2(connect) => self.handle_connect_response(
                            connect.connect,
                            NetProtocol::Datagrams,
                            Some(connect.uid),
                            message_bus,
                        ).await?,
                    }
                    Some(OutgoingProxyMessage::AgentSeqpacket(req)) => match req {
                        DaemonSeqpacket::Close(close) => {
                            let id = InterceptorId { connection_id: close, protocol: NetProtocol::Seqpacket };
                            self.abort_agent_write_queue(&id);
                            if self.chaos_blocked_interceptors.contains(&id).not() {
                                self.interceptor_connection_info.remove(&id);
                                self.finish_interceptor_read_queue(id, InterceptorCommand::Shutdown, Duration::ZERO).await;
                            }
                        }
                        DaemonSeqpacket::Read(read) => self.handle_agent_read(read, NetProtocol::Seqpacket).await?,
                        DaemonSeqpacket::ConnectV2(connect) => self.handle_connect_response(
                            connect.connect,
                            NetProtocol::Seqpacket,
                            Some(connect.uid),
                            message_bus,
                        ).await?,
                    }
                    Some(OutgoingProxyMessage::Layer(request, message_id, layer_id)) => match request {
                        OutgoingRequest::Connect(connect) => {
                            self.emit_outgoing_event(&connect);

                            if self.chaos_effect_for_connect_error(&connect, message_id, layer_id, message_bus).await.is_break() {
                                continue;
                            }

                            self.handle_connect_request(message_id, layer_id, connect, message_bus).await?;
                        }
                        request => {
                            self.handle_layer_request(request, layer_id, message_id, message_bus).await?;
                        }
                    },
                    Some(OutgoingProxyMessage::DeferredConnect(DeferredConnection {
                        request,
                        message_id,
                        layer_id,
                    })) => {
                        self.handle_connect_request(message_id, layer_id, request, message_bus).await?;
                    }
                    Some(OutgoingProxyMessage::LayerForked(forked)) => {
                        self.connections_in_layers.clone_all(forked.parent, forked.child);
                    }
                    Some(OutgoingProxyMessage::LayerClosed(closed)) => {
                        for id in self.connections_in_layers.remove_all(closed.id) {
                            self.agent_local_addresses.remove(&id);
                        }
                    }
                    Some(OutgoingProxyMessage::ConnectionRefresh(refresh)) => self.handle_connection_refresh(message_bus, refresh).await,
                    Some(OutgoingProxyMessage::AgentProtocolVersion(version)) => {
                        self.protocol_version.replace(version);
                    }
                },

                Some(task_update) = self.background_tasks.as_mut().unwrap().next() => match task_update {
                    (id, TaskUpdate::Message((bytes, permit))) => {
                        if self.chaos_blocked_interceptors.contains(&id) {
                            continue;
                        }

                        if let Some(effect) = self.chaos_connection_error_for_ongoing_connection(id) {
                            let delay = effect.after;
                            self.chaos_blocked_interceptors.insert(id);

                            match effect.error_type {
                                ConnectionErrorType::Reset => {
                                    self.interceptor_connection_info.remove(&id);

                                    let close_msg = id.protocol.wrap_agent_close(id.connection_id);
                                    self.finish_agent_write_queue(id, close_msg, delay).await;
                                    self.finish_interceptor_read_queue(id, InterceptorCommand::Reset, delay).await;
                                }
                                ConnectionErrorType::TimedOut => {
                                    self.interceptor_connection_info.remove(&id);
                                    self.abort_agent_write_queue(&id);
                                    self.queue_interceptor_command(id, InterceptorCommand::Stall, delay).await;
                                }
                                ConnectionErrorType::Refused => {
                                    unreachable!("BUG: we should never get a Refused or Unknown here, \
                                        please report it to us!")
                                }
                            }
                            continue;
                        }

                        let delay = self
                            .chaos_write_latency_for_connection(id)
                            .unwrap_or_else(|| Duration::from_millis(self.transmit_delay_ms));
                        let msg = id.protocol.wrap_agent_write(id.connection_id, bytes);
                        self.queue_agent_message(id, msg, delay, Some(permit)).await;
                    }
                    (id, TaskUpdate::Finished(res)) => {
                        match res {
                            Ok(()) => tracing::debug!(%id, "Interceptor finished"),
                            Err(TaskError::Error(error)) => {
                                tracing::warn!(%id, %error, "Interceptor failed");
                            }
                            Err(TaskError::Panic) => {
                                tracing::error!(%id, "Interceptor panicked");
                            }
                        }

                        let was_chaos_blocked = self.chaos_blocked_interceptors.remove(&id);

                        if self.abort_interceptor_read_queue(&id) {
                            self.interceptor_connection_info.remove(&id);
                            tracing::trace!(%id, "Local connection closed, notifying the agent");
                            let msg = id.protocol.wrap_agent_close(id.connection_id);
                            self.finish_agent_write_queue(id, msg, Duration::ZERO).await;
                        } else if was_chaos_blocked {
                            self.interceptor_connection_info.remove(&id);
                        }
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::net::SocketAddr;

    use mirrord_intproxy_protocol::{
        LayerId, NetProtocol, OutgoingConnectRequest, OutgoingConnectRequestMetadata,
        OutgoingRequest, OutgoingResponse, ProxyToLayerMessage,
    };
    use mirrord_protocol::{
        ClientMessage,
        outgoing::{
            DaemonConnect, LayerConnect, SocketAddress,
            tcp::{DaemonTcpOutgoing, LayerTcpOutgoing},
        },
    };
    use mirrord_protocol_io::Connection;
    use tokio::sync::watch;

    use crate::{
        background_tasks::{BackgroundTasks, TaskUpdate},
        main_tasks::{ConnectionRefresh, ProxyMessage, ToLayer},
        proxies::outgoing::{OutgoingProxy, OutgoingProxyError, OutgoingProxyMessage},
        session_monitor::{MonitorTx, chaos::ChaosWatcherRx},
    };

    /// The proxy refuses the request of a Unix datagram connection, which it can't serve, with
    /// `NotImplemented`, before the agent connects anything, rather than failing once the agent
    /// has connected.
    #[tokio::test]
    async fn unix_datagrams_are_refused() {
        let (connection, _, _out) = Connection::dummy();
        let (_, chaos_rx) = watch::channel(Default::default());
        let mut background_tasks: BackgroundTasks<(), ProxyMessage, OutgoingProxyError> =
            BackgroundTasks::new(connection.tx_handle());
        let outgoing = background_tasks.register(
            OutgoingProxy::new(
                false,
                0,
                0,
                ChaosWatcherRx::new(chaos_rx),
                MonitorTx::disabled(),
            ),
            (),
            8,
        );

        outgoing
            .send(OutgoingProxyMessage::Layer(
                OutgoingRequest::Connect(OutgoingConnectRequest {
                    remote_address: SocketAddress::Unix(
                        mirrord_protocol::outgoing::UnixAddr::Pathname("/run/app.sock".into()),
                    ),
                    protocol: NetProtocol::Datagrams,
                    metadata: OutgoingConnectRequestMetadata::default(),
                }),
                0,
                LayerId(0),
            ))
            .await;

        let message =
            tokio::time::timeout(std::time::Duration::from_secs(5), background_tasks.next())
                .await
                .expect("the layer got no response")
                .unwrap()
                .1
                .unwrap_message();
        core::assert_matches!(
            message,
            ProxyMessage::ToLayer(ToLayer {
                message: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Err(
                    mirrord_protocol::ResponseError::NotImplemented,
                ))),
                ..
            })
        );
    }

    /// Verifies that the outgoing proxy can handle operator reconnect
    /// when there is an open connection.
    #[tokio::test]
    async fn clear_on_reconnect() {
        let peer_addr = "1.1.1.1:80".parse::<SocketAddr>().unwrap();
        let (connection, _, out) = Connection::dummy();

        let (_, chaos_rx) = watch::channel(Default::default());

        let mut background_tasks: BackgroundTasks<(), ProxyMessage, OutgoingProxyError> =
            BackgroundTasks::new(connection.tx_handle());

        let outgoing = background_tasks.register(
            OutgoingProxy::new(
                false,
                0,
                0,
                ChaosWatcherRx::new(chaos_rx),
                MonitorTx::disabled(),
            ),
            (),
            8,
        );

        for i in 0..=1 {
            // Layer wants to make an outgoing connection.
            outgoing
                .send(OutgoingProxyMessage::Layer(
                    OutgoingRequest::Connect(OutgoingConnectRequest {
                        remote_address: SocketAddress::Ip(peer_addr),
                        protocol: NetProtocol::Stream,
                        metadata: OutgoingConnectRequestMetadata::default(),
                    }),
                    i,
                    LayerId(0),
                ))
                .await;
            let message = out.next().await.unwrap();
            assert_eq!(
                message,
                ClientMessage::TcpOutgoing(LayerTcpOutgoing::Connect(LayerConnect {
                    remote_address: SocketAddress::Ip(peer_addr),
                })),
            );

            // Operator confirms with connection id 0.
            outgoing
                .send(OutgoingProxyMessage::AgentStream(
                    DaemonTcpOutgoing::Connect(Ok(DaemonConnect {
                        connection_id: 0,
                        remote_address: SocketAddress::Ip(peer_addr),
                        local_address: SocketAddress::Ip("127.0.0.1:1337".parse().unwrap()),
                    })),
                ))
                .await;
            let message = background_tasks.next().await.unwrap().1.unwrap_message();
            match message {
                ProxyMessage::ToLayer(ToLayer {
                    message_id,
                    layer_id: LayerId(0),
                    message: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Ok(..))),
                }) => {
                    assert_eq!(message_id, i);
                }
                other => panic!("unexpected message from outgoing proxy: {other:?}"),
            }

            // Connection with the operator was reset.
            outgoing
                .send(OutgoingProxyMessage::ConnectionRefresh(
                    ConnectionRefresh::Start,
                ))
                .await;

            outgoing
                .send(OutgoingProxyMessage::ConnectionRefresh(
                    ConnectionRefresh::End(connection.tx_handle()),
                ))
                .await;
        }

        std::mem::drop(outgoing);
        match background_tasks.next().await.unwrap() {
            ((), TaskUpdate::Finished(Ok(()))) => {}
            other => panic!("unexpected update from the outgoing proxy: {other:?}"),
        }
    }
}
