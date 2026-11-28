#![cfg(target_family = "unix")]
#![cfg(target_os = "linux")]
#![warn(clippy::indexing_slicing)]

use std::path::Path;

use rstest::rstest;

use mirrord_layer_tests::*;

/// Start an application (and load the layer into it) that listens on a port that is configured to
/// be ignored, and verify that no messages are sent to the agent.
#[rstest]
#[tokio::test]
async fn ignore_ports(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[values(Application::PythonListen)] application: Application,
    config_dir: &Path,
) {
    let config_path = config_dir.join("ignore_ports.json");
    let (mut test_process, mut intproxy) = application
        .start_process(
            layer,
            vec![("MIRRORD_FILE_MODE", "local")],
            Some(&config_path),
        )
        .await;

    // Make sure no listen request was made.
    assert_eq!(intproxy.try_recv().await, None,);

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
