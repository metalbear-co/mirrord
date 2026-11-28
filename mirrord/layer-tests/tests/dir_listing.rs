#![cfg(target_os = "linux")]
//! A program lists a remote directory that holds more entries than the intproxy fetches from the
//! agent in one request.

use std::io;

use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse,
    file::{
        DirEntryInternal, FdOpenDirRequest, MetadataInternal, OpenDirResponse, OpenFileRequest,
        OpenFileResponse, ReadDirBatchRequest, ReadDirBatchResponse, XstatRequest, XstatResponse,
    },
};
use rstest::rstest;

use mirrord_layer_tests::*;

/// `ls` lists the remote directory `/remote/dir`. The intproxy fetches the entries from the agent
/// in batches, and answers the layer's reads of the directory from them. The test acts as the
/// agent, see [`RemoteDirAgent`].
///
/// `ls` lists the directory without `-a`, because the layers differ in `.` and `..`, which the
/// agent doesn't list: the seccomp layer adds them, as the kernel's `getdents64` does, and the
/// `LD_PRELOAD` layer returns the agent's entries as they are.
#[rstest]
#[case::preload(Layer::Preload)]
#[case::seccomp(Layer::Seccomp)]
#[tokio::test]
async fn ls_lists_a_large_remote_directory(#[case] layer: Layer) {
    let (mut process, mut intproxy) = Application::DynamicApp(
        "ls".to_owned(),
        vec!["-1".to_owned(), "/remote/dir".to_owned()],
    )
    .start_process(
        layer,
        vec![
            ("MIRRORD_FILE_MODE", "localwithoverrides"),
            ("MIRRORD_FILE_READ_WRITE_PATTERN", "^/remote(/|$)"),
            ("LC_ALL", "C"),
        ],
        None,
    )
    .await;

    // The intproxy is gone once the program has exited.
    let mut agent = RemoteDirAgent::default();
    while let Some(message) = intproxy.try_recv().await {
        let ClientMessage::FileRequest(request) = message else {
            panic!("unexpected message to the agent: {message:?}");
        };
        if let Some(response) = agent.answer(request) {
            intproxy.send(DaemonMessage::File(response)).await;
        }
    }

    process.wait_assert_success().await;
    let expected: String = RemoteDirAgent::entries().map(|name| name + "\n").collect();
    assert_eq!(process.get_stdout().await, expected);
    assert_eq!(agent.listed, RemoteDirAgent::ENTRIES);
}

/// An agent whose remote filesystem has the directory `/remote/dir`, with [`Self::ENTRIES`] files.
#[derive(Default)]
struct RemoteDirAgent {
    /// How many entries of the directory the agent listed so far.
    listed: usize,
}

impl RemoteDirAgent {
    /// The number of entries in `/remote/dir`, more than the intproxy fetches in one request.
    const ENTRIES: usize = 300;

    /// The names in `/remote/dir`, sorted.
    fn entries() -> impl Iterator<Item = String> {
        (0..Self::ENTRIES).map(|index| format!("entry-{index:03}"))
    }

    /// Answers a file request, or returns [`None`] for the requests that have no response.
    fn answer(&mut self, request: FileRequest) -> Option<FileResponse> {
        // The remote descriptor of the directory, and of its stream.
        const DIR_FD: u64 = 1;
        const STREAM_FD: u64 = 2;

        let dir = |inode| {
            Ok(XstatResponse {
                metadata: MetadataInternal {
                    inode,
                    mode: libc::S_IFDIR | 0o755,
                    hard_links: 2,
                    ..Default::default()
                },
            })
        };
        let response = match request {
            FileRequest::Open(OpenFileRequest { path, .. })
                if path.as_os_str() == "/remote/dir" =>
            {
                FileResponse::Open(Ok(OpenFileResponse { fd: DIR_FD }))
            }
            FileRequest::Xstat(XstatRequest {
                path: Some(path), ..
            }) => FileResponse::Xstat(match path.to_str() {
                Some("/remote") => dir(2),
                Some("/remote/dir") => dir(3),
                _ => Err(io::Error::from_raw_os_error(libc::ENOENT).into()),
            }),
            FileRequest::Xstat(XstatRequest {
                fd: Some(DIR_FD), ..
            }) => FileResponse::Xstat(dir(3)),
            FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd: DIR_FD }) => {
                FileResponse::OpenDir(Ok(OpenDirResponse { fd: STREAM_FD }))
            }
            FileRequest::ReadDirBatch(ReadDirBatchRequest {
                remote_fd: STREAM_FD,
                amount,
            }) => {
                let dir_entries: Vec<_> = Self::entries()
                    .enumerate()
                    .skip(self.listed)
                    .take(amount)
                    .map(|(position, name)| DirEntryInternal {
                        inode: 100 + position as u64,
                        position: position as u64,
                        name,
                        file_type: libc::DT_REG,
                    })
                    .collect();
                self.listed += dir_entries.len();

                FileResponse::ReadDirBatch(Ok(ReadDirBatchResponse {
                    fd: STREAM_FD,
                    dir_entries,
                }))
            }
            FileRequest::Close(..) | FileRequest::CloseDir(..) => return None,
            request => panic!("unexpected file request to the agent: {request:?}"),
        };

        Some(response)
    }
}
