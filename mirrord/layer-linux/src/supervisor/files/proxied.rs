//! The path operations on remote paths, which the supervisor executes with `mirrord-protocol`'s
//! file requests to the intproxy.
//!
//! The protocol has fewer operations than the kernel, so the supervisor emulates the missing ones:
//! the mode of `open`, the path-based `chmod`, `chown`, `utimens` and `truncate`, `O_NOFOLLOW`,
//! and `RENAME_NOREPLACE` (see [`RemotePath::open`] and [`RemotePath::set_attr`]). `symlink` and
//! `link` fail with `EPERM`, the xattr calls with `ENOTSUP`, and `O_TMPFILE` and `O_PATH` with
//! `EOPNOTSUPP`. A remote error becomes the errno that the remote reports
//! ([`crate::supervisor::proxy::FileTarget::errno`]).
//!
//! A path relative to the dummy of a remote directory goes with the directory's remote descriptor
//! in the requests that take one (`OpenRelative`, `MakeDirAt`, `UnlinkAt` and `Xstat`), so the
//! remote resolves it from the directory wherever the directory is now (see
//! [`RemotePath::beneath`]). These requests need no newer agent than the requests by path: an
//! agent that supports `MakeDir` and `Unlink` supports `MakeDirAt` and `UnlinkAt` too. Agents from
//! before the hardening of their path handling resolve these requests by joining the path to the
//! directory's path from when it was opened. `access`, `readlink`, `statfs` and `rename` have no
//! such request, so they always get the path joined to the directory's path from when it was
//! opened.

use std::os::unix::ffi::OsStringExt;

use mirrord_protocol::{
    ResponseError,
    file::{
        AccessFileRequest, FchmodRequest, FchownRequest, FdOpenDirRequest, FtruncateRequest,
        FutimensRequest, MakeDirAtRequest, MakeDirRequest, MetadataInternal, OpenFileRequest,
        OpenOptionsInternal, OpenRelativeFileRequest, ReadLinkFileRequest, RemoveDirRequest,
        RenameRequest, StatFsRequestV2, UnlinkAtRequest, UnlinkRequest, XstatRequest,
    },
};
use nix::errno::Errno;

use crate::supervisor::{
    Call, CallError, CallResult,
    convert::{to_protocol_times, to_stat, to_statfs, to_statx},
    notify::Response,
    proxy::{FileTarget, ProxyClient},
    remote::{Dummy, OwnedRemoteFile, RemoteDir},
};

use super::{
    decode::{Op, is_tmpfile},
    paths::{At, Last, RemotePath},
};

#[cfg(test)]
mod tests;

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

/// Whether the file mode `kind` is that of a FIFO, a socket or a device (see
/// [`At::open_existing`]).
fn is_special(kind: libc::mode_t) -> bool {
    !matches!(kind, libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK)
}

/// Translates the flags of `open(2)`. [`RemotePath::open`] emulates `O_CREAT` and `O_EXCL`.
///
/// Linux truncates the file for `O_TRUNC` even with `O_RDONLY`, which then needs write access to
/// the file too. So the remote file is opened writable for `O_TRUNC`, and the dummy keeps the
/// program's access mode.
fn open_options(flags: i32) -> OpenOptionsInternal {
    let truncate = flags & libc::O_TRUNC != 0;
    let (read, write) = match flags & libc::O_ACCMODE {
        libc::O_WRONLY => (false, true),
        libc::O_RDWR => (true, true),
        _ => (true, truncate),
    };
    let append = flags & libc::O_APPEND != 0;

    OpenOptionsInternal {
        read,
        write,
        append,
        // The remote (`std::fs::OpenOptions`) rejects truncating while appending, so
        // `RemotePath::open` truncates an appending file itself.
        truncate: truncate && !append,
        create: false,
        create_new: false,
    }
}

impl CallError {
    /// Whether a request failed because the remote doesn't support it, like the `Fchmod` and the
    /// `Ftruncate` of an agent older than `COPYFILE_VERSION`.
    fn is_unsupported(&self) -> bool {
        matches!(self, Self::LeftLocal(error) if matches!(**error, ResponseError::NotImplemented))
    }

    /// The error that a change of the mode, the owner or the times of an open remote file fails
    /// with, from the error of its request.
    ///
    /// An agent that can't change the metadata of a directory refuses these requests on a
    /// directory with `NotFile`, which becomes `EISDIR`. The syscalls that change the metadata
    /// never fail with `EISDIR`, so the change fails with `EPERM`. The syscalls return `EPERM`
    /// when the caller may not change the file, and tools like `cp -a` and `tar` tolerate it.
    pub(in crate::supervisor) fn for_metadata_change(self) -> Self {
        match self.raw_os_error() {
            Some(libc::EISDIR) => Errno::EPERM.into(),
            _ => self,
        }
    }
}

/// The path operations on remote paths and on the remote files of dummies.
impl Call {
    /// Executes the operation on a remote path.
    pub(super) async fn execute_remotely(&self, path: RemotePath, op: Op) -> CallResult<Response> {
        let proxy = &self.state.proxy;
        let nofollow = |flags: i32| flags & libc::AT_SYMLINK_NOFOLLOW != 0;

        let result = match op {
            Op::Open { flags, mode, how } => return path.open(self, flags, mode, how).await,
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
            Op::Mkdir { mode } => path.mkdir(self, mode).await?,
            Op::Unlink { flags } => path.unlink(self, flags).await?,
            Op::Truncate { len } => path.set_attr(self, Attr::Size(len), true).await?,
            Op::Chmod { .. } | Op::Chown { .. } | Op::Utimens { .. } => {
                let (attr, follow) = Attr::of(&op)?;
                path.set_attr(self, attr, follow).await?
            }
            // The protocol has no requests for these.
            Op::Symlink { .. } => return Err(Errno::EPERM.into()),
            Op::GetXattr { .. }
            | Op::ListXattr { .. }
            | Op::SetXattr { .. }
            | Op::RemoveXattr { .. } => {
                return Err(Errno::ENOTSUP.into());
            }
        };

        Ok(Response::Return(result))
    }

    /// Executes the operation on the remote file of a dummy, which an empty path with
    /// `AT_EMPTY_PATH` refers to.
    pub(super) async fn execute_on_dummy(&self, dummy: &Dummy, op: Op) -> CallResult<Response> {
        let attr = match op {
            Op::Access { mode, flags } => {
                check_access(mode, flags)?;
                // The protocol has no `faccessat` by descriptor, so the request takes the path that
                // the file was opened with.
                let access_request = AccessFileRequest {
                    pathname: dummy.path().to_path_buf(),
                    mode: mode as u8,
                };
                self.state
                    .proxy
                    .file_request(access_request, FileTarget::Path)
                    .await?;
                return Ok(Response::Return(0));
            }
            Op::Chmod { .. } | Op::Chown { .. } | Op::Utimens { .. } => Attr::of(&op)?.0,
            // The other operations don't take `AT_EMPTY_PATH`, see `Op::empty_path`.
            _ => return Ok(Response::Continue),
        };

        attr.apply(&self.state.proxy, dummy.remote_fd()).await?;

        Ok(Response::Return(0))
    }
}

/// Whether [`RemotePath::open`] created the remote file, and where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Created {
    /// The file existed.
    No,

    /// The open created the file at the path, where nothing was.
    AtPath,

    /// The open created the file at the target of the symlink at the path, which didn't exist.
    AtSymlinkTarget,
}

/// An attribute change (see [`RemotePath::set_attr`]).
enum Attr {
    Mode(libc::mode_t),

    Owner {
        uid: libc::uid_t,
        gid: libc::gid_t,
    },

    Size(i64),

    Times {
        /// The access and the modification time, [`None`] for the current time.
        times: Option<[libc::timespec; 2]>,
    },
}

impl Attr {
    /// The attribute change of a `chmod`, `chown` or `utimens`, after a check of its flags, and
    /// whether the change follows symlinks.
    fn of(op: &Op) -> Result<(Self, bool), Errno> {
        let (attr, flags) = match *op {
            Op::Chmod { mode, flags } => (Self::Mode(mode & 0o7777), flags),
            Op::Chown { uid, gid, flags } => (Self::Owner { uid, gid }, flags),
            Op::Utimens { times, flags } => (Self::Times { times }, flags),
            _ => unreachable!("not an attribute change"),
        };
        check_flags(flags, libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH)?;

        Ok((attr, flags & libc::AT_SYMLINK_NOFOLLOW == 0))
    }

    /// Applies the change to the open remote file `fd`.
    async fn apply(&self, proxy: &ProxyClient, fd: u64) -> CallResult<()> {
        match *self {
            Self::Mode(mode) => proxy
                .file_request(FchmodRequest { fd, mode }, FileTarget::Path)
                .await
                .map_err(CallError::for_metadata_change),
            Self::Owner { uid, gid } => {
                let chown_request = FchownRequest {
                    fd,
                    owner: uid,
                    group: gid,
                };
                proxy
                    .file_request(chown_request, FileTarget::Path)
                    .await
                    .map_err(CallError::for_metadata_change)
            }
            Self::Size(length) => {
                proxy
                    .file_request(FtruncateRequest { fd, length }, FileTarget::Path)
                    .await
            }
            Self::Times { times } => {
                let futimens_request = FutimensRequest {
                    fd,
                    times: to_protocol_times(times),
                };
                proxy
                    .file_request(futimens_request, FileTarget::Path)
                    .await
                    .map_err(CallError::for_metadata_change)
            }
        }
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

    /// Opens the remote file, which the caller then owns.
    async fn open(
        self,
        proxy: &ProxyClient,
        open_options: OpenOptionsInternal,
    ) -> CallResult<OwnedRemoteFile> {
        let response = match self.dir {
            Some(relative_fd) => {
                let open_request = OpenRelativeFileRequest {
                    relative_fd,
                    path: self.path,
                    open_options,
                };
                proxy.file_request(open_request, FileTarget::Path).await?
            }
            None => {
                let open_request = OpenFileRequest {
                    path: self.path,
                    open_options,
                };
                proxy.file_request(open_request, FileTarget::Path).await?
            }
        };

        Ok(OwnedRemoteFile::new(proxy.clone(), response.fd))
    }

    /// Opens an existing remote file, and returns it with its file type, if known.
    ///
    /// The supervisor refuses FIFOs, sockets and devices with `ENXIO`, which the kernel returns
    /// for the open of a socket, and never opens them remotely. The protocol has no `O_NONBLOCK`,
    /// so the remote open of a FIFO would block until another process opens the FIFO's other
    /// side. The agent executes the file requests of a session one after another, so such an open
    /// would also hold every later file request of the session, including the one that would open
    /// the other side.
    ///
    /// So unless `kind` is already known, a stat of the path, which follows symlinks like the
    /// open, comes first, and the open waits for it, which costs a round trip. When the stat
    /// fails, the open still runs, and fails the same way, or creates the file with `O_CREAT`.
    async fn open_existing(
        self,
        proxy: &ProxyClient,
        options: OpenOptionsInternal,
        kind: Option<libc::mode_t>,
    ) -> CallResult<(OwnedRemoteFile, Option<libc::mode_t>)> {
        let kind = match kind {
            Some(kind) => Some(kind),
            None => self
                .clone()
                .xstat(proxy, true)
                .await
                .ok()
                .map(|metadata| metadata.mode & libc::S_IFMT),
        };

        if kind.is_some_and(is_special) {
            return Err(Errno::ENXIO.into());
        }

        Ok((self.open(proxy, options).await?, kind))
    }

    /// Opens the remote file of an open with `O_CREAT` but without `O_EXCL`, after the
    /// supervisor's own `O_EXCL` open failed because something exists at the path (see
    /// [`RemotePath::open`]). Returns the file with its file type, if known, and whether the open
    /// created the file.
    ///
    /// The `O_EXCL` open doesn't follow a symlink at the path, so the path may be a symlink to a
    /// file that doesn't exist. The kernel then creates the file at the symlink's target. So a
    /// stat that follows the symlink comes first, and when the target doesn't exist, the open
    /// creates it, writable as at the path. The stat races with remote changes.
    async fn open_existing_for_create(
        self,
        proxy: &ProxyClient,
        options: OpenOptionsInternal,
    ) -> CallResult<(OwnedRemoteFile, Option<libc::mode_t>, Created)> {
        match self.clone().xstat(proxy, true).await {
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                let create = OpenOptionsInternal {
                    write: true,
                    truncate: false,
                    create: true,
                    ..options
                };
                let opened = self.open(proxy, create).await?;
                Ok((opened, None, Created::AtSymlinkTarget))
            }
            stat => {
                // The file may be gone again meanwhile, and the open then creates it, like the
                // kernel, as far as the remote can create it.
                let options = OpenOptionsInternal {
                    create: options.write || options.append,
                    ..options
                };
                let kind = stat.ok().map(|metadata| metadata.mode & libc::S_IFMT);
                let (opened, kind) = self.open_existing(proxy, options, kind).await?;
                Ok((opened, kind, Created::No))
            }
        }
    }

    /// Gives the directory that `mkdir` created the mode `wanted`, and keeps a setgid bit that the
    /// directory inherited from its parent, as the kernel does.
    async fn fix_dir_mode(self, proxy: &ProxyClient, wanted: libc::mode_t) -> CallResult<()> {
        let actual = self.clone().xstat(proxy, false).await?.mode & 0o7777;
        let wanted = wanted | (actual & libc::S_ISGID);

        if actual == wanted {
            return Ok(());
        }

        let read_only = OpenOptionsInternal {
            read: true,
            ..Default::default()
        };
        // The remote directory is closed when `opened` goes out of scope.
        let opened = self.open(proxy, read_only).await?;

        Attr::Mode(wanted).apply(proxy, opened.fd).await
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

    /// Emulates `RESOLVE_NO_SYMLINKS`: none of the components before the last one may be a
    /// symlink, and neither may the last one when a trailing slash makes the open follow it. The
    /// stats run concurrently, as in [`Self::check_walk`]. They race with remote changes.
    async fn check_no_symlinks(&self, call: &Call) -> CallResult<()> {
        let final_check = (self.trailing_slash && self.is_entry()).then(|| self.at());
        let components = self.ancestors_at().chain(final_check);
        let stats =
            futures::future::join_all(components.map(|at| at.xstat(&call.state.proxy, false)))
                .await;

        for metadata in stats {
            if metadata?.mode & libc::S_IFMT == libc::S_IFLNK {
                return Err(Errno::ELOOP.into());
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

    /// Opens the remote file for the program, and returns its dummy.
    ///
    /// The protocol's open has only the access mode, `O_APPEND`, `O_TRUNC`, `O_CREAT` and
    /// `O_EXCL`. The supervisor emulates the rest:
    ///
    /// - The mode of a created file. The remote applies its own umask, so the supervisor sets the
    ///   mode with `Fchmod`, but only when the supervisor created the file. To know that, an open
    ///   with `O_CREAT` but without `O_EXCL` tries `O_EXCL` first. When something exists at the
    ///   path, it opens without `O_EXCL`, and creates the file only at the target of a dangling
    ///   symlink (see [`At::open_existing_for_create`]).
    ///
    ///   The remote rejects creating a file without write access, so a created file is always
    ///   open writable remotely, and the dummy has the program's access mode. Until the `Fchmod`,
    ///   the file has the mode that the remote's umask gives it, which may grant more.
    ///
    ///   When the `Fchmod` fails, so does the open, and the supervisor removes the file that it
    ///   created at the path, by its path, because the protocol can't create a file with a mode.
    ///   So when another process replaced the file at the path meanwhile, the removal removes the
    ///   other file. The creation, the `Fchmod` and the removal finish even when the program's
    ///   thread is killed meanwhile (see [`Self::create`]).
    ///
    ///   An agent older than `COPYFILE_VERSION` has no `Fchmod`, so the file then keeps the mode
    ///   that the remote gave it, as with the `LD_PRELOAD` layer, which never sets the mode.
    /// - `O_TRUNC` with `O_APPEND`, which the remote rejects: the supervisor sends an `Ftruncate`
    ///   after the open. An agent older than `COPYFILE_VERSION` has no `Ftruncate`, so the open
    ///   then fails with the `EINVAL` of the remote's open, as with the `LD_PRELOAD` layer.
    /// - `O_TRUNC` with `O_RDONLY`, which truncates the file in Linux: the remote file is open for
    ///   writing too, and the dummy is read-only (see [`open_options`]). The `LD_PRELOAD` layer
    ///   fails such an open with the `EINVAL` of the remote's open.
    /// - The descriptor that the kernel takes for the program before it opens the file (see
    ///   [`Call::ensure_free_descriptor`]).
    /// - `O_NOFOLLOW` and `RESOLVE_NO_SYMLINKS` on the last component: an `lstat` comes first, and
    ///   a symlink fails with `ELOOP`. The `lstat` races with remote changes.
    /// - Directories, which the stat before the open finds (see [`At::open_existing`]), also get a
    ///   directory stream (`FdOpenDirRequest`) for `getdents`. `O_DIRECTORY`, or a trailing slash,
    ///   on something else fails with `ENOTDIR`. With `O_TRUNC`, a stat checks this before the
    ///   open, which would truncate the file.
    /// - FIFOs, sockets and devices fail with `ENXIO` (see [`At::open_existing`]).
    /// - `O_TMPFILE` and `O_PATH` fail with `EOPNOTSUPP`. The protocol can't create unnamed files,
    ///   and a dummy stands for an open remote file, but an `O_PATH` descriptor must not open
    ///   anything: it needs no permission, and it must not block on a FIFO.
    ///
    /// The supervisor emulates the `openat2` resolve flags as follows:
    ///
    /// - `RESOLVE_NO_SYMLINKS` on the other components: an `lstat` of each component (see
    ///   [`Self::check_no_symlinks`]).
    /// - `RESOLVE_NO_MAGICLINKS` holds without a check, because the agent resolves remote paths
    ///   with `RESOLVE_NO_MAGICLINKS`, or reads their symlinks itself, so it never follows a magic
    ///   link like `/proc/<pid>/fd/<fd>`.
    /// - `RESOLVE_NO_XDEV` fails with `EINVAL`, which the kernel returns for a flag that it doesn't
    ///   support, because the protocol doesn't tell where the mounts are. A check of the device of
    ///   each component would miss a bind mount.
    /// - `RESOLVE_BENEATH` and `RESOLVE_IN_ROOT` never come here (see [`Call::one_path`]).
    /// - `RESOLVE_CACHED` fails with `EAGAIN`, and the caller retries without it.
    ///
    /// [`crate::supervisor::remote::Remote::register`] applies the status flags (`O_NONBLOCK`,
    /// `O_APPEND`, ...) to the dummy.
    async fn open(
        self,
        call: &Call,
        flags: i32,
        mode: libc::mode_t,
        how: Option<libc::open_how>,
    ) -> CallResult<Response> {
        /// The `openat2` resolve flags that Linux 6.9 knows.
        const KNOWN_RESOLVE_FLAGS: u64 = libc::RESOLVE_NO_XDEV
            | libc::RESOLVE_NO_MAGICLINKS
            | libc::RESOLVE_NO_SYMLINKS
            | libc::RESOLVE_BENEATH
            | libc::RESOLVE_IN_ROOT
            | libc::RESOLVE_CACHED;

        let proxy = &call.state.proxy;

        if is_tmpfile(flags) || flags & libc::O_PATH != 0 {
            return Err(Errno::EOPNOTSUPP.into());
        }

        let create = flags & libc::O_CREAT != 0;
        let excl = create && flags & libc::O_EXCL != 0;
        let mut nofollow = flags & libc::O_NOFOLLOW != 0;
        let mut no_symlinks = false;
        if let Some(how) = &how {
            if how.resolve & !KNOWN_RESOLVE_FLAGS != 0 || how.resolve & libc::RESOLVE_NO_XDEV != 0 {
                return Err(Errno::EINVAL.into());
            }
            if how.resolve & libc::RESOLVE_CACHED != 0 {
                return Err(Errno::EAGAIN.into());
            }
            if how.mode & !0o7777 != 0 || (how.mode != 0 && !create) {
                return Err(Errno::EINVAL.into());
            }
            no_symlinks = how.resolve & libc::RESOLVE_NO_SYMLINKS != 0;
            nofollow |= no_symlinks;
        }

        if create && flags & libc::O_DIRECTORY != 0 {
            return Err(Errno::EINVAL.into());
        }
        if create && (self.must_be_dir() || self.is_root()) {
            return Err(Errno::EISDIR.into());
        }

        let want_dir = flags & libc::O_DIRECTORY != 0 || self.must_be_dir();
        let nofollow = nofollow && !self.must_be_dir();
        if no_symlinks {
            self.check_no_symlinks(call).await?;
        }
        self.check_walk(call, false).await?;

        let mut kind = None;
        // `O_EXCL` never follows a symlink, and the remote fails with `EEXIST`.
        if nofollow && !excl {
            match self.at().xstat(proxy, false).await {
                Ok(metadata) if metadata.mode & libc::S_IFMT == libc::S_IFLNK => {
                    return Err(Errno::ELOOP.into());
                }
                Ok(metadata) if is_special(metadata.mode & libc::S_IFMT) => {
                    return Err(Errno::ENXIO.into());
                }
                Ok(metadata) => kind = Some(metadata.mode & libc::S_IFMT),
                Err(error) if create && error.raw_os_error() == Some(libc::ENOENT) => {}
                Err(error) => return Err(error),
            }
        }

        let options = open_options(flags);
        // The remote truncates at the open, except while appending, see `open_options`.
        let truncate = flags & libc::O_TRUNC != 0;
        // A truncating open that must fail because the file isn't a directory has to fail before
        // the remote truncates. The stat races with remote changes.
        if want_dir && truncate && kind.is_none() {
            kind = Some(self.at().xstat(proxy, true).await?.mode & libc::S_IFMT);
        }
        if want_dir && kind.is_some_and(|kind| kind != libc::S_IFDIR) {
            return Err(Errno::ENOTDIR.into());
        }

        let umask = if create || truncate {
            call.ensure_free_descriptor()?;
            // Only a created file gets the umask.
            let umask = if create { call.thread_umask()? } else { 0 };
            // The descriptor table and the umask belonged to the trapped thread only if the
            // notification is still valid.
            call.ensure_valid()?;
            umask
        } else {
            0
        };

        let (opened, created) = if create {
            let mode = mode & !umask & 0o7777;
            let creation =
                tokio::task::spawn_local(self.clone().create(proxy.clone(), options, excl, mode));
            let (opened, opened_kind, created) =
                creation.await.unwrap_or_else(|_| Err(Errno::EIO.into()))?;
            kind = opened_kind;
            (opened, created)
        } else {
            let (opened, opened_kind) = self.at().open_existing(proxy, options, kind).await?;
            kind = opened_kind;
            (opened, Created::No)
        };

        // From here on, the open happened: a failure, or a killed thread, drops `opened` and
        // `dir`, which closes the remote file and its directory stream again.
        let remote_fd = opened.fd;
        let is_dir = match kind {
            _ if created != Created::No => false,
            Some(kind) => kind == libc::S_IFDIR,
            // `FdOpenDirRequest` fails with `ENOTDIR` if the file isn't a directory.
            None if want_dir => true,
            // For example, the file was replaced remotely right after the open.
            None => {
                let fstat_request = XstatRequest {
                    path: None,
                    fd: Some(remote_fd),
                    follow_symlink: true,
                };
                let response = proxy.file_request(fstat_request, FileTarget::Path).await?;
                response.metadata.mode & libc::S_IFMT == libc::S_IFDIR
            }
        };

        if want_dir && !is_dir {
            return Err(Errno::ENOTDIR.into());
        }

        let dir = if is_dir {
            if create {
                return Err(Errno::EISDIR.into());
            }
            let response = proxy
                .file_request(FdOpenDirRequest { remote_fd }, FileTarget::Path)
                .await?;
            Some(RemoteDir::new(proxy.clone(), response.fd))
        } else {
            None
        };

        // The remote didn't truncate the appending file at the open, see `open_options`.
        if truncate && options.append && created == Created::No {
            let ftruncate_request = FtruncateRequest {
                fd: remote_fd,
                length: 0,
            };
            match proxy
                .file_request(ftruncate_request, FileTarget::Path)
                .await
            {
                Ok(()) => {}
                Err(error) if error.is_unsupported() => {
                    return Err(Errno::EINVAL.into());
                }
                Err(error) => return Err(error),
            }
        }

        let dir_fd = dir.as_ref().map(|dir| dir.fd);
        let fd = call
            .state
            .remote
            .register(opened, self.request, dir, flags)?;

        tracing::debug!(
            tid = call.notif.tid,
            path = %self.path.display(),
            remote_fd,
            ?dir_fd,
            ?created,
            "remote file opened"
        );

        Ok(Response::InjectFd {
            fd,
            cloexec: flags & libc::O_CLOEXEC != 0,
        })
    }

    /// Opens the remote file of an open with `O_CREAT` for [`Self::open`]. Gives a file that the
    /// open created the program's `mode`, or removes the file again when the remote fails to set
    /// the mode. Returns the file with its file type, if known, and whether the open created the
    /// file.
    ///
    /// [`Self::open`] runs this function in a task of its own, which finishes even when the
    /// handler is dropped because the program's thread was killed. A created file then still gets
    /// its mode, or is removed, and is closed afterwards. Otherwise the file would keep the mode
    /// that the remote's umask gave it.
    async fn create(
        self,
        proxy: ProxyClient,
        options: OpenOptionsInternal,
        excl: bool,
        mode: libc::mode_t,
    ) -> CallResult<(OwnedRemoteFile, Option<libc::mode_t>, Created)> {
        let create_new = OpenOptionsInternal {
            write: true,
            truncate: false,
            create_new: true,
            ..options
        };
        let (opened, kind, created) = match self.at().open(&proxy, create_new).await {
            Ok(opened) => (opened, None, Created::AtPath),
            Err(error) if !excl && error.raw_os_error() == Some(libc::EEXIST) => {
                self.at().open_existing_for_create(&proxy, options).await?
            }
            Err(error) => return Err(error),
        };

        if created == Created::No {
            return Ok((opened, kind, created));
        }

        let chmod_request = FchmodRequest {
            fd: opened.fd,
            mode,
        };
        match proxy.file_request(chmod_request, FileTarget::Path).await {
            Ok(()) => {}
            Err(error) if error.is_unsupported() => {
                tracing::debug!(
                    path = %self.path.display(),
                    "the remote can't set the mode of a created file, which keeps the mode \
                     that the remote gave it"
                );
            }
            // The file keeps the mode that the remote's umask gave it, which may grant more than
            // the program asked for, so the open fails rather than handing the file to the program.
            Err(error) => {
                if created == Created::AtPath {
                    self.remove_created(&proxy).await;
                }
                return Err(error);
            }
        }

        Ok((opened, kind, created))
    }

    /// Removes the file that [`Self::create`] created at the path, but couldn't give the program's
    /// mode. The open fails anyway, so a failure here only leaves the file behind, and the
    /// supervisor logs it.
    async fn remove_created(&self, proxy: &ProxyClient) {
        let At {
            dir,
            path: pathname,
        } = self.at();
        let removed = match dir {
            Some(dirfd) => {
                let unlink_request = UnlinkAtRequest {
                    dirfd: Some(dirfd),
                    pathname,
                    flags: 0,
                };
                proxy.file_request(unlink_request, FileTarget::Path).await
            }
            None => {
                proxy
                    .file_request(UnlinkRequest { pathname }, FileTarget::Path)
                    .await
            }
        };

        if let Err(error) = removed {
            tracing::warn!(
                path = %self.path.display(),
                %error,
                "failed to remove a created file whose mode couldn't be set"
            );
        }
    }

    /// `mkdir` of the remote path.
    ///
    /// The protocol takes a mode, but the remote applies its own umask, so the supervisor fixes
    /// the mode with `Fchmod` when it differs from the requested one (see [`At::fix_dir_mode`]).
    /// The `Fchmod` needs to open the directory, which works only if the owner can read it.
    async fn mkdir(&self, call: &Call, mode: libc::mode_t) -> CallResult<i64> {
        /// The permission bits that `mkdir` honors.
        const MKDIR_MODE_MASK: libc::mode_t = 0o1777;

        let proxy = &call.state.proxy;

        if !self.is_entry() {
            return Err(Errno::EEXIST.into());
        }
        self.check_walk(call, false).await?;

        let wanted = mode & MKDIR_MODE_MASK & !call.thread_umask()?;
        let At {
            dir,
            path: pathname,
        } = self.at();
        match dir {
            Some(dirfd) => {
                let mkdir_request = MakeDirAtRequest {
                    dirfd,
                    pathname,
                    mode: wanted,
                };
                proxy.file_request(mkdir_request, FileTarget::Path).await?
            }
            None => {
                let mkdir_request = MakeDirRequest {
                    pathname,
                    mode: wanted,
                };
                proxy.file_request(mkdir_request, FileTarget::Path).await?
            }
        }

        if let Err(error) = self.at().fix_dir_mode(proxy, wanted).await {
            tracing::warn!(
                path = %self.path.display(),
                mode = wanted,
                %error,
                "failed to set the mode of a created directory"
            );
        }

        Ok(0)
    }

    /// `unlink`, or `rmdir` with `AT_REMOVEDIR`, of the remote path. The checks of the final
    /// component are the kernel's.
    async fn unlink(&self, call: &Call, flags: i32) -> CallResult<i64> {
        let proxy = &call.state.proxy;

        check_flags(flags, libc::AT_REMOVEDIR)?;
        self.check_walk(call, false).await?;

        let remove_dir = flags & libc::AT_REMOVEDIR != 0;
        if remove_dir {
            match self.last {
                Last::Dot => return Err(Errno::EINVAL.into()),
                Last::DotDot => return Err(Errno::ENOTEMPTY.into()),
                Last::Normal if self.is_root() => return Err(Errno::EBUSY.into()),
                Last::Normal => {}
            }
        } else {
            if !self.is_entry() {
                return Err(Errno::EISDIR.into());
            }
            if self.trailing_slash {
                let metadata = self.at().xstat(proxy, true).await?;
                let errno = if metadata.mode & libc::S_IFMT == libc::S_IFDIR {
                    Errno::EISDIR
                } else {
                    Errno::ENOTDIR
                };
                return Err(errno.into());
            }
        }

        let At {
            dir,
            path: pathname,
        } = self.at();
        match dir {
            Some(dirfd) => {
                let unlink_request = UnlinkAtRequest {
                    dirfd: Some(dirfd),
                    pathname,
                    flags: flags as u32,
                };
                proxy.file_request(unlink_request, FileTarget::Path).await?
            }
            None if remove_dir => {
                proxy
                    .file_request(RemoveDirRequest { pathname }, FileTarget::Path)
                    .await?
            }
            None => {
                proxy
                    .file_request(UnlinkRequest { pathname }, FileTarget::Path)
                    .await?
            }
        }

        Ok(0)
    }

    /// `chmod`, `chown`, `utimens` or `truncate` of the remote path.
    ///
    /// The protocol has these operations by descriptor only, so the supervisor opens the path,
    /// changes the file and closes it. It opens a directory read-only, the file of a `truncate`
    /// write-only, and another regular file read-only, or write-only when it can't read the file.
    /// So the change fails with `EACCES` where the owner has no access, for example in a `chmod`
    /// of a file with mode `000`, which succeeds locally. A change of a directory fails with
    /// `EPERM` when the agent can't change the metadata of a directory (see
    /// [`CallError::for_metadata_change`]).
    ///
    /// The supervisor never opens symlinks (with `AT_SYMLINK_NOFOLLOW`), FIFOs, sockets and
    /// devices, because the open would follow the symlink, block on the FIFO or have side effects
    /// on the device. On these files, a change of the mode or the times fails with `EOPNOTSUPP`,
    /// which Linux returns for `fchmodat(AT_SYMLINK_NOFOLLOW)`, and `truncate` fails with
    /// `EINVAL`. A change of the owner fails with `EPERM`, which tools such as `cp -a` and `tar`
    /// tolerate for unprivileged users, and a "change" of the owner to the current owner succeeds.
    async fn set_attr(&self, call: &Call, attr: Attr, follow: bool) -> CallResult<i64> {
        let proxy = &call.state.proxy;

        if matches!(attr, Attr::Size(length) if length < 0) {
            return Err(Errno::EINVAL.into());
        }
        self.check_walk(call, true).await?;

        let metadata = self.at().xstat(proxy, follow || self.must_be_dir()).await?;
        let kind = metadata.mode & libc::S_IFMT;
        match (kind, &attr) {
            (libc::S_IFDIR, Attr::Size(..)) => return Err(Errno::EISDIR.into()),
            (libc::S_IFREG | libc::S_IFDIR, _) => {}
            (_, Attr::Size(..)) => return Err(Errno::EINVAL.into()),
            (_, Attr::Mode(..) | Attr::Times { .. }) => {
                return Err(Errno::EOPNOTSUPP.into());
            }
            (_, &Attr::Owner { uid, gid }) => {
                let unchanged = |wanted: u32, current: u32| wanted == u32::MAX || wanted == current;
                return if unchanged(uid, metadata.user_id) && unchanged(gid, metadata.group_id) {
                    Ok(0)
                } else {
                    Err(Errno::EPERM.into())
                };
            }
        }

        let read_only = OpenOptionsInternal {
            read: true,
            ..Default::default()
        };
        let write_only = OpenOptionsInternal {
            write: true,
            ..Default::default()
        };
        let opened = if kind == libc::S_IFDIR {
            // Directories can't be opened for writing.
            self.at().open(proxy, read_only).await?
        } else if matches!(attr, Attr::Size(..)) {
            self.at().open(proxy, write_only).await?
        } else {
            match self.at().open(proxy, read_only).await {
                Err(error) if error.raw_os_error() == Some(libc::EACCES) => self
                    .at()
                    .open(proxy, write_only)
                    .await
                    .map_err(|_| Errno::EACCES)?,
                result => result?,
            }
        };

        attr.apply(proxy, opened.fd).await?;

        Ok(0)
    }

    /// `rename` of the remote path to the remote path `new`.
    ///
    /// The supervisor emulates `RENAME_NOREPLACE` with a stat of `new` followed by a plain rename,
    /// which races with remote changes: the rename replaces a file that was created at `new` in
    /// between. `RENAME_EXCHANGE` and `RENAME_WHITEOUT` fail with `EINVAL`, because the protocol
    /// doesn't support them.
    pub(super) async fn rename(&self, call: &Call, new: &Self, flags: u32) -> CallResult<i64> {
        let proxy = &call.state.proxy;

        if flags & !libc::RENAME_NOREPLACE != 0 {
            return Err(Errno::EINVAL.into());
        }
        let noreplace = flags & libc::RENAME_NOREPLACE != 0;

        // No request takes a directory, see the module's docs. The stats below get the same paths
        // as the rename, so that they look at the files that the rename changes.
        let (old, new) = (self.lexical(), new.lexical());
        if !old.is_entry() {
            return Err(Errno::EBUSY.into());
        }
        if !new.is_entry() {
            let errno = if noreplace {
                Errno::EEXIST
            } else {
                Errno::EBUSY
            };
            return Err(errno.into());
        }
        old.check_walk(call, false).await?;
        new.check_walk(call, false).await?;

        // A trailing slash on either side requires a directory to rename.
        if (old.trailing_slash || new.trailing_slash)
            && old.at().xstat(proxy, false).await?.mode & libc::S_IFMT != libc::S_IFDIR
        {
            return Err(Errno::ENOTDIR.into());
        }
        if noreplace {
            match new.at().xstat(proxy, false).await {
                Ok(..) => return Err(Errno::EEXIST.into()),
                Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
                Err(error) => return Err(error),
            }
        }

        let rename_request = RenameRequest {
            old_path: old.path,
            new_path: new.path,
        };
        proxy.file_request(rename_request, FileTarget::Path).await?;

        Ok(0)
    }
}
