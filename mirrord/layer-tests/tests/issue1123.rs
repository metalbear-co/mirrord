#![warn(clippy::indexing_slicing)]

use mirrord_protocol::{ClientMessage, tcp::LayerTcp};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#1123](https://github.com/metalbear-co/mirrord/issues/1123) is fixed.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue1123(
    #[case] layer: Layer,
    #[values(Application::RustIssue1123)] application: Application,
) {
    let port = application.get_app_port();

    let (mut test_process, mut intproxy) = application
        .start_process_with_port(
            layer,
            vec![
                ("MIRRORD_LOG", "mirrord=info"),
                ("MIRRORD_FILE_MODE", "local"),
                ("MIRRORD_UDP_OUTGOING", "false"),
                ("MIRRORD_REMOTE_DNS", "false"),
            ],
            None,
        )
        .await;

    println!("Application subscribed to port.");

    let msg = intproxy.recv().await;
    assert_eq!(msg, ClientMessage::Tcp(LayerTcp::PortUnsubscribe(port)));

    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 1123: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 1123: SUCCESS")
        .await;
}
