#![cfg(target_family = "unix")]

use rstest::rstest;

use mirrord_layer_tests::*;

/// Test for the [`libc::statfs`] and [`libc::fstatfs`] functions.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn statfs(#[case] layer: Layer) {
    let application = Application::StatfsFstatfs;

    let (mut test_process, mut intproxy) = application
        .start_process(layer, Default::default(), None)
        .await;

    println!("waiting for file request (statfs).");
    intproxy.expect_statfs("/statfs_fstatfs_test_path").await;

    println!("waiting for file request (open).");
    let fd: u64 = 1;
    intproxy
        .expect_file_open_for_reading("/statfs_fstatfs_test_path", fd)
        .await;

    println!("waiting for file request (fstatfs).");
    intproxy.expect_fstatfs(fd).await;

    println!("waiting for file request (close).");
    intproxy.expect_file_close(fd).await;

    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
