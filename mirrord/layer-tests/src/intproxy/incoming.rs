//! The helpers of [`TestIntProxy`] for the incoming traffic: the subscriptions of the app's
//! listeners, and the remote connections that the test sends to them as the agent.
//!
//! Both layers send a subscription to the intproxy for each listener, and the intproxy sends the
//! agent one subscription for each port, and unsubscribes the port once the last listener of the
//! port is gone. For each remote connection that the agent sends, the intproxy connects to the
//! listener of the port, and answers the layer's request for the connection's remote addresses
//! with the addresses that the agent sent.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::pin,
};

use mirrord_intproxy_protocol::PortSubscription;
use mirrord_protocol::{
    ClientMessage, ConnectionId, DaemonMessage, Port, RemoteResult,
    tcp::{DaemonTcp, LayerTcp, LayerTcpSteal, MirrorType, NewTcpConnectionV1},
};

use super::TestIntProxy;

/// The peer of the remote connections that the tests send, with the IP that the test programs of
/// the incoming traffic expect by default (`REMOTE_PEER_IP` in
/// `mirrord/layer-linux/apps/common/src/incoming.rs`).
pub const REMOTE_PEER: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 41000));

impl TestIntProxy {
    /// Receives the next message for the agent, which must subscribe a port, and returns the
    /// subscription without answering it.
    pub async fn recv_subscription(&mut self) -> PortSubscription {
        let message = self.recv().await;

        subscription_of(&message)
            .unwrap_or_else(|| panic!("expected the subscription of a port, got {message:?}"))
    }

    /// Answers `subscription` with `result`, a success with the subscription's port, or the error
    /// that refuses it.
    pub async fn answer_subscription(
        &mut self,
        subscription: &PortSubscription,
        result: RemoteResult<Port>,
    ) {
        let message = match subscription {
            PortSubscription::Mirror(..) => DaemonMessage::Tcp(DaemonTcp::SubscribeResult(result)),
            PortSubscription::Steal(..) => {
                DaemonMessage::TcpSteal(DaemonTcp::SubscribeResult(result))
            }
        };
        self.send(message).await;
    }

    /// Receives the next message for the agent, which must subscribe a port, confirms the
    /// subscription, and returns it.
    pub async fn expect_subscription(&mut self) -> PortSubscription {
        let subscription = self.recv_subscription().await;
        self.answer_subscription(&subscription, Ok(port_of(&subscription)))
            .await;

        subscription
    }

    /// Sends a remote connection from `peer` to `local_ip` on the port of `subscription`, which
    /// the intproxy makes to the app's listener, and returns the connection's id. The layer gives
    /// the app these addresses as the connection's peer and local address.
    pub async fn send_remote_connection(
        &mut self,
        subscription: &PortSubscription,
        peer: SocketAddr,
        local_ip: IpAddr,
    ) -> ConnectionId {
        let connection_id = self.num_connections;
        self.num_connections += 1;

        let connection = DaemonTcp::NewConnectionV1(NewTcpConnectionV1 {
            connection_id,
            remote_address: peer.ip(),
            destination_port: port_of(subscription),
            source_port: peer.port(),
            local_address: local_ip,
        });
        let message = match subscription {
            PortSubscription::Mirror(..) => DaemonMessage::Tcp(connection),
            PortSubscription::Steal(..) => DaemonMessage::TcpSteal(connection),
        };
        self.send(message).await;

        connection_id
    }

    /// Receives messages for the agent until the unsubscription of the port of `subscription`.
    /// Accepts the messages of the remote connections that come before it: their unsubscriptions,
    /// once the app closes them, and the data that the app sends on a stolen connection.
    pub async fn expect_unsubscription(&mut self, subscription: &PortSubscription) {
        let port = port_of(subscription);

        loop {
            match self.recv().await {
                ClientMessage::Tcp(LayerTcp::PortUnsubscribe(unsubscribed))
                | ClientMessage::TcpSteal(LayerTcpSteal::PortUnsubscribe(unsubscribed))
                    if unsubscribed == port =>
                {
                    break;
                }
                ClientMessage::Tcp(LayerTcp::ConnectionUnsubscribe(..))
                | ClientMessage::TcpSteal(
                    LayerTcpSteal::ConnectionUnsubscribe(..) | LayerTcpSteal::Data(..),
                ) => {}
                other => panic!("expected the unsubscription of the port {port}, got {other:?}"),
            }
        }
    }

    /// Confirms each subscription of the app, and accepts the unsubscriptions, until `until`
    /// completes, and returns its output. Any other message for the agent fails the test.
    ///
    /// The tests use it when their app subscribes and unsubscribes ports while it runs, and sends
    /// the agent nothing else, for example when the app connects only to its own listeners.
    pub async fn serve_subscriptions<T>(&mut self, until: impl Future<Output = T>) -> T {
        let mut until = pin!(until);
        let mut connected = true;

        loop {
            tokio::select! {
                output = &mut until => break output,

                message = self.try_recv(), if connected => match message {
                    Some(
                        ClientMessage::Tcp(LayerTcp::PortUnsubscribe(..))
                        | ClientMessage::TcpSteal(LayerTcpSteal::PortUnsubscribe(..)),
                    ) => {}
                    Some(message) => {
                        let subscription = subscription_of(&message).unwrap_or_else(|| {
                            panic!("expected only subscriptions, got {message:?}")
                        });
                        self.answer_subscription(&subscription, Ok(port_of(&subscription)))
                            .await;
                    }
                    None => connected = false,
                },
            }
        }
    }
}

/// The subscription that `message` for the agent makes, or [`None`] if it subscribes no port.
fn subscription_of(message: &ClientMessage) -> Option<PortSubscription> {
    match message {
        ClientMessage::Tcp(LayerTcp::PortSubscribe(port)) => {
            Some(PortSubscription::Mirror(MirrorType::All(*port)))
        }
        ClientMessage::Tcp(LayerTcp::PortSubscribeFilteredHttp(port, filter)) => Some(
            PortSubscription::Mirror(MirrorType::FilteredHttp(*port, filter.clone())),
        ),
        ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(steal)) => {
            Some(PortSubscription::Steal(steal.clone()))
        }
        _ => None,
    }
}

/// The port that `subscription` subscribes.
fn port_of(subscription: &PortSubscription) -> Port {
    match subscription {
        PortSubscription::Mirror(mirror) => mirror.get_port(),
        PortSubscription::Steal(steal) => steal.get_port(),
    }
}
