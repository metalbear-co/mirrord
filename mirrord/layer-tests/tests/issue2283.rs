#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]
use core::assert_matches;
use std::{net::SocketAddr, path::Path, time::Duration};

use mirrord_protocol::{
    ClientMessage, DaemonMessage,
    dns::{DnsLookup, GetAddrInfoRequestV2, GetAddrInfoResponse, LookupRecord},
    outgoing::{DaemonRead, tcp::DaemonTcpOutgoing},
};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#2283](https://github.com/metalbear-co/mirrord/issues/2283) is fixed.
#[rstest]
#[tokio::test]
async fn test_issue2283(
    #[values(Application::NodeIssue2283)] application: Application,
    config_dir: &Path,
) {
    let config_path = config_dir.join("outgoing_filter_local_not_existing_host.json");

    let (mut test_process, mut intproxy) = application
        .start_process(
            Layer::Preload,
            vec![("MIRRORD_REMOTE_DNS", "true")],
            Some(&config_path),
        )
        .await;

    if cfg!(target_os = "macos") {
        intproxy
            .expect_file_open_for_reading("/etc/resolv.conf", 2136)
            .await;
        intproxy.expect_only_file_read(2136).await;
        intproxy
            .answer_file_read("search home\nnameserver 10.0.0.138\n".as_bytes().to_vec())
            .await;
        intproxy.expect_file_close(2136).await;
    }

    let message = intproxy.recv().await;
    assert_matches!(message, ClientMessage::GetAddrInfoRequestV2(GetAddrInfoRequestV2 { node, .. }) if node == "test-server");

    let address = "1.2.3.4:80".parse::<SocketAddr>().unwrap();

    intproxy
        .send(DaemonMessage::GetAddrInfoResponse(GetAddrInfoResponse(Ok(
            DnsLookup(vec![LookupRecord {
                name: "test-server".to_owned(),
                ip: address.ip(),
            }]),
        ))))
        .await;

    let (uid, addr) = intproxy.recv_tcp_connect().await;
    assert_eq!(addr, address);

    let local_address = "2.3.4.5:9122".parse().unwrap();
    intproxy
        .send_tcp_connect_ok(uid, 0, addr, local_address)
        .await;
    intproxy
        .send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Read(Ok(
            DaemonRead {
                connection_id: 0,
                bytes: vec![b'A'; 20].into(),
            },
        ))))
        .await;

    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stdout = test_process.get_stdout().await;
        if stdout.contains("received all expected bytes") {
            break;
        }
    }

    intproxy
        .send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::Close(0)))
        .await;

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("connection established")
        .await;
    test_process
        .assert_stdout_contains("received 20 bytes of data")
        .await;
    test_process
        .assert_stdout_contains(
            "connection closed with no error, received 20 bytes, expected 20 bytes",
        )
        .await;
}
