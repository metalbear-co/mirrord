#![cfg(target_family = "unix")]

use rstest::rstest;

use mirrord_layer_tests::*;

/// Test that hooks work in a child process after a program calls `fork` without `execve`.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn fork(#[case] layer: Layer) {
    let application = Application::Fork;
    let (mut test_process, mut intproxy) = application
        .start_process(layer, Default::default(), None)
        .await;

    println!("waiting for file request.");
    intproxy
        .expect_file_open_with_whatever_options("/path/to/some/file", 1)
        .await;
    intproxy.expect_file_close(1).await;

    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
