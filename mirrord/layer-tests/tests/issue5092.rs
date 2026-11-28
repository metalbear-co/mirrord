#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#5092](https://github.com/metalbear-co/mirrord/issues/5092) is fixed: a
/// hooked Go syscall returning a value wider than 32 bits (here, an `mmap` address) reaches the Go
/// caller intact.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue5092(
    #[case] layer: Layer,
    #[values(GoVersion::GO_1_25, GoVersion::GO_1_26, GoVersion::GO_1_27)] go_version: GoVersion,
) {
    let (mut test_process, _intproxy) = Application::GoIssue5092(go_version)
        .start_process(layer, vec![], None)
        .await;
    test_process.wait_assert_success().await;
}
