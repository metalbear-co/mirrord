#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use mirrord_protocol::{file::*, *};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#2001](https://github.com/metalbear-co/mirrord/issues/2001) is fixed.
///
/// The program lists a remote directory with `readdir` and, on Linux, `readdir64`, and gets the
/// directory's entries.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue2001(
    #[case] layer: Layer,
    #[values(Application::RustIssue2001)] application: Application,
) {
    let (mut test_process, mut intproxy) = application
        .start_process(
            layer,
            vec![("MIRRORD_FILE_READ_WRITE_PATTERN", "/tmp")],
            None,
        )
        .await;

    intproxy.expect_dir_open("/tmp", 10).await;

    assert_eq!(
        intproxy.consume_xstats().await,
        ClientMessage::FileRequest(FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd: 10 }))
    );

    intproxy
        .send(DaemonMessage::File(FileResponse::OpenDir(Ok(
            OpenDirResponse { fd: 11 },
        ))))
        .await;

    assert_eq!(
        intproxy.consume_xstats().await,
        ClientMessage::FileRequest(FileRequest::ReadDirBatch(ReadDirBatchRequest {
            remote_fd: 11,
            amount: 128
        })),
    );

    intproxy
        .send(DaemonMessage::File(FileResponse::ReadDirBatch(Ok(
            ReadDirBatchResponse {
                fd: 11,
                dir_entries: vec![
                    DirEntryInternal {
                        inode: 1,
                        position: 0,
                        name: "file1".into(),
                        file_type: libc::DT_REG,
                    },
                    DirEntryInternal {
                        inode: 2,
                        position: 1,
                        name: "file2".into(),
                        file_type: libc::DT_REG,
                    },
                ],
            },
        ))))
        .await;

    intproxy.answer_dir_end(10, 11).await;

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 2001: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 2001: SUCCESS")
        .await;
}
