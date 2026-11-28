//! The stats of file dummies.

use mirrord_protocol::file::{MetadataInternal, XstatRequest};
use nix::errno::Errno;

use crate::{
    supervisor::{
        CallResult, Reply,
        convert::{to_stat, to_statx},
        notify::Response,
    },
    sys,
};

use super::{Dummy, Remote};

impl Remote {
    pub(super) async fn metadata(&self, dummy: &Dummy) -> CallResult<MetadataInternal> {
        let response = self
            .request(XstatRequest {
                path: None,
                fd: Some(dummy.file.fd),
                follow_symlink: true,
            })
            .await?;

        Ok(response.metadata)
    }

    /// `fstat`, or `statx` with its mask, into the program's `buf`.
    pub(super) async fn stat(
        &self,
        dummy: &Dummy,
        buf: u64,
        statx_mask: Option<u32>,
    ) -> CallResult<Reply> {
        let metadata = self.metadata(dummy).await?;
        let bytes = match statx_mask {
            None => sys::as_bytes(&to_stat(&metadata)).to_vec(),
            Some(mask) if mask & libc::STATX__RESERVED as u32 != 0 => {
                return Err(Errno::EINVAL.into());
            }
            Some(_) => sys::as_bytes(&to_statx(&metadata)).to_vec(),
        };

        Ok(Reply {
            response: Response::Return(0),
            writes: vec![(buf, bytes)],
        })
    }
}
