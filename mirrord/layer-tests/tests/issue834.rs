#![cfg(target_family = "unix")]
#![cfg(target_os = "linux")]
#![warn(clippy::indexing_slicing)]

use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#834](https://github.com/metalbear-co/mirrord/issues/834) is fixed
#[rstest]
#[tokio::test]
async fn test_issue834(#[values(Layer::Preload, Layer::Seccomp)] layer: Layer) {
    // `//mirrord/layer-tests/apps/issue834` builds the app with one Go version only.
    let (mut test_process, _intproxy) = Application::GoIssue834(GoVersion::GO_1_25)
        .start_process(layer, vec![], None)
        .await;

    test_process.wait().await;
    test_process.assert_stdout_contains("okay").await;

    test_process.assert_no_error_in_stdout().await;
    test_process.assert_no_error_in_stderr().await;
}
