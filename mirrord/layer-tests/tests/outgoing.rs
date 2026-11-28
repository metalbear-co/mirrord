#![warn(clippy::indexing_slicing)]

use std::{
    net::{Ipv4Addr, SocketAddr},
    ops::Not,
    path::Path,
    time::Duration,
};

#[cfg(unix)]
use mirrord_protocol::outgoing::udp::{DaemonUdpOutgoing, LayerUdpOutgoing};
use mirrord_protocol::{
    ClientMessage, ConnectionId, DaemonMessage,
    outgoing::{
        DaemonRead, LayerClose, LayerConnectV2, LayerWrite, SocketAddress,
        tcp::{DaemonTcpOutgoing, LayerTcpOutgoing},
    },
    uid::Uid,
};
use rstest::rstest;

use mirrord_layer_tests::*;
use tokio::net::TcpListener;

// TODO: add a test for when DNS lookup is unsuccessful, to make sure the layer returns a valid
//      error to the user application.

/// Returns the next message from the intproxy that isn't the close of a datagram connection, and
/// adds the ids of the closed connections to `closed`.
///
/// The intproxy closes a datagram connection in the agent once the program closes its socket,
/// which can come before or after the program's next request.
#[cfg(unix)]
async fn recv_skipping_closes(intproxy: &mut TestIntProxy, closed: &mut Vec<u64>) -> ClientMessage {
    loop {
        match intproxy.recv().await {
            ClientMessage::UdpOutgoing(LayerUdpOutgoing::Close(LayerClose { connection_id })) => {
                closed.push(connection_id)
            }
            message => break message,
        }
    }
}

/// Test outgoing UDP.
/// Application, for each remote peer in [`RUST_OUTGOING_PEERS`]:
/// 1. Opens a UDP port at [`RUST_OUTGOING_LOCAL`]
/// 2. Connects to the remote peer
/// 3. Sends some data
/// 4. Expects the peer to send the same data back
/// 5. Closes the socket, which closes the connection in the agent
/// Note: windows excluded because UDP recvfrom hook not yet implemented (WIN-82)
#[cfg(unix)]
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn outgoing_udp(#[case] layer: Layer) {
    let (mut test_process, mut intproxy) = Application::RustOutgoingUdp
        .start_process(layer, vec![], None)
        .await;

    let peers = RUST_OUTGOING_PEERS
        .split(',')
        .map(|s| s.parse::<SocketAddr>().unwrap())
        .collect::<Vec<_>>();
    let mut closed = Vec::new();

    for (connection_id, peer) in peers.iter().copied().enumerate() {
        let connection_id = connection_id as u64;

        let msg = recv_skipping_closes(&mut intproxy, &mut closed).await;
        let ClientMessage::UdpOutgoing(LayerUdpOutgoing::ConnectV2(LayerConnectV2 {
            uid,
            remote_address,
        })) = msg
        else {
            panic!("Invalid message received from the intproxy: {msg:?}");
        };
        assert_eq!(remote_address, SocketAddress::Ip(peer));
        intproxy
            .send_udp_connect_ok(
                uid,
                connection_id,
                peer,
                RUST_OUTGOING_LOCAL.parse().unwrap(),
            )
            .await;

        let msg = recv_skipping_closes(&mut intproxy, &mut closed).await;
        let ClientMessage::UdpOutgoing(LayerUdpOutgoing::Write(LayerWrite {
            connection_id: response_connection_id,
            bytes,
        })) = msg
        else {
            panic!("Invalid message received from layer: {msg:?}");
        };

        assert_eq!(response_connection_id, connection_id);

        intproxy
            .send(DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Read(Ok(
                DaemonRead {
                    connection_id,
                    bytes,
                },
            ))))
            .await;
    }

    while closed.len() < peers.len() {
        match intproxy.recv().await {
            ClientMessage::UdpOutgoing(LayerUdpOutgoing::Close(LayerClose { connection_id })) => {
                closed.push(connection_id)
            }
            msg => panic!("Invalid message received from the intproxy: {msg:?}"),
        }
    }
    closed.sort_unstable();
    assert_eq!(closed, (0..peers.len() as u64).collect::<Vec<_>>());

    test_process.wait_assert_success().await;
}

/// Test outgoing TCP.
/// Application, for each remote peer in [`RUST_OUTGOING_PEERS`]:
/// 1. Opens a TCP port at [`RUST_OUTGOING_LOCAL`]
/// 2. Connects to the remote peer
/// 3. Sends some data
/// 4. Expects the peer to send the same data back
async fn outgoing_tcp_logic(layer: Layer, with_config: Option<&str>, config_dir: &Path) {
    let config = with_config.map(|config| {
        let mut config_path = config_dir.to_path_buf();
        config_path.push(config);
        config_path
    });

    let (mut test_process, mut intproxy) = Application::RustOutgoingTcp { non_blocking: true }
        .start_process(layer, vec![], config.as_deref())
        .await;

    let peers = RUST_OUTGOING_PEERS
        .split(',')
        .map(|s| s.parse::<SocketAddr>().unwrap())
        .collect::<Vec<_>>();

    // Verify that intproxy sends concurrent connect requests.
    // The test app uses a single-threaded runtime, so this is enough to check whether the connect
    // emulation really is non-blocking.
    let mut received_connects: Vec<(SocketAddr, ConnectionId, Uid)> =
        Vec::with_capacity(peers.len());
    while received_connects.len() < peers.len() {
        let (uid, addr) = intproxy.recv_tcp_connect().await;
        if peers.contains(&addr).not() {
            panic!("unexpected connect request to {addr}");
        }
        if received_connects
            .iter()
            .any(|(prev_addr, _, _)| *prev_addr == addr)
        {
            panic!("duplicate connect request to {addr}");
        }
        let connection_id = received_connects.len() as ConnectionId;
        received_connects.push((addr, connection_id, uid));
    }
    for (addr, id, uid) in &received_connects {
        intproxy
            .send_tcp_connect_ok(*uid, *id, *addr, RUST_OUTGOING_LOCAL.parse().unwrap())
            .await;
    }

    let mut received_data: Vec<ConnectionId> = Vec::with_capacity(peers.len());
    while received_data.len() < peers.len() {
        let msg = intproxy.recv().await;
        match msg {
            ClientMessage::TcpOutgoing(message) => match message {
                LayerTcpOutgoing::Write(LayerWrite {
                    connection_id,
                    bytes,
                }) => {
                    if received_connects
                        .iter()
                        .any(|(_, id, _)| *id == connection_id)
                        .not()
                    {
                        panic!("unexpected write to {connection_id}");
                    }
                    if received_data.contains(&connection_id) {
                        panic!("duplicate write to {connection_id}");
                    }
                    received_data.push(connection_id);

                    intproxy
                        .send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Read(Ok(
                            DaemonRead {
                                connection_id,
                                bytes,
                            },
                        ))))
                        .await;
                    intproxy
                        .send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Close(
                            connection_id,
                        )))
                        .await;
                }
                LayerTcpOutgoing::Close(LayerClose { connection_id }) => {
                    if received_data.contains(&connection_id).not() {
                        panic!("unexpected close of {connection_id}");
                    }
                }
                other => panic!("unexpected client message {other:?}"),
            },
            other => panic!("unexpected client message {other:?}"),
        }
    }

    test_process.wait_assert_success().await;
}

/// See [`outgoing_tcp_logic`].
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn outgoing_tcp(
    #[case] layer: Layer,
    #[values(None, Some("outgoing_filter.json"))] with_config: Option<&str>,
    config_dir: &Path,
) {
    outgoing_tcp_logic(layer, with_config, config_dir).await;
}

/// 1. Tries to go through the [`outgoing_tcp_logic`] flow, except that outgoing traffic is
/// configured to go from the local app, which means that the daemon handler won't be triggered,
/// thus this send will hang (with the whole test hanging) and crashing on timeout, verifying that,
/// indeed, the connection was not relayed to the agent.
///
/// 2. Similar to the [`outgoing_tcp`] test, but we don't add the `remote` address `3.3.3.3` to the
/// list, thus it should go through local, and hang.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
#[should_panic]
async fn outgoing_tcp_from_the_local_app_broken(
    #[case] layer: Layer,
    #[values(
        Some("outgoing_filter_local.json"),
        Some("outgoing_filter_remote_incomplete.json")
    )]
    with_config: Option<&str>,
    config_dir: &Path,
) {
    // The local connection only fails at the kernel's TCP connect timeout, about two minutes.
    tokio::time::timeout(
        Duration::from_secs(10),
        outgoing_tcp_logic(layer, with_config, config_dir),
    )
    .await
    .expect("timed out waiting for the connection to reach the agent");
}

/// Tests that outgoing connections are properly handled on sockets that were bound by the user
/// application.
/// Note: windows-excluded because dependancy Application::RustIssue2438 is unix only
#[cfg(unix)]
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn outgoing_tcp_bound_socket(#[case] layer: Layer) {
    let (mut test_process, mut intproxy) = Application::RustIssue2438
        .start_process(layer, vec![], None)
        .await;

    let expected_peer_address = "1.1.1.1:4567".parse::<SocketAddr>().unwrap();

    // Test apps runs logic twice for 2 bind addresses.
    for connection_id in 0_u64..2 {
        let (uid, addr) = intproxy.recv_tcp_connect().await;
        assert_eq!(addr, expected_peer_address);
        intproxy
            .send_tcp_connect_ok(uid, connection_id, addr, "1.2.3.4:6000".parse().unwrap())
            .await;

        let msg = intproxy.recv().await;
        let ClientMessage::TcpOutgoing(LayerTcpOutgoing::Write(LayerWrite {
            connection_id: returned_connection_id,
            bytes,
        })) = msg
        else {
            panic!("Invalid message received from layer: {msg:?}");
        };
        assert_eq!(returned_connection_id, connection_id);

        intproxy
            .send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Read(Ok(
                DaemonRead {
                    connection_id,
                    bytes,
                },
            ))))
            .await;

        intproxy
            .send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Close(
                connection_id,
            )))
            .await;
    }

    test_process.wait_assert_success().await;
}

/// Verifies that issue <https://github.com/metalbear-co/mirrord/issues/3212> is fixed.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn outgoing_tcp_high_port(#[case] layer: Layer) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _conn = listener.accept().await;
        std::future::pending::<()>().await;
    });
    assert!(
        listener_addr.port() >= 1000,
        "should be a high port: {listener_addr}"
    );

    let peers = [
        // Should be bypassed as a debugger port.
        // The listener will accept the connection in the background task we spawn above.
        listener_addr,
        // This should be remote, even though it's localhost,
        // and the port is in the debugger ports range.
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 50000),
        // This should be remote, even though it's localhost,
        // and the port is in the debugger ports range.
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 50001),
        // This should be remote, because the `outgoing.ignore_localhost` is `false` by default.
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 80),
    ];

    let (mut test_process, mut intproxy) = Application::NodeMakeConnections
        .start_process(
            layer,
            vec![
                ("TO_HOSTS", &peers.map(|p| p.to_string()).join(",")),
                ("MIRRORD_IGNORE_DEBUGGER_PORTS", "1000-65535"),
            ],
            None,
        )
        .await;

    let mut got_connect_requests = 0;

    while got_connect_requests < 3 {
        let (addr, uid) = match intproxy.recv().await {
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::ConnectV2(LayerConnectV2 {
                remote_address: SocketAddress::Ip(addr),
                uid,
            })) => (addr, uid),
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::Close(..)) => continue,
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::Connect(..)) => continue,
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::ConnectV2(..)) => continue,
            other => panic!("Received an unexpected message from the test app: {other:?}"),
        };

        assert!(
            addr == peers[1] || addr == peers[2] || addr == peers[3],
            "Receved a connect request for an unexpected host: {addr}"
        );

        got_connect_requests += 1;

        intproxy
            .send_tcp_connect_ok(
                uid,
                got_connect_requests,
                addr,
                "127.0.0.1:0".parse().unwrap(),
            )
            .await;
    }

    test_process.wait_assert_success().await;
}
