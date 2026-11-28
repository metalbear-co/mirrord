#![cfg(target_family = "unix")]

use std::path::Path;

use rstest::rstest;

use mirrord_layer_tests::*;

/// Test for the [`libc::mkdir`], [`libc::mkdirat`] and [`libc::rmdir`] hooks.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn mkdir_rmdir(#[case] layer: Layer, config_dir: &Path) {
    let _tracing = init_tracing();
    let application = Application::MkdirRmdir;
    let config_path = config_dir.join("fs.json");

    let (mut test_process, mut intproxy) = application
        .start_process(layer, Default::default(), Some(&config_path))
        .await;

    println!("waiting for MakeDirRequest.");
    intproxy
        .expect_make_dir("/mkdir_rmdir_test_dir", 0o777)
        .await;

    println!("waiting for RemoveDirRequest.");
    intproxy.expect_remove_dir("/mkdir_rmdir_test_dir").await;

    println!("waiting for MakeDirRequest.");
    intproxy
        .expect_make_dir("/mkdirat_rmdir_test_dir", 0o777)
        .await;

    println!("waiting for RemoveDirRequest.");
    intproxy.expect_remove_dir("/mkdirat_rmdir_test_dir").await;

    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
