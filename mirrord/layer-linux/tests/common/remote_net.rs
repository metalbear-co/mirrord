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

use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use mirrord_intproxy_protocol::{
    NetProtocol, OutgoingConnMetadataResponse, OutgoingConnectRequest, OutgoingConnectResponse,
};
use mirrord_protocol::{RemoteResult, outgoing::SocketAddress};
use tokio::net::{TcpSocket, TcpStream};
use tokio_util::task::AbortOnDropHandle;

/// The address of the remote server, from TEST-NET-1, so that traffic that the layer would leak
/// to the local network never reaches a real host.
pub const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// The port of the remote server.
pub const REMOTE_PORT: u16 = 80;

/// The pod's address in the metadata of the outgoing connections (see the module's docs).
pub const POD_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 42);

/// The remote network, which all the sessions of a fake intproxy share.
#[derive(Default)]
pub struct RemoteNet {
    /// The id of the next connection.
    next_id: AtomicU64,

    /// The task of the server of each open connection, by id. Dropping a task aborts it.
    connections: Mutex<HashMap<u128, AbortOnDropHandle<()>>>,
}

impl RemoteNet {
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
}
