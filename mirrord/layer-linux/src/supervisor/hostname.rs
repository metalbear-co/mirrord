//! The remote hostname, which `uname` returns as its `nodename` when `feature.hostname` is on.
//!
//! The `LD_PRELOAD` layer hooks libc's `gethostname`, which then returns the first line of the
//! remote `/etc/hostname`. A static binary has no libc to hook, but glibc's and musl's
//! `gethostname`, and Go's `os.Hostname`, take the name from `uname`, so the filter traps `uname`
//! (see [`super::filter`]), and the supervisor executes it with the remote hostname as its
//! `nodename`. So `uname -n` returns the remote hostname too, where the `LD_PRELOAD` layer keeps
//! the local one.
//!
//! Like the `LD_PRELOAD` layer, the supervisor reads the remote file at the first trapped `uname`,
//! and keeps the name. The `uname` calls that come during the read wait for its name. A failed read
//! fails its `uname`, and the next `uname` reads the file again. The `uname` of a skipped process
//! continues in the kernel, see [`super::skip`].

use std::mem;

use mirrord_protocol::file::{
    OpenFileRequest, OpenFileResponse, OpenOptionsInternal, ReadFileRequest, ReadFileResponse,
};
use nix::errno::Errno;
use tokio::sync::OnceCell;

use super::{
    Call, CallError, CallResult, Reply, notify::Response, proxy::FileTarget,
    remote::OwnedRemoteFile,
};
use crate::sys;

/// The remote hostname, once the supervisor has read it, see the module's docs.
#[derive(Default)]
pub struct Hostname {
    name: OnceCell<Vec<u8>>,
}

impl Hostname {
    /// Executes the trapped `uname`, with the remote hostname as its `nodename`. A remote that
    /// leaves the file to the local filesystem leaves the `uname` to the kernel.
    pub async fn uname(&self, call: &Call) -> Reply {
        match self.name.get_or_try_init(|| Self::read(call)).await {
            Ok(name) => call.fake_uname(name),
            Err(CallError::LeftLocal(..)) => Response::Continue.into(),
            Err(error) => Response::error(error).into(),
        }
    }

    /// Reads the remote hostname.
    async fn read(call: &Call) -> CallResult<Vec<u8>> {
        /// The remote file that holds the hostname, as the `LD_PRELOAD` layer reads it.
        const HOSTNAME_PATH: &str = "/etc/hostname";

        /// The maximum number of bytes of [`HOSTNAME_PATH`] that the supervisor reads, as the
        /// `LD_PRELOAD` layer does.
        const MAX_HOSTNAME_FILE: u64 = 256;

        let proxy = &call.state.proxy;
        let OpenFileResponse { fd } = proxy
            .file_request(
                OpenFileRequest {
                    path: HOSTNAME_PATH.into(),
                    open_options: OpenOptionsInternal {
                        read: true,
                        ..Default::default()
                    },
                },
                FileTarget::Path,
            )
            .await?;
        // The guard closes the remote file once the read is done, or once the read is dropped
        // because the thread was killed.
        let file = OwnedRemoteFile::new(proxy.clone(), fd);
        let ReadFileResponse { bytes, .. } = proxy
            .file_request(
                ReadFileRequest {
                    remote_fd: file.fd,
                    buffer_size: MAX_HOSTNAME_FILE,
                },
                FileTarget::Descriptor,
            )
            .await?;

        let mut name = bytes.to_vec();
        if name.ends_with(b"\n") {
            name.pop();
        }

        Ok(name)
    }
}

impl Call {
    /// The reply of a `uname` whose `nodename` is `name`, and whose other fields are the
    /// machine's.
    fn fake_uname(&self, name: &[u8]) -> Reply {
        /// The longest `nodename` of the kernel, without its terminating NUL.
        const MAX_NODENAME: usize = 64;

        // SAFETY: a zeroed `utsname` is a valid value, which `uname` overwrites.
        let mut uts: libc::utsname = unsafe { mem::zeroed() };
        // SAFETY: `uts` is a valid `utsname` for `uname` to fill.
        if let Err(errno) = Errno::result(unsafe { libc::uname(&mut uts) }) {
            return Response::error(errno).into();
        }

        uts.nodename.fill(0);
        let name = name.iter().take(MAX_NODENAME);
        for (to, from) in uts.nodename.iter_mut().zip(name) {
            *to = *from as libc::c_char;
        }

        Reply {
            response: Response::Return(0),
            writes: vec![(self.arg(0), sys::as_bytes(&uts).to_vec())],
        }
    }
}
