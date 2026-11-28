#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use mirrord_protocol::{file::*, *};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#1899](https://github.com/metalbear-co/mirrord/issues/1899) is fixed.
///
/// Test the `opendir` hook by calling it and asserting that `*DIR` is not `null`.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue1899(
    #[case] layer: Layer,
    #[values(Application::RustIssue1899)] application: Application,
) {
    let (mut test_process, mut intproxy) = application
        .start_process(
            layer,
            vec![("MIRRORD_FILE_READ_WRITE_PATTERN", "/tmp")],
            None,
        )
        .await;

    let fd = 1;

    intproxy.expect_dir_open("/tmp", fd).await;

    assert_eq!(
        intproxy.consume_xstats().await,
        ClientMessage::FileRequest(FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd: 1 }))
    );

    intproxy
        .send(DaemonMessage::File(FileResponse::OpenDir(Ok(
            OpenDirResponse { fd: 2 },
        ))))
        .await;

    intproxy.answer_dir_end(fd, 2).await;

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 1899: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 1899: SUCCESS")
        .await;
}
