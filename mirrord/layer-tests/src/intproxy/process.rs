//! The helpers of the tests of the seccomp layer's process handling: the remote hostname that an
//! app gets, and a remote file that an app reads to its end.

use mirrord_protocol::{
    ClientMessage, FileRequest,
    file::{CloseFileRequest, MetadataInternal, ReadFileRequest},
};

use super::{HOSTNAME, RemoteFile, S_IFREG, TestIntProxy};

impl TestIntProxy {
    /// The first line of the remote `/etc/hostname`, with its newline, which [`Self::try_recv`]
    /// serves to the seccomp layer, so an app under the seccomp layer gets it as its hostname.
    pub const REMOTE_HOSTNAME: &[u8] = HOSTNAME;

    /// Serves the remote file `fd`, which holds `contents`, to an app that reads it to its end
    /// and closes it. The reads get the contents in order, and the stats of the file get its size.
    pub async fn serve_file_until_close(&mut self, fd: u64, contents: &[u8]) {
        self.files.insert(
            RemoteFile::Fd(fd),
            MetadataInternal {
                mode: S_IFREG | 0o644,
                size: contents.len() as u64,
                ..Default::default()
            },
        );

        let mut unread = contents;
        loop {
            match self.consume_xstats().await {
                ClientMessage::FileRequest(FileRequest::Read(ReadFileRequest {
                    remote_fd,
                    buffer_size,
                })) if remote_fd == fd => {
                    let (read, rest) = unread.split_at(unread.len().min(buffer_size as usize));
                    unread = rest;
                    self.answer_file_read(read.to_vec()).await;
                }
                ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd: closed }))
                    if closed == fd =>
                {
                    break;
                }
                other => {
                    panic!("expected a read or the close of the remote file {fd}, got {other:?}")
                }
            }
        }

        self.files.remove(&RemoteFile::Fd(fd));
    }
}
