#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use std::collections::HashSet;

#[cfg(not(target_os = "macos"))]
use mirrord_protocol::file::MetadataInternal;
#[cfg(not(target_os = "macos"))]
use mirrord_protocol::file::XstatResponse;
use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse,
    file::{OpenFileRequest, OpenFileResponse, ReadFileRequest},
};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Some versions of node use `posix_spawn` and not `execve`, so make sure we load into processes
/// that are created by node, with the node version installed where this test is executed.
///
/// The app starts the process `["/bin/sh", "-c", "cat /app/test.txt"]`.
///
/// Since the new process started by the app is bash, it is SIP on mac, so if we don't hook it's
/// spawning we won't load to it. So if we get file requests for `/app/test.txt`, it means we
/// successfully hooked the spawning and patched bash (or we're not on macOS).
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn node_spawn(#[case] layer: Layer) {
    let application = Application::NodeSpawn;
    let (mut test_process, mut intproxy) = application
        .start_process(layer, vec![("MIRRORD_FILE_MODE", "read")], None)
        .await;

    let mut opened_paths = HashSet::new();
    let mut next_remote_fd = 0;

    let mut read_files = HashSet::new();

    while let Some(msg) = intproxy.try_recv().await {
        let ClientMessage::FileRequest(msg) = msg else {
            panic!("unexpected message: {msg:?}");
        };

        match msg {
            FileRequest::Open(OpenFileRequest { path, .. }) => {
                opened_paths.insert(path.to_str().unwrap().to_owned());
                intproxy
                    .send(DaemonMessage::File(FileResponse::Open(Ok(
                        OpenFileResponse { fd: next_remote_fd },
                    ))))
                    .await;
                next_remote_fd += 1;
            }
            FileRequest::Read(ReadFileRequest { remote_fd, .. }) => {
                let first_read = read_files.insert(remote_fd);
                let content = if first_read {
                    b"metalbear-hostname".to_vec()
                } else {
                    b"".to_vec()
                };

                intproxy.answer_file_read(content).await;
            }
            #[cfg(not(target_os = "macos"))]
            FileRequest::Xstat(..) => {
                intproxy
                    .send(DaemonMessage::File(FileResponse::Xstat(Ok(
                        XstatResponse {
                            metadata: MetadataInternal {
                                mode: 0o100000,
                                ..Default::default()
                            },
                        },
                    ))))
                    .await
            }
            FileRequest::Close(..) => {}
            other => panic!("unexpected message: {other:?}"),
        }
    }

    assert!(
        opened_paths.contains("/app/test.txt"),
        "opened files: {opened_paths:?}"
    );

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stdout().await;
    test_process.assert_no_error_in_stderr().await;
}
