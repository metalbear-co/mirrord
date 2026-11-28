#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]
use std::path::Path;

use mirrord_protocol::{
    ClientMessage, DaemonMessage,
    outgoing::{
        DaemonRead, LayerWrite,
        udp::{DaemonUdpOutgoing, LayerUdpOutgoing},
    },
};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#1776](https://github.com/metalbear-co/mirrord/issues/1776) is fixed.
///
/// We test this with `outgoing.udp = false`, as we're just trying to resolve DNS, and not full UDP
/// outgoing traffic.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue1776(
    #[case] layer: Layer,
    #[values(Application::RustIssue1776)] application: Application,
    config_dir: &Path,
) {
    let config_path = config_dir.join("issue1776.json");
    let (mut test_process, mut intproxy) = application
        .start_process(layer, vec![], Some(&config_path))
        .await;

    println!("Application started, preparing to resolve DNS with sendmsg/recvmsg.");

    let (uid, addr) = intproxy.recv_udp_connect().await;
    intproxy
        .send_udp_connect_ok(uid, 0, addr, RUST_OUTGOING_LOCAL.parse().unwrap())
        .await;

    let client_msg = intproxy.recv().await;
    let ClientMessage::UdpOutgoing(LayerUdpOutgoing::Write(LayerWrite {
        connection_id: 0, ..
    })) = client_msg
    else {
        panic!("Invalid message received from layer: {client_msg:?}");
    };

    intproxy
        .send(DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Read(Ok(
            DaemonRead {
                connection_id: 0,
                bytes: vec![0; 4].into(),
            },
        ))))
        .await;

    intproxy
        .send(DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Close(0)))
        .await;

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 1776: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 1776: SUCCESS")
        .await;
}

/// Verify that we don't intercept UDP packets when `sendmsg` address' port is not `53`.
///
/// TODO(alex): When we fully implement proper UDP handling, this test will fail with some missing
/// message (just delete it), you've been warned.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue1776_port_not_53(
    #[case] layer: Layer,
    #[values(Application::RustIssue1776PortNot53)] application: Application,
    config_dir: &Path,
) {
    let config_path = config_dir.join("issue1776.json");
    let (mut test_process, mut intproxy) = application
        .start_process(layer, vec![], Some(&config_path))
        .await;

    println!("Application started, preparing to send UDP packet.");

    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 1776 port not 53: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 1776 port not 53: SUCCESS")
        .await;
}
