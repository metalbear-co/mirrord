#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]
use std::path::Path;

use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#1054](https://github.com/metalbear-co/mirrord/issues/1054) is fixed.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue1054(
    #[case] layer: Layer,
    #[values(Application::RustIssue1054)] application: Application,
    config_dir: &Path,
) {
    let config_path = config_dir.join("port_mapping.json");

    let (mut test_process, mut intproxy) = application
        .start_process_with_port(
            layer,
            vec![
                ("MIRRORD_FILE_MODE", "local"),
                ("MIRRORD_UDP_OUTGOING", "false"),
                ("MIRRORD_REMOTE_DNS", "false"),
            ],
            Some(&config_path),
        )
        .await;

    println!("Application subscribed to port, sending tcp messages.");

    intproxy
        .send_connection_then_data("hello", application.get_app_port())
        .await;

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 1054: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 1054: SUCCESS")
        .await;
}
