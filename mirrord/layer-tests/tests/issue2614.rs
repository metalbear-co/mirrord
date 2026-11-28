#![cfg(target_family = "unix")]
#![cfg(target_os = "linux")]
#![warn(clippy::indexing_slicing)]

use std::os::unix::fs::PermissionsExt;

use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#2614](https://github.com/metalbear-co/mirrord/issues/2614) is fixed
/// and the file open mode is honoured on bypass.
#[rstest]
#[tokio::test]
async fn test_issue2614(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[values(GoVersion::GO_1_25, GoVersion::GO_1_26, GoVersion::GO_1_27)] go_version: GoVersion,
) {
    let tmpdir = tempfile::tempdir().unwrap();
    let file_path = tmpdir
        .path()
        .join(format!("testfile-{}", rand::random::<u64>(),));
    let application = Application::GoOpen {
        path: file_path.to_str().unwrap().into(),
        flags: libc::O_CREAT | libc::O_RDWR,
        mode: libc::S_IRUSR | libc::S_IRGRP | libc::S_IROTH,
        version: go_version,
    };
    let (mut test_process, mut intproxy) = application
        .start_process(layer, vec![("MIRRORD_FILE_MODE", "local")], None)
        .await;

    let message = intproxy.try_recv().await;
    assert!(
        message.is_none(),
        "received an unexpected message: {message:?}"
    );
    test_process.wait_assert_success().await;

    let permissions = tokio::fs::metadata(file_path).await.unwrap().permissions();
    assert_eq!(
        permissions.mode() & 0b111111111,
        libc::S_IRUSR | libc::S_IRGRP | libc::S_IROTH,
        "test app created file with unexpected permissions"
    )
}
