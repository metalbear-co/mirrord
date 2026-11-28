//! The helpers of the DNS tests: the connections to the names that the app resolved.

use std::net::SocketAddr;

use mirrord_protocol::{
    ClientMessage, DaemonMessage,
    outgoing::{
        DaemonRead, LayerWrite,
        tcp::{DaemonTcpOutgoing, LayerTcpOutgoing},
    },
};

use super::TestIntProxy;

impl TestIntProxy {
    /// Accepts the app's next outgoing TCP connection as `connection_id`, and echoes what the app
    /// writes on it until the app shuts it down. Returns the address that the app connected to.
    ///
    /// The messages before the connect request must be the ones that [`Self::try_recv`] answers
    /// by itself, like the name resolutions after [`Self::answer_names`].
    pub async fn echo_tcp_connection(&mut self, connection_id: u64) -> SocketAddr {
        let (uid, address) = self.recv_tcp_connect().await;
        let local_address = "10.0.0.42:41000".parse().expect("a socket address");
        self.send_tcp_connect_ok(uid, connection_id, address, local_address)
            .await;

        loop {
            let bytes = match self.recv().await {
                ClientMessage::TcpOutgoing(LayerTcpOutgoing::Write(LayerWrite {
                    connection_id: written,
                    bytes,
                })) if written == connection_id => bytes,
                other => panic!("expected a write on the echoed connection, got {other:?}"),
            };

            // The intproxy sends an empty write when the app shuts the connection down, and keeps
            // the connection until the agent closes it.
            if bytes.is_empty() {
                self.send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Close(
                    connection_id,
                )))
                .await;
                break address;
            }

            self.send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Read(Ok(
                DaemonRead {
                    connection_id,
                    bytes,
                },
            ))))
            .await;
        }
    }
}
