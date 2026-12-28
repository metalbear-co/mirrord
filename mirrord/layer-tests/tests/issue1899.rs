#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use mirrord_protocol::{file::*, *};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#1899](https://github.com/metalbear-co/mirrord/issues/1899) is fixed.
///
/// Test the `opendir` hook by calling it and asserting that `*DIR` is not `null`.
///
/// Then the app calls `dirfd` on it and `fstat` on the result, which must reach the agent with the
/// remote descriptor of the opened directory. Frida cannot hook `dirfd` on Ubuntu 24.04 for x86-64,
/// so there libc's own `dirfd` runs on the pointer. If that crashes the app, the next message is
/// the intproxy's `Close` of the directory instead.
#[rstest]
#[tokio::test]
async fn test_issue1899(#[values(Application::RustIssue1899)] application: Application) {
    let (mut test_process, mut intproxy) = application
        .start_process(vec![("MIRRORD_FILE_READ_WRITE_PATTERN", "/tmp")], None)
        .await;

    let fd = 1;

    intproxy
        .expect_file_open_with_options(
            "/tmp",
            fd,
            OpenOptionsInternal {
                read: true,
                write: false,
                append: false,
                truncate: false,
                create: false,
                create_new: false,
            },
        )
        .await;

    assert_eq!(
        intproxy.recv().await,
        ClientMessage::FileRequest(FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd: 1 }))
    );

    intproxy
        .send(DaemonMessage::File(FileResponse::OpenDir(Ok(
            OpenDirResponse { fd: 2 },
        ))))
        .await;

    intproxy.expect_xstat(None, Some(fd)).await;

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 1899: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 1899: SUCCESS")
        .await;
}
