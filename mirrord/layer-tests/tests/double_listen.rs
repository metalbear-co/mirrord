#![cfg(target_family = "unix")]

use rstest::rstest;

use std::io::Write;

use mirrord_layer_tests::*;
use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse,
    file::OpenFileResponse,
    tcp::{DaemonTcp, LayerTcpSteal, StealType},
};

#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn double_listen(#[case] layer: Layer) {
    let config = serde_json::json!({
        "target": "pod/real-pod",
        "feature": {
            "network": {
                "incoming": {
                    "mode": "steal",
                    "ports": [4567]
                }
            }
        }
    });
    let mut config_file = tempfile::NamedTempFile::with_suffix(".json").unwrap();
    config_file
        .as_file_mut()
        .write_all(serde_json::to_string(&config).unwrap().as_bytes())
        .unwrap();

    let (mut test_process, mut intproxy) = Application::DoubleListen
        .start_process(layer, vec![], Some(config_file.path()))
        .await;

    let ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(StealType::All(port))) =
        intproxy.recv().await
    else {
        panic!("no port subscribe request")
    };
    assert_eq!(port, 4567);

    intproxy
        .send(DaemonMessage::TcpSteal(DaemonTcp::SubscribeResult(Ok(
            port,
        ))))
        .await;

    let file_request = match intproxy.consume_xstats().await {
        // Port unsubscribed after calling listen the second time
        ClientMessage::TcpSteal(LayerTcpSteal::PortUnsubscribe(4567)) => {
            panic!("listener socket closed")
        }
        ClientMessage::FileRequest(FileRequest::Open(req)) => req,
        other => panic!("unexpected client message {other:?}"),
    };
    assert_eq!(file_request.path.to_str().unwrap(), "/why_double_listen");

    intproxy
        .send(DaemonMessage::File(FileResponse::Open(Ok(
            OpenFileResponse { fd: 1 },
        ))))
        .await;

    test_process.wait_assert_success().await;
}
