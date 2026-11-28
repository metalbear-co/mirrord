//! The helpers of the tests of remote files: [`TestIntProxy::serve`] and
//! [`TestIntProxy::serve_files`], which play an agent that has a few remote files with fixed
//! contents and a few empty remote directories, and [`TestIntProxy::expect_hostname_open`].

use core::assert_matches;
use std::{
    collections::{HashMap, HashSet},
    io,
    path::Path,
};

use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse,
    file::{
        CloseDirRequest, CloseFileRequest, FdOpenDirRequest, MetadataInternal, OpenDirResponse,
        OpenFileRequest, OpenFileResponse, ReadDirBatchRequest, ReadDirBatchResponse,
        ReadFileRequest, ReadFileResponse, ReadLimitedFileRequest, SeekFileRequest,
        SeekFileResponse, SeekFromInternal,
    },
};
use tokio::sync::watch;

use super::{RemoteFile, S_IFDIR, S_IFREG, TestIntProxy};

/// The first remote descriptor that [`TestIntProxy::serve`] gives the app.
const FIRST_SERVED_FD: u64 = 0x5e0;

/// The remote files and directories that [`TestIntProxy::serve`] plays an agent with.
#[derive(Default)]
pub struct Served<'a> {
    /// The remote files, each a path with its content.
    pub files: &'a [(&'a str, &'a [u8])],

    /// The paths of the remote directories, which are empty.
    pub dirs: &'a [&'a str],

    /// The sender of the number of remote descriptors that the app has open, if the test counts
    /// them: one for each open file or directory, and one more for each directory stream, which
    /// the seccomp layer opens for each directory.
    pub open_descriptors: Option<&'a watch::Sender<usize>>,
}

/// A remote file that the app opened, which [`TestIntProxy::serve`] serves.
struct OpenFile<'a> {
    content: &'a [u8],

    /// The offset of the next `read`, which `lseek` moves.
    offset: u64,
}

impl OpenFile<'_> {
    /// The at most `len` bytes of the content from `offset` on, which a read there returns.
    fn bytes_at(&self, offset: u64, len: u64) -> &[u8] {
        let rest = self.content.get(offset as usize..).unwrap_or_default();

        rest.get(..len as usize).unwrap_or(rest)
    }
}

impl TestIntProxy {
    /// Plays an agent that has the remote files `files`, each a path with its content, until
    /// `done` completes, and returns the output of `done`, see [`Self::serve`].
    pub async fn serve_files<T>(
        &mut self,
        files: &[(&str, &[u8])],
        done: impl Future<Output = T>,
    ) -> T {
        let served = Served {
            files,
            ..Served::default()
        };

        self.serve(served, done).await
    }

    /// Plays an agent that has the remote files and directories of `served` until `done`
    /// completes, and returns the output of `done`, for example the exit status of the app.
    ///
    /// The app may open each file as often as it likes, even from several processes and for
    /// writing, as long as it neither writes, truncates nor creates the file. Until it closes the
    /// file, it may read the file with `read`, `pread` and their vectored forms, move the file's
    /// offset with `lseek`, and stat the file. An `lseek` to before the start of the file fails
    /// with `EINVAL`, as in the agent. The app may open, list and stat each directory.
    ///
    /// The app may also close the remote files and directory streams that the test opened for it
    /// before. When the test counts the open remote descriptors, though, the app may close only
    /// the descriptors that this opened. Any other request fails the test, so a test that serves
    /// nothing checks that the app sends no request to the agent.
    ///
    /// The layers send these requests differently: for example, the seccomp layer stats a path
    /// before it opens it, and closes a file only once every process has released it.
    pub async fn serve<T>(&mut self, served: Served<'_>, done: impl Future<Output = T>) -> T {
        let mut contents: HashMap<&Path, &[u8]> = HashMap::new();
        for &(path, content) in served.files {
            let path = Path::new(path);
            self.files.insert(
                RemoteFile::Path(path.to_owned()),
                regular_file(content.len()),
            );
            contents.insert(path, content);
        }
        let mut dirs = HashSet::new();
        for &path in served.dirs {
            let path = Path::new(path);
            self.files
                .insert(RemoteFile::Path(path.to_owned()), directory());
            dirs.insert(path);
        }

        let mut open_files: HashMap<u64, OpenFile> = HashMap::new();
        let mut open_dirs: HashSet<u64> = HashSet::new();
        let mut streams: HashSet<u64> = HashSet::new();
        let mut next_fd = FIRST_SERVED_FD;
        let mut done = std::pin::pin!(done);
        loop {
            let message = tokio::select! {
                output = &mut done => break output,
                message = self.try_consume_xstats() => message,
            };
            let Some(message) = message else {
                break done.await;
            };

            let ClientMessage::FileRequest(request) = message else {
                panic!("expected a request of a served file, got {message:?}");
            };
            let response = match request {
                FileRequest::Open(OpenFileRequest { path, open_options })
                    if let Some(&content) = contents.get(path.as_path())
                        && !open_options.truncate
                        && !open_options.create
                        && !open_options.create_new =>
                {
                    let fd = next_fd;
                    next_fd += 1;
                    self.files
                        .insert(RemoteFile::Fd(fd), regular_file(content.len()));
                    open_files.insert(fd, OpenFile { content, offset: 0 });

                    Some(FileResponse::Open(Ok(OpenFileResponse { fd })))
                }

                FileRequest::Open(OpenFileRequest { path, open_options })
                    if dirs.contains(path.as_path()) && open_options.is_read_only() =>
                {
                    let fd = next_fd;
                    next_fd += 1;
                    self.files.insert(RemoteFile::Fd(fd), directory());
                    open_dirs.insert(fd);

                    Some(FileResponse::Open(Ok(OpenFileResponse { fd })))
                }

                FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd })
                    if open_dirs.contains(&remote_fd) =>
                {
                    let fd = next_fd;
                    next_fd += 1;
                    streams.insert(fd);

                    Some(FileResponse::OpenDir(Ok(OpenDirResponse { fd })))
                }

                FileRequest::ReadDirBatch(ReadDirBatchRequest { remote_fd, .. })
                    if streams.contains(&remote_fd) =>
                {
                    Some(FileResponse::ReadDirBatch(Ok(ReadDirBatchResponse {
                        fd: remote_fd,
                        dir_entries: Vec::new(),
                    })))
                }

                FileRequest::Read(ReadFileRequest {
                    remote_fd,
                    buffer_size,
                }) if let Some(file) = open_files.get_mut(&remote_fd) => {
                    let response = read_response(file.bytes_at(file.offset, buffer_size));
                    file.offset += response.read_amount;

                    Some(FileResponse::Read(Ok(response)))
                }

                FileRequest::ReadLimited(ReadLimitedFileRequest {
                    remote_fd,
                    buffer_size,
                    start_from,
                }) if let Some(file) = open_files.get(&remote_fd) => {
                    let bytes = file.bytes_at(start_from, buffer_size);

                    Some(FileResponse::ReadLimited(Ok(read_response(bytes))))
                }

                FileRequest::Seek(SeekFileRequest { fd, seek_from })
                    if let Some(file) = open_files.get_mut(&fd) =>
                {
                    let offset = match seek_from {
                        SeekFromInternal::Start(offset) => Some(offset),
                        SeekFromInternal::Current(delta) => file.offset.checked_add_signed(delta),
                        SeekFromInternal::End(delta) => {
                            (file.content.len() as u64).checked_add_signed(delta)
                        }
                    };
                    // An offset before the start, or past what `lseek` returns, fails like in
                    // the agent, and keeps the file's offset.
                    let response = match offset.filter(|&offset| i64::try_from(offset).is_ok()) {
                        Some(offset) => {
                            file.offset = offset;
                            Ok(SeekFileResponse {
                                result_offset: offset,
                            })
                        }
                        None => Err(io::Error::from_raw_os_error(libc::EINVAL).into()),
                    };

                    Some(FileResponse::Seek(response))
                }

                FileRequest::Close(CloseFileRequest { fd: closed })
                | FileRequest::CloseDir(CloseDirRequest { remote_fd: closed }) => {
                    let was_open = open_files.remove(&closed).is_some()
                        || open_dirs.remove(&closed)
                        || streams.remove(&closed);
                    // A test may open other remote files and directory streams before, with the
                    // `expect_*` helpers, whose closes may come while this serves the files.
                    assert!(
                        was_open || served.open_descriptors.is_none(),
                        "the app closed the remote descriptor {closed}, which isn't open"
                    );
                    self.files.remove(&RemoteFile::Fd(closed));

                    None
                }

                other => panic!("expected a request of a served file, got {other:?}"),
            };

            if let Some(open_descriptors) = served.open_descriptors {
                open_descriptors.send_replace(open_files.len() + open_dirs.len() + streams.len());
            }
            if let Some(response) = response {
                self.send(DaemonMessage::File(response)).await;
            }
        }
    }
}

/// The metadata of a regular file of `size` bytes.
fn regular_file(size: usize) -> MetadataInternal {
    MetadataInternal {
        mode: S_IFREG | 0o644,
        size: size as u64,
        ..Default::default()
    }
}

/// The metadata of a directory.
fn directory() -> MetadataInternal {
    MetadataInternal {
        mode: S_IFDIR | 0o755,
        ..Default::default()
    }
}

/// The answer to a read that returns `bytes`.
fn read_response(bytes: &[u8]) -> ReadFileResponse {
    ReadFileResponse {
        bytes: bytes.to_vec().into(),
        read_amount: bytes.len() as u64,
    }
}

impl TestIntProxy {
    /// Expects the seccomp layer's open of the remote `/etc/hostname`, and answers it with the
    /// remote descriptor `fd`. [`Self::try_recv`] would answer the open by itself, and the read
    /// and the close of the file after it. After this, the test sees the read and the close, and
    /// decides how to answer the read.
    pub async fn expect_hostname_open(&mut self, fd: u64) {
        let message = self.recv_any().await;
        assert_matches!(
            &message,
            Some(ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest { path, .. })))
                if path == Path::new("/etc/hostname"),
            "expected the open of the remote hostname"
        );
        self.send(DaemonMessage::File(FileResponse::Open(Ok(
            OpenFileResponse { fd },
        ))))
        .await;
    }
}
