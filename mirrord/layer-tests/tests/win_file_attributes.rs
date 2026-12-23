#![cfg(windows)]
#![warn(clippy::indexing_slicing)]

use std::path::PathBuf;

use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse, ResponseError,
    file::{MetadataInternal, XstatRequest},
};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that `GetFileAttributesW` and `GetFileAttributesExW` see a file that the program would
/// open remotely, and fall back to this machine for a file the remote doesn't have.
#[rstest]
#[tokio::test]
async fn win_file_attributes() {
    let _tracing = init_tracing();

    let file = MetadataInternal {
        mode: 0o100644,
        size: (1 << 32) + 5,
        ..Default::default()
    };

    let (mut test_process, mut intproxy) = Application::PythonWinFileAttributes
        .start_process(
            vec![
                ("MIRRORD_FILE_MODE", "localwithoverrides"),
                ("MIRRORD_FILE_READ_ONLY_PATTERN", "^/app/"),
            ],
            None,
        )
        .await;

    // One query for each of the two functions.
    for _ in 0..2 {
        intproxy
            .expect_xstat_with_metadata(Some(PathBuf::from("/app/file")), None, file)
            .await;
    }

    assert_eq!(
        intproxy.recv().await,
        ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
            path: Some(PathBuf::from("/app/missing")),
            fd: None,
            follow_symlink: true,
        }))
    );
    intproxy
        .send(DaemonMessage::File(FileResponse::Xstat(Err(
            ResponseError::NotFound(0),
        ))))
        .await;

    intproxy
        .expect_xstat_with_metadata(
            Some(PathBuf::from("/app/dir")),
            None,
            MetadataInternal {
                mode: 0o040755,
                ..Default::default()
            },
        )
        .await;

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
}
