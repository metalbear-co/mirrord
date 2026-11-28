//! The remote network of the [fake intproxy](super::fake_intproxy).
//!
//! Each outgoing TCP connection to `REMOTE_IP:`[`REMOTE_PORT`] gets a TCP server of its own, on a
//! local socket bound to `127.0.0.1:0`, whose backlog is full. The kernel then drops the SYNs of
//! the connects to the server, so the connects never complete. The fake gives the socket's address
//! as the `layer_address`, and the supervisor connects the program's socket to that address.
//!
//! The connections to other addresses are refused. The response of a connect has no pod address,
//! so that the supervisor asks for it, and the metadata then gives [`POD_IP`] with a port of its
//! own for each connection. Closing a connection stops its server.
//!
//! For the incoming traffic, the fake registers a port subscription as soon as it gets the
//! `PortSubscribe`, as the intproxy does, and answers it with a success. When it answers, it
//! connects to the subscribed listener, and then again every [`HEALTH_CHECK_INTERVAL`], and closes
//! each connection right away, like the TCP health check of a kubelet, until the subscription is
//! undone.
//!
//! As the intproxy does, the fake knows the metadata of the connections that it made itself, by
//! their listening address and their local address. It answers the `ConnMetadataRequest` of such a
//! connection with the peer [`KUBELET_IP`] at the connection's real source port, and with the
//! local address [`POD_IP`]. It answers the request of any other connection, like the program's
//! connection to its own listener, with the connection's real peer and the IP of the listening
//! address.
//!
//! The [`NetHooks`] make some requests hang or answer late, for the tests of a remote that doesn't
//! answer.

use std::{
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use mirrord_intproxy_protocol::{
    ConnMetadataRequest, ConnMetadataResponse, ListeningOn, NetProtocol,
    OutgoingConnMetadataResponse, OutgoingConnectRequest, OutgoingConnectResponse, PortSubscribe,
    PortUnsubscribe,
};
use mirrord_protocol::{RemoteResult, ResponseError, outgoing::SocketAddress};
use tokio::net::{TcpSocket, TcpStream};
use tokio_util::task::AbortOnDropHandle;

/// The address of the remote server, from TEST-NET-1, so that traffic that the layer would leak
/// to the local network never reaches a real host.
pub const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// The port of the remote server.
pub const REMOTE_PORT: u16 = 80;

/// The pod's address in the metadata of the outgoing connections and of the health checks'
/// connections (see the module's docs).
pub const POD_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 42);

/// The peer in the metadata of the health checks' connections (see the module's docs).
pub const KUBELET_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

/// How often the fake connects to a subscribed listener (see the module's docs).
pub const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// A kind of network request that [`NetHooks`] can delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetRequest {
    /// `ConnMetadataRequest`, the metadata request of an accepted connection.
    IncomingMetadata,
}

/// The network requests that the fake intproxy never answers, or answers late.
#[derive(Debug, Default, Clone)]
pub struct NetHooks {
    /// The requests that the fake never answers.
    pub hang: Vec<NetRequest>,

    /// The requests that the fake answers after [`Self::slow_delay`].
    pub slow: Vec<NetRequest>,

    /// How long the fake waits before it answers the requests of [`Self::slow`].
    pub slow_delay: Duration,
}

impl NetHooks {
    /// How long the fake waits before it answers `request`, or [`None`] if it never answers it.
    pub fn delay(&self, request: NetRequest) -> Option<Duration> {
        if self.hang.contains(&request) {
            None
        } else if self.slow.contains(&request) {
            Some(self.slow_delay)
        } else {
            Some(Duration::ZERO)
        }
    }
}

/// The remote network, which all the sessions of a fake intproxy share.
#[derive(Default)]
pub struct RemoteNet {
    hooks: NetHooks,

    /// The id of the next connection.
    next_id: AtomicU64,

    /// The task of the server of each open connection, by id. Dropping a task aborts it.
    connections: Mutex<HashMap<u128, AbortOnDropHandle<()>>>,

    /// The task of the health checks of each subscription, by listening address. The task is
    /// [`None`] until the fake answers the subscription.
    subscriptions: Mutex<HashMap<SocketAddr, Option<AbortOnDropHandle<()>>>>,

    /// The listening address and the local address of every connection that the health checks
    /// made. The fake knows the metadata of these connections (see the module's docs).
    health_check_connections: Arc<Mutex<HashSet<(SocketAddr, SocketAddr)>>>,
}

impl RemoteNet {
    pub fn new(hooks: NetHooks) -> Self {
        Self {
            hooks,
            ..Default::default()
        }
    }

    pub fn hooks(&self) -> &NetHooks {
        &self.hooks
    }

    fn connections(&self) -> MutexGuard<'_, HashMap<u128, AbortOnDropHandle<()>>> {
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Creates a connection with a server of its own (see the module's docs).
    pub async fn connect(
        &self,
        request: OutgoingConnectRequest,
    ) -> RemoteResult<OutgoingConnectResponse> {
        let remote = SocketAddr::from((REMOTE_IP, REMOTE_PORT));
        if request.remote_address != SocketAddress::Ip(remote)
            || request.protocol != NetProtocol::Stream
        {
            return Err(io::Error::from_raw_os_error(libc::ECONNREFUSED).into());
        }

        let socket = TcpSocket::new_v4()?;
        socket.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        // With a backlog of 0, the first connection fills the queue.
        let listener = socket.listen(0)?;
        let address = listener.local_addr()?;
        let filler = TcpStream::connect(address).await?;
        let server = tokio::spawn(async move {
            let _held = (listener, filler);
            std::future::pending::<()>().await
        });

        let connection_id = u128::from(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.connections()
            .insert(connection_id, AbortOnDropHandle::new(server));
        Ok(OutgoingConnectResponse {
            connection_id,
            layer_address: address.into(),
            in_cluster_address: None,
        })
    }

    /// The metadata of an open connection, which holds its pod address, or [`None`] if the
    /// connection isn't open.
    pub fn metadata(&self, conn_id: u128) -> Option<OutgoingConnMetadataResponse> {
        self.connections()
            .contains_key(&conn_id)
            .then(|| OutgoingConnMetadataResponse {
                in_cluster_address: SocketAddr::new(
                    POD_IP.into(),
                    40000 + (conn_id % 20000) as u16,
                ),
            })
    }

    /// Closes a connection, which stops its server.
    pub fn close(&self, conn_id: u128) {
        self.connections().remove(&conn_id);
    }

    fn subscriptions(&self) -> MutexGuard<'_, HashMap<SocketAddr, Option<AbortOnDropHandle<()>>>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers the subscription of a `PortSubscribe` (see the module's docs).
    pub fn subscribe(&self, request: &PortSubscribe) {
        let ListeningOn::Socket(address) = request.listening_on else {
            panic!("the fake intproxy got a subscription of a hostname: {request:?}");
        };
        self.subscriptions().entry(address).or_default();
    }

    /// Answers a subscription and starts its health checks, unless the subscription was undone
    /// meanwhile.
    pub fn confirm_subscription(&self, request: &PortSubscribe) -> RemoteResult<()> {
        let ListeningOn::Socket(address) = request.listening_on else {
            return Err(ResponseError::NotImplemented);
        };
        if let Some(task) = self.subscriptions().get_mut(&address) {
            task.get_or_insert_with(|| {
                AbortOnDropHandle::new(tokio::spawn(health_checks_of(
                    address,
                    self.health_check_connections.clone(),
                )))
            });
        }

        Ok(())
    }

    /// Undoes the subscription of a `PortUnsubscribe`.
    pub fn unsubscribe(&self, request: PortUnsubscribe) {
        let ListeningOn::Socket(address) = request.listening_on else {
            panic!("the fake intproxy got an unsubscription of a hostname: {request:?}");
        };
        self.subscriptions().remove(&address);
    }

    /// Answers the `ConnMetadataRequest` of an accepted connection with fake addresses (see the
    /// module's docs).
    pub fn incoming_metadata(&self, request: &ConnMetadataRequest) -> ConnMetadataResponse {
        let known = self
            .health_check_connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(request.listener_address, request.peer_address));
        if !known {
            return ConnMetadataResponse {
                remote_source: request.peer_address,
                local_address: request.listener_address.ip(),
            };
        }

        ConnMetadataResponse {
            remote_source: SocketAddr::new(KUBELET_IP.into(), request.peer_address.port()),
            local_address: POD_IP.into(),
        }
    }
}

/// Connects to the listener at `listening_on` every [`HEALTH_CHECK_INTERVAL`], the first time right
/// away, and closes each connection right away (see the module's docs). As the intproxy does, it
/// connects to loopback when the listener is bound to the unspecified address. It records each
/// connection in `made`, for [`RemoteNet::health_check_connections`].
async fn health_checks_of(
    listening_on: SocketAddr,
    made: Arc<Mutex<HashSet<(SocketAddr, SocketAddr)>>>,
) {
    let mut address = listening_on;
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(..) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(..) => Ipv6Addr::LOCALHOST.into(),
        });
    }

    let mut interval = tokio::time::interval(HEALTH_CHECK_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let connection = async {
            let socket = match address {
                SocketAddr::V4(..) => TcpSocket::new_v4(),
                SocketAddr::V6(..) => TcpSocket::new_v6(),
            }?;
            // The socket is bound before the connect, so that the fake knows the connection before
            // the program accepts it.
            socket.bind(SocketAddr::new(address.ip(), 0))?;
            made.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert((listening_on, socket.local_addr()?));
            socket.connect(address).await
        };
        let _ = tokio::time::timeout(HEALTH_CHECK_INTERVAL, connection).await;
    }
}
