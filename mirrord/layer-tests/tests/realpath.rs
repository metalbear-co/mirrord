#![cfg(target_family = "unix")]

use std::path::Path;

use rstest::rstest;

use mirrord_layer_tests::*;

/// Tests the layer's [`libc::realpath`] on local and remote paths.
///
/// The `LD_PRELOAD` layer makes a remote path absolute by itself, and only asks the agent whether
/// the result exists, with an `XstatRequest`. Under the seccomp layer, libc reads the path's
/// components as symlinks, see [`TestIntProxy::expect_path_lookup`]. The app's local paths must
/// not reach the agent.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn realpath(#[case] layer: Layer) {
    let (mut test_process, mut intproxy) = Application::Realpath
        .start_process(layer, Default::default(), None)
        .await;

    // `absolute_remotely` and `absolute_remotely_malloc` both resolve the same existing path.
    for _ in 0..2 {
        intproxy
            .expect_path_lookup(
                Path::new("/app/config/../data.txt"),
                Path::new("/app/data.txt"),
                true,
            )
            .await;
    }
    intproxy
        .expect_path_lookup(
            Path::new("/app/missing.txt"),
            Path::new("/app/missing.txt"),
            false,
        )
        .await;

    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
