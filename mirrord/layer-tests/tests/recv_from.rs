#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use mirrord_protocol::{
    ClientMessage, DaemonMessage,
    outgoing::{
        DaemonRead, LayerWrite,
        udp::{DaemonUdpOutgoing, LayerUdpOutgoing},
    },
};
use rstest::rstest;

use mirrord_layer_tests::*;

#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn recv_from(
    #[case] layer: Layer,
    #[values(Application::RustRecvFrom)] application: Application,
) {
    let (mut test_process, mut intproxy) = application.start_process(layer, vec![], None).await;

    let (uid, addr) = intproxy.recv_udp_connect().await;
    intproxy
        .send_udp_connect_ok(uid, 0, addr, RUST_OUTGOING_LOCAL.parse().unwrap())
        .await;

    let msg = intproxy.recv().await;
    let ClientMessage::UdpOutgoing(LayerUdpOutgoing::Write(LayerWrite {
        connection_id: 0,
        bytes,
    })) = msg
    else {
        panic!("Invalid message received from layer: {msg:?}");
    };

    // send back the same bytes, the app asserts that they are the same
    intproxy
        .send(DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Read(Ok(
            DaemonRead {
                connection_id: 0,
                bytes,
            },
        ))))
        .await;

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
