//! The path operations on remote paths, which the supervisor executes with `mirrord-protocol`'s
//! file requests to the intproxy.
//!
//! `symlink` fails with `EPERM`, and the xattr calls with `ENOTSUP`, because the protocol has no
//! requests for them. A remote error becomes the errno that the remote reports
//! ([`crate::supervisor::proxy::FileTarget::errno`]).
//!
//! A path relative to the dummy of a remote directory goes with the directory's remote descriptor
//! in the requests that take one (`Xstat`), so the remote resolves it from the directory wherever
//! the directory is now (see [`RemotePath::beneath`]). Agents from before the hardening of their
//! path handling resolve these requests by joining the path to the directory's path from when it
//! was opened. `access`, `readlink` and `statfs` have no such request, so they always get the path
//! joined to the directory's path from when it was opened.

use std::os::unix::ffi::OsStringExt;

use mirrord_protocol::file::{
    AccessFileRequest, MetadataInternal, ReadLinkFileRequest, StatFsRequestV2, XstatRequest,
};
use nix::errno::Errno;

use crate::supervisor::{
    Call, CallResult,
    convert::{to_stat, to_statfs, to_statx},
    notify::Response,
    proxy::{FileTarget, ProxyClient},
};

use super::{
    decode::Op,
    paths::{At, RemotePath},
};

/// Fails with `EINVAL` if `flags` has bits outside of `allowed`, as the kernel does before it
/// looks at the path.
fn check_flags(flags: i32, allowed: i32) -> Result<(), Errno> {
    if flags & !allowed != 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(())
    }
}

/// Checks the arguments of `faccessat2`.
fn check_access(mode: i32, flags: i32) -> Result<(), Errno> {
    check_flags(mode, libc::F_OK | libc::R_OK | libc::W_OK | libc::X_OK)?;
    check_flags(
        flags,
        libc::AT_SYMLINK_NOFOLLOW | libc::AT_EACCESS | libc::AT_EMPTY_PATH,
    )
}

/// The path operations on remote paths.
impl Call {
    /// Executes the operation on a remote path.
    pub(super) async fn execute_remotely(&self, path: RemotePath, op: Op) -> CallResult<Response> {
        let proxy = &self.state.proxy;
        let nofollow = |flags: i32| flags & libc::AT_SYMLINK_NOFOLLOW != 0;

        let result = match op {
            Op::Stat { flags, buf } => {
                check_flags(
                    flags,
                    libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT | libc::AT_EMPTY_PATH,
                )?;

                let stat = to_stat(&path.stat(self, nofollow(flags)).await?);

                self.ensure_valid()?;
                self.mem.write_value(buf, &stat)?;
                0
            }
            Op::Statx { flags, mask, buf } => {
                check_flags(
                    flags,
                    libc::AT_SYMLINK_NOFOLLOW
                        | libc::AT_NO_AUTOMOUNT
                        | libc::AT_EMPTY_PATH
                        | libc::AT_STATX_SYNC_TYPE,
                )?;

                if flags & libc::AT_STATX_SYNC_TYPE == libc::AT_STATX_SYNC_TYPE
                    || mask & libc::STATX__RESERVED as u32 != 0
                {
                    return Err(Errno::EINVAL.into());
                }

                let statx = to_statx(&path.stat(self, nofollow(flags)).await?);

                self.ensure_valid()?;
                self.mem.write_value(buf, &statx)?;
                0
            }
            Op::Statfs { buf } => {
                // No request takes a directory, see the module's docs.
                let path = path.absolute();
                path.check_walk(self, true).await?;

                let statfs_request = StatFsRequestV2 { path: path.request };
                let response = proxy.file_request(statfs_request, FileTarget::Path).await?;

                let statfs = to_statfs(&response.metadata);

                self.ensure_valid()?;
                self.mem.write_value(buf, &statfs)?;
                0
            }
            Op::Access { mode, flags } => {
                check_access(mode, flags)?;

                // No request takes a directory, see the module's docs.
                let path = path.absolute();
                path.check_walk(self, true).await?;

                // The protocol has no `AT_SYMLINK_NOFOLLOW`. As in the kernel, a symlink itself
                // grants everything.
                if nofollow(flags)
                    && !path.must_be_dir()
                    && path.at().xstat(proxy, false).await?.mode & libc::S_IFMT == libc::S_IFLNK
                {
                    return Ok(Response::Return(0));
                }

                let access_request = AccessFileRequest {
                    pathname: path.request,
                    mode: mode as u8,
                };
                proxy.file_request(access_request, FileTarget::Path).await?;
                0
            }
            Op::Readlink { buf, size } => {
                // No request takes a directory, see the module's docs.
                let path = path.absolute();
                path.check_walk(self, true).await?;

                // A trailing slash follows the symlink to a directory.
                if path.must_be_dir() {
                    return Err(Errno::EINVAL.into());
                }

                let readlink_request = ReadLinkFileRequest { path: path.request };
                let response = proxy
                    .file_request(readlink_request, FileTarget::Path)
                    .await?;

                let mut target = response.path.into_os_string().into_vec();
                target.truncate(size);
                self.ensure_valid()?;
                self.mem.write(buf, &target)?;
                target.len() as i64
            }
            // The protocol has no requests for these.
            Op::Symlink { .. } => return Err(Errno::EPERM.into()),
            Op::GetXattr { .. }
            | Op::ListXattr { .. }
            | Op::SetXattr { .. }
            | Op::RemoveXattr { .. } => {
                return Err(Errno::ENOTSUP.into());
            }
            _ => return Err(Errno::ENOSYS.into()),
        };

        Ok(Response::Return(result))
    }
}

/// The remote operations on a path as a request gets it.
impl At {
    async fn xstat(self, proxy: &ProxyClient, follow: bool) -> CallResult<MetadataInternal> {
        let xstat_request = XstatRequest {
            path: Some(self.path),
            fd: self.dir,
            follow_symlink: follow,
        };

        proxy
            .file_request(xstat_request, FileTarget::Path)
            .await
            .map(|response| response.metadata)
    }
}

/// The remote operations on a path.
impl RemotePath {
    /// Emulates the kernel's checks of the components before a `.` or `..` (see
    /// [`RemotePath::walked`]), and with `final_dir`, of a trailing slash, which the requests
    /// don't get: these components must be directories. The stats run concurrently, in one round
    /// trip, and the first failure in the order of the walk decides, as in the kernel.
    async fn check_walk(&self, call: &Call, final_dir: bool) -> CallResult<()> {
        let final_check = (final_dir && self.trailing_slash && self.is_entry()).then(|| self.at());
        let dirs = self.walked_at().chain(final_check);
        let stats =
            futures::future::join_all(dirs.map(|dir| dir.xstat(&call.state.proxy, true))).await;

        for metadata in stats {
            if metadata?.mode & libc::S_IFMT != libc::S_IFDIR {
                return Err(Errno::ENOTDIR.into());
            }
        }

        Ok(())
    }

    /// `stat` of the remote path. A trailing slash, or a final `.` or `..`, follows symlinks and
    /// requires a directory.
    async fn stat(&self, call: &Call, nofollow: bool) -> CallResult<MetadataInternal> {
        // Both only read, so they run concurrently.
        let (walk, metadata) = futures::join!(
            self.check_walk(call, false),
            self.at()
                .xstat(&call.state.proxy, !nofollow || self.must_be_dir())
        );

        walk?;
        let metadata = metadata?;
        if self.must_be_dir() && metadata.mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(Errno::ENOTDIR.into());
        }

        Ok(metadata)
    }
}
