#![cfg(target_os = "linux")]

use std::{
    io::{Read, Seek, Write},
    os::unix::fs::FileExt,
};

use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse,
    file::{
        CloseFileRequest, OpenOptionsInternal, ReadFileRequest, ReadFileResponse,
        ReadLimitedFileRequest, SeekFileRequest, SeekFileResponse, WriteFileRequest,
        WriteFileResponse,
    },
};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Verifies that the `sendfile` hook counts only the bytes it actually wrote when the output
/// accepts fewer bytes than were read.
/// `*offset` advances by the bytes written, and with a null offset the source file position
/// does too.
#[rstest]
#[tokio::test]
async fn sendfile_partial(#[values(Layer::Preload, Layer::Seccomp)] layer: Layer) {
    let _tracing = init_tracing();

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("sendfile_partial.json");
    let config = serde_json::json!({
        "feature": {
            "fs": {
                "mode": "localwithoverrides",
                "read_write": ["^/sendfile_partial_(source|destination)$"]
            }
        }
    });
    tokio::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap())
        .await
        .expect("failed to save layer config to tmp file");

    // The seccomp layer follows the kernel and rejects socket inputs even for zero bytes.
    let env = match layer {
        Layer::Preload => vec![],
        Layer::Seccomp => vec![("EXPECT_ZERO_LENGTH_SENDFILE_EINVAL", "1")],
    };
    let (mut test_process, mut intproxy) = Application::SendfilePartial
        .start_process(layer, env, Some(&config_path))
        .await;

    const SOURCE_FD: u64 = 1;
    const DESTINATION_FD: u64 = 2;

    intproxy
        .expect_file_open_for_writing("/sendfile_partial_source", SOURCE_FD)
        .await;
    let mut source = tempfile::tempfile().unwrap();
    loop {
        let response = match intproxy.consume_xstats().await {
            ClientMessage::FileRequest(FileRequest::Write(WriteFileRequest {
                fd: SOURCE_FD,
                write_bytes,
            })) => FileResponse::Write(Ok(WriteFileResponse {
                written_amount: source.write(&write_bytes).unwrap() as u64,
            })),
            ClientMessage::FileRequest(FileRequest::Read(ReadFileRequest {
                remote_fd: SOURCE_FD,
                buffer_size,
            })) => {
                let mut bytes = Vec::new();
                Read::by_ref(&mut source)
                    .take(buffer_size)
                    .read_to_end(&mut bytes)
                    .unwrap();
                FileResponse::Read(Ok(ReadFileResponse {
                    read_amount: bytes.len() as u64,
                    bytes: bytes.into(),
                }))
            }
            ClientMessage::FileRequest(FileRequest::ReadLimited(ReadLimitedFileRequest {
                remote_fd: SOURCE_FD,
                buffer_size,
                start_from,
            })) => {
                let mut bytes = vec![0; buffer_size as usize];
                let read_amount = source.read_at(&mut bytes, start_from).unwrap();
                bytes.truncate(read_amount);
                FileResponse::ReadLimited(Ok(ReadFileResponse {
                    read_amount: read_amount as u64,
                    bytes: bytes.into(),
                }))
            }
            ClientMessage::FileRequest(FileRequest::Seek(SeekFileRequest {
                fd: SOURCE_FD,
                seek_from,
            })) => FileResponse::Seek(Ok(SeekFileResponse {
                result_offset: source.seek(seek_from.into()).unwrap(),
            })),
            ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd: SOURCE_FD })) => {
                break;
            }
            message => panic!("Unexpected request for the source file: {message:?}"),
        };
        intproxy.send(DaemonMessage::File(response)).await;
    }

    intproxy
        .expect_file_open_with_options(
            "/sendfile_partial_destination",
            DESTINATION_FD,
            OpenOptionsInternal {
                write: true,
                ..Default::default()
            },
        )
        .await;
    if layer == Layer::Preload {
        intproxy
            .consume_xstats_then_expect_file_write("", DESTINATION_FD)
            .await;
    }
    intproxy.expect_file_close(DESTINATION_FD).await;
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
