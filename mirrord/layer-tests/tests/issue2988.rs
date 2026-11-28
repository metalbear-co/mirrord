#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#2988](https://github.com/metalbear-co/mirrord/issues/2988) is fixed.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue2988(
    #[case] layer: Layer,
    #[values(GoVersion::GO_1_25, GoVersion::GO_1_26, GoVersion::GO_1_27)] go_version: GoVersion,
) {
    let (mut test_process, _intproxy) = Application::GoIssue2988(go_version)
        .start_process(layer, vec![], None)
        .await;
    test_process.wait_assert_success().await;
}
