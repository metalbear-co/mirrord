//! The helpers of [`TestIntProxy`] that play the remote peers of the app's outgoing traffic: they
//! answer the connect requests that the intproxy sends for the app's connections, and the data
//! that the app sends on them.
//!
//! Both layers ask the intproxy for a connection when the app connects a socket to a remote
//! address, or sends a datagram to one, and the intproxy then relays the app's data as
//! [`Outgoing::Write`]s. The layers close the connections at different times: the seccomp layer,
//! for example, closes a connection once the kernel has destroyed the app's socket. So the helpers
//! that expect a connect request or data skip the closes and the empty writes that end the TCP
//! streams.

use std::net::SocketAddr;

use mirrord_protocol::{
    ClientMessage, ConnectionId, DaemonMessage, Payload,
    outgoing::{
        DaemonConnect, DaemonConnectV2, DaemonRead, LayerClose, LayerConnectV2, LayerWrite,
        SocketAddress, UnixAddr,
        tcp::{DaemonTcpOutgoing, LayerTcpOutgoing},
        udp::{DaemonUdpOutgoing, LayerUdpOutgoing},
    },
    uid::Uid,
};

use super::{POD_IP, TestIntProxy};

/// The protocol of an outgoing connection, which decides the messages that carry it. A Unix stream
/// goes through the remote as [`Protocol::Tcp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Protocol {
    Tcp,
    Udp,
}

/// A message of the app's outgoing traffic, as the intproxy sends it to the agent.
#[derive(Debug)]
pub enum Outgoing {
    /// A request for a connection to `remote`, which the test answers with
    /// [`TestIntProxy::answer_connect`], or leaves unanswered like a remote that doesn't respond.
    Connect {
        protocol: Protocol,
        uid: Uid,
        remote: SocketAddress,
    },

    /// Data that the app sent on a connection, or none for the end of a TCP stream, once the app
    /// has shut its side down or closed its socket.
    Write {
        protocol: Protocol,
        connection_id: ConnectionId,
        bytes: Payload,
    },

    /// The close of a connection, once the app has closed its socket.
    Close {
        protocol: Protocol,
        connection_id: ConnectionId,
    },
}

impl TestIntProxy {
    /// Receives the next message of the app's outgoing traffic. Panics on any other message.
    pub async fn recv_outgoing(&mut self) -> Outgoing {
        match self.recv().await {
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::ConnectV2(LayerConnectV2 {
                uid,
                remote_address,
            })) => Outgoing::Connect {
                protocol: Protocol::Tcp,
                uid,
                remote: remote_address,
            },
            ClientMessage::UdpOutgoing(LayerUdpOutgoing::ConnectV2(LayerConnectV2 {
                uid,
                remote_address,
            })) => Outgoing::Connect {
                protocol: Protocol::Udp,
                uid,
                remote: remote_address,
            },
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::Write(LayerWrite {
                connection_id,
                bytes,
            })) => Outgoing::Write {
                protocol: Protocol::Tcp,
                connection_id,
                bytes,
            },
            ClientMessage::UdpOutgoing(LayerUdpOutgoing::Write(LayerWrite {
                connection_id,
                bytes,
            })) => Outgoing::Write {
                protocol: Protocol::Udp,
                connection_id,
                bytes,
            },
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::Close(LayerClose { connection_id })) => {
                Outgoing::Close {
                    protocol: Protocol::Tcp,
                    connection_id,
                }
            }
            ClientMessage::UdpOutgoing(LayerUdpOutgoing::Close(LayerClose { connection_id })) => {
                Outgoing::Close {
                    protocol: Protocol::Udp,
                    connection_id,
                }
            }
            other => panic!("expected a message of the outgoing traffic, got {other:?}"),
        }
    }

    /// Receives the next message of the outgoing traffic, skipping the messages that end a
    /// connection: closes, and the empty writes with which the intproxy tells the agent that the
    /// app has shut its side of a TCP connection down.
    pub async fn recv_outgoing_skipping_closes(&mut self) -> Outgoing {
        loop {
            match self.recv_outgoing().await {
                Outgoing::Close { .. } => {}
                Outgoing::Write { bytes, .. } if bytes.is_empty() => {}
                other => break other,
            }
        }
    }

    /// Expects a request for a `protocol` connection to `remote`, and returns its uid without
    /// answering it.
    pub async fn expect_connect_request(
        &mut self,
        protocol: Protocol,
        remote: impl Into<SocketAddress>,
    ) -> Uid {
        let expected = remote.into();

        match self.recv_outgoing_skipping_closes().await {
            Outgoing::Connect {
                protocol: got,
                uid,
                remote,
            } if got == protocol && remote == expected => uid,
            other => panic!("expected a {protocol:?} connect request to {expected}, got {other:?}"),
        }
    }

    /// Answers the request `uid` for a `protocol` connection to `remote` with a new connection
    /// from [`POD_IP`], or from an unnamed socket for a Unix stream, and returns the connection's
    /// id.
    pub async fn answer_connect(
        &mut self,
        protocol: Protocol,
        uid: Uid,
        remote: impl Into<SocketAddress>,
    ) -> ConnectionId {
        let connection_id = self.num_connections;
        self.num_connections += 1;

        let remote_address = remote.into();
        let local_address = match remote_address {
            SocketAddress::Ip(_) => {
                let port = 40000 + (connection_id % 20000) as u16;
                SocketAddr::new(POD_IP, port).into()
            }
            SocketAddress::Unix(_) => SocketAddress::Unix(UnixAddr::Unnamed),
        };
        let connect = DaemonConnectV2 {
            uid,
            connect: Ok(DaemonConnect {
                connection_id,
                remote_address,
                local_address,
            }),
        };
        self.send(match protocol {
            Protocol::Tcp => DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::ConnectV2(connect)),
            Protocol::Udp => DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::ConnectV2(connect)),
        })
        .await;

        connection_id
    }

    /// Expects a request for a `protocol` connection to `remote`, answers it with
    /// [`Self::answer_connect`], and returns the connection's id.
    pub async fn expect_connect(
        &mut self,
        protocol: Protocol,
        remote: impl Into<SocketAddress> + Clone,
    ) -> ConnectionId {
        let uid = self.expect_connect_request(protocol, remote.clone()).await;

        self.answer_connect(protocol, uid, remote).await
    }

    /// Expects data that the app sends on the `protocol` connection `connection_id`, and returns
    /// it.
    pub async fn expect_write(
        &mut self,
        protocol: Protocol,
        connection_id: ConnectionId,
    ) -> Payload {
        match self.recv_outgoing_skipping_closes().await {
            Outgoing::Write {
                protocol: got,
                connection_id: id,
                bytes,
            } if got == protocol && id == connection_id => bytes,
            other => panic!(
                "expected data on the {protocol:?} connection {connection_id}, got {other:?}"
            ),
        }
    }

    /// Sends `bytes` to the app on the `protocol` connection `connection_id`, as the remote peer.
    pub async fn send_outgoing_read(
        &mut self,
        protocol: Protocol,
        connection_id: ConnectionId,
        bytes: Payload,
    ) {
        let read = Ok(DaemonRead {
            connection_id,
            bytes,
        });
        self.send(match protocol {
            Protocol::Tcp => DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Read(read)),
            Protocol::Udp => DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Read(read)),
        })
        .await;
    }

    /// Expects data that the app sends on the `protocol` connection `connection_id`, and sends it
    /// back, like an echo server.
    pub async fn echo(&mut self, protocol: Protocol, connection_id: ConnectionId) {
        let bytes = self.expect_write(protocol, connection_id).await;
        self.send_outgoing_read(protocol, connection_id, bytes)
            .await;
    }

    /// Plays a UDP echo server at `remote` for `count` datagrams of the app: answers the connect
    /// requests to `remote`, and sends each datagram back on the connection that it came on.
    ///
    /// It accepts any number of connections, because the `LD_PRELOAD` layer asks for a connection
    /// for each unconnected send, and the seccomp layer asks for one for each socket.
    pub async fn echo_datagrams(&mut self, remote: SocketAddr, count: usize) {
        let mut echoed = 0;
        while echoed < count {
            match self.recv_outgoing_skipping_closes().await {
                Outgoing::Connect {
                    protocol: Protocol::Udp,
                    uid,
                    remote: requested,
                } if requested == remote.into() => {
                    self.answer_connect(Protocol::Udp, uid, remote).await;
                }
                Outgoing::Write {
                    protocol: Protocol::Udp,
                    connection_id,
                    bytes,
                } => {
                    self.send_outgoing_read(Protocol::Udp, connection_id, bytes)
                        .await;
                    echoed += 1;
                }
                other => {
                    panic!("expected a datagram to the echo server at {remote}, got {other:?}")
                }
            }
        }
    }

    /// Expects an HTTP request on the TCP connection `connection_id`, answers it with
    /// [`Self::respond_to_http_request`], and returns the request's path.
    pub async fn answer_http_request(&mut self, connection_id: ConnectionId) -> String {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let bytes = self.expect_write(Protocol::Tcp, connection_id).await;
            request.extend_from_slice(&bytes);
        }

        self.respond_to_http_request(connection_id, &request).await
    }

    /// Answers the HTTP request `request`, which came on the TCP connection `connection_id`, with
    /// a `200 OK` whose body names the request, `Hello from the remote! You requested GET <path>`,
    /// and returns the request's path.
    pub async fn respond_to_http_request(
        &mut self,
        connection_id: ConnectionId,
        request: &[u8],
    ) -> String {
        let request = String::from_utf8_lossy(request);
        let path = request
            .strip_prefix("GET ")
            .and_then(|rest| rest.split_once(' '))
            .map(|(path, _)| path.to_owned())
            .unwrap_or_else(|| panic!("expected an HTTP GET request, got {request:?}"));

        let body = format!("Hello from the remote! You requested GET {path}\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        self.send_outgoing_read(Protocol::Tcp, connection_id, Payload::copy_from(&response))
            .await;

        path
    }

    /// Expects the close of the `protocol` connection `connection_id`, and skips the closes of
    /// other connections that come before it. Panics on any other message.
    pub async fn expect_close(&mut self, protocol: Protocol, connection_id: ConnectionId) {
        loop {
            match self.recv_outgoing().await {
                Outgoing::Close {
                    protocol: got,
                    connection_id: id,
                } if got == protocol && id == connection_id => break,
                Outgoing::Close { .. } => {}
                other => panic!(
                    "expected the close of the {protocol:?} connection {connection_id}, got \
                     {other:?}"
                ),
            }
        }
    }
}
