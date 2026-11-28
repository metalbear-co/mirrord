#![cfg(target_family = "unix")]
#![cfg(target_os = "linux")]
#![warn(clippy::indexing_slicing)]

use std::path::PathBuf;

use rstest::rstest;

use mirrord_layer_tests::*;

#[rstest]
#[tokio::test]
async fn test_issue2204(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[values(Application::RustIssue2204)] application: Application,
) {
    let (mut test_process, mut intproxy) = application
        .start_process(layer, Default::default(), None)
        .await;

    intproxy
        .expect_xstat(Some(PathBuf::from("/some/remote/file/1")), None)
        .await;
    intproxy
        .expect_file_open_for_reading("/some/remote/file/2", 222)
        .await;
    intproxy.expect_xstat(None, Some(222)).await;
    intproxy.expect_file_close(222).await;

    test_process.wait_assert_success().await;
}
