#![cfg(target_family = "unix")]

use mirrord_layer_tests::*;
use rstest::rstest;

/// Test that hooks work in a child process after a program calls `fork` without `execve`, under
/// both the default native backend and the Frida fallback (`experimental.native_hooks = false`).
#[rstest]
#[tokio::test]
async fn fork(#[values(true, false)] native_hooks: bool) {
    let dir = tempfile::tempdir().unwrap();
    let config_path = if native_hooks {
        None
    } else {
        let path = dir.path().join("frida.json");
        let config = serde_json::json!({
            "experimental": {
                "native_hooks": false
            }
        });
        tokio::fs::write(&path, serde_json::to_string_pretty(&config).unwrap())
            .await
            .unwrap();
        Some(path)
    };

    let application = Application::Fork;
    let (mut test_process, mut intproxy) = application
        .start_process(Default::default(), config_path.as_deref())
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
