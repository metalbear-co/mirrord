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

    let local_dir = tempfile::tempdir().unwrap();
    let local_file = local_dir.path().join("mirrord-local-file");
    std::fs::write(&local_file, b"local").unwrap();

    let (mut test_process, mut intproxy) = Application::PythonWinFileAttributes
        .start_process(
            vec![
                ("MIRRORD_FILE_MODE", "localwithoverrides"),
                (
                    "MIRRORD_FILE_READ_ONLY_PATTERN",
                    "^/app/;/mirrord-local-file$",
                ),
                ("LOCAL_FILE", local_file.to_str().unwrap()),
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

    // One query for a file that this machine doesn't have either, and two for one that it has.
    for expected in ["missing", "mirrord-local-file", "mirrord-local-file"] {
        let message = intproxy.recv().await;
        let ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
            path: Some(path),
            fd: None,
            follow_symlink: true,
        })) = &message
        else {
            panic!("expected a stat of {expected}, got {message:?}");
        };
        assert!(path.ends_with(expected), "{path:?} is not {expected}");

        intproxy
            .send(DaemonMessage::File(FileResponse::Xstat(Err(
                ResponseError::NotFound(0),
            ))))
            .await;
    }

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
