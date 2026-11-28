//! The handlers of the trapped path syscalls.
//!
//! When a syscall refers to a remote path, the supervisor executes the operation with
//! `mirrord-protocol`'s file requests to the intproxy ([`proxied`]), and returns the result. For
//! an `open`, the intproxy opens the remote file, and the program gets a *dummy* descriptor that
//! stands for the remote file (see [`super::remote`]). The supervisor emulates the data syscalls
//! on the dummy. All other syscalls continue in the kernel.
//!
//! [`decode`](mod@decode) turns a syscall into an operation, [`Call::resolve_path`] decides with
//! [`paths`] where the operation's path leads, and [`local`] or [`proxied`] executes the operation.
//!
//! # Paths
//!
//! The fs configuration (`feature.fs`) decides where a path leads, as in the `LD_PRELOAD` layer
//! (see [`Resolved::classify`]). In short:
//!
//! 1. A relative path is local, as in the `LD_PRELOAD` layer, unless its directory descriptor is
//!    the dummy of a remote directory ([`super::remote::Remote::lookup`]). The path is then remote,
//!    relative to the remote directory (see [`paths::RemotePath::beneath`]). The exception is a
//!    write that the configuration keeps local, as in the `read` mode: the supervisor executes it
//!    on the local path (see [`Resolved::beneath`]). These rules also cover a `rename` that mixes
//!    such paths with absolute ones. A relative path is never remote through the working
//!    directory, because the supervisor can't change the program's working directory, and
//!    `fchdir` to a dummy fails with `ENOTDIR`.
//! 2. An absolute path goes where the configuration sends the path that the program gave, after
//!    `feature.fs.mapping`. The intproxy gets the remote path with its `.` and `..`, so that the
//!    remote resolves a `..` after a symlink from the symlink's target, as the kernel does (see
//!    [`paths::RemotePath`]).
//! 3. The supervisor itself executes the operation on a local path that the mapping changed,
//!    because the program's memory holds the original path. In such a path, `/proc/self` and
//!    `/proc/thread-self` lead to the program. The supervisor also executes the operations on the
//!    content and the attributes of a remote file that `feature.fs.prefetch` copied, writes
//!    included, on the local copy, so that they never reach the remote (see
//!    [`Resolved::classify`]), even through a path relative to the dummy of a remote directory
//!    (see [`Resolved::beneath`]).
//! 4. A path that the configuration doesn't find (`not_found`) fails with `ENOENT`.
//! 5. The calls that operate on a descriptor (`newfstatat` and `statx` with `AT_EMPTY_PATH` and an
//!    empty path, `utimensat` with a NULL path, and on x86-64, `futimesat` with a NULL path)
//!    aren't path syscalls. [`super::remote`] emulates them on dummies before they reach
//!    [`Call::handle_path`], and they continue in the kernel on other descriptors.
//! 6. When the remote leaves an operation to the local filesystem, because of an operator's policy
//!    or because the remote doesn't support the request, the syscall continues in the kernel. The
//!    `LD_PRELOAD` layer executes such an operation locally too (see [`CallError::LeftLocal`]).
//! 7. `/etc/resolv.conf` is always the machine's file, whatever the fs configuration says (see the
//!    next section).
//!
//! # `/etc/resolv.conf`
//!
//! The nameservers in `/etc/resolv.conf` decide where the program's DNS queries go (see
//! [`super::dns`]), so the file is always the machine's, whatever the fs configuration says. When
//! `feature.network.dns` is on, the operations that read the file and follow symlinks (`open` for
//! reading, `stat`, `access`, `getxattr`, ...) get the mocked `resolv.conf` instead, even without
//! the fs configuration. The operations on the path itself (`lstat`, `readlink`, `O_NOFOLLOW`,
//! ...) see the real file, which is often a symlink, for example to
//! `../run/systemd/resolve/stub-resolv.conf` on Ubuntu. The writes, `link` and `rename` see the
//! real file too. The supervisor normalizes the path lexically, as it does the remote paths.
//!
//! The reads through other paths to the file get the mock too. These are the target of the
//! symlink, which a program may resolve first, and `resolv.conf` relative to a descriptor of
//! `/etc` or to the working directory `/etc`. The supervisor recognizes them with a `stat` of the
//! file that they lead to. Every path syscall goes through this check, so the supervisor runs the
//! `stat` only for names that end with `resolv.conf`, as the targets of the symlink do. So a
//! program reads the real file through a hard link, or through a symlink with another name. A
//! non-dumpable program also reads the real file through a relative path, because the supervisor
//! can't see its working directory and descriptors. An `O_PATH` open, which reads nothing, gets
//! the real file too, because the supervisor can't inject an `O_PATH` descriptor (see [`local`]).
//!
//! # The program's memory
//!
//! 1. The supervisor reads the arguments with `process_vm_readv`. When the read fails, the syscall
//!    continues in the kernel, which gives the right result for bad pointers (`EFAULT`) and for
//!    local paths. [`Call::unreadable`] describes what this means for non-dumpable programs.
//! 2. A [`Call::ensure_valid`] check follows every read, because the tid could have been reused.
//! 3. The supervisor writes the results (`stat` buffers, `readlink` targets, ...) right after a
//!    [`Call::ensure_valid`] check, with no await in between.
//!
//! Signals don't interrupt the operations. The supervisor holds the thread until the operation
//! completes, and the thread gets its signals right after the reply (see [`Call::handle_file`]).
//!
//! The local operations (see item 3 under "Paths") run on the blocking pool, because they may
//! block (see [`local`]). The remote requests are asynchronous.
//!
//! # Limitations
//!
//! Besides the operations that the protocol lacks (see [`proxied`]):
//!
//! - `rename` and `link` decide on their paths as writes, because the `read` mode must not change
//!   the remote. So in the `read` mode, they act on the local paths. The `LD_PRELOAD` layer
//!   decides on the paths of `rename` as reads, and so renames remote files in the `read` mode.
//!   Likewise, in the `read` mode, a write relative to the dummy of a remote directory acts on the
//!   local path, where the `LD_PRELOAD` layer sends it to the remote (see
//!   [`Resolved::beneath`]).
//! - `rename` gets its paths normalized lexically, as in the `LD_PRELOAD` layer, so a `..` after
//!   a symlink to a directory leads to the symlink's parent rather than to the parent of the
//!   symlink's target. Likewise, `feature.fs.prefetch` serves the copy of the lexically normalized
//!   path.
//! - An `O_PATH` open of a local path that the supervisor opens itself (see item 3 under "Paths")
//!   fails with `EOPNOTSUPP`, like that of a remote path, because `SECCOMP_IOCTL_NOTIF_ADDFD`
//!   can't inject an `O_PATH` descriptor (see [`local`]).
//! - The supervisor doesn't trap the `*xattrat` syscalls of Linux 6.13, so they never reach remote
//!   files.
//! - `access`, `readlink`, `statfs` and `rename` of a path relative to the dummy of a remote
//!   directory use the directory's path from when it was opened, because the protocol has no
//!   requests for them that take a directory. The other operations resolve the path from the
//!   remote directory, wherever it is now (see [`proxied`]).
//! - An open of a file dummy's magic link, like `/proc/self/fd/<fd>`, opens the remote file again
//!   by the path that it was opened with. So the open fails once the file is unlinked, and it opens
//!   another file once another file has taken the path. A write through the link goes where a write
//!   to that path goes (see [`Resolved::reopen`]). Without mirrord, the kernel opens the file that
//!   the descriptor refers to. An open of a directory dummy's magic link opens the remote directory
//!   itself.
//! - `openat2` fails with `EINVAL` with `RESOLVE_NO_XDEV` on a remote path, and with
//!   `RESOLVE_BENEATH` or `RESOLVE_IN_ROOT` from the dummy of a remote directory (see [`proxied`]
//!   and [`Call::one_path`]).

use std::{
    ffi::{CStr, OsStr},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
    rc::Rc,
};

use mirrord_layer_lib::file::filter::{FileFilter, PathUse};
use nix::{errno::Errno, sys::stat::stat};

use self::{
    decode::{Decoded, Op, PathArg, TwoPathOp},
    local::Side,
    paths::{Access, Resolved},
};
use super::{Call, CallError, blocking, dns::RESOLV_CONF, notify::Response};
use crate::sys::{self, task_tgid};

mod decode;
mod local;
mod paths;
mod proxied;

/// Why a handler doesn't emulate the syscall.
enum Bail {
    /// The kernel executes the syscall.
    Continue,

    /// The syscall fails with this error.
    Fail(CallError),
}

impl From<CallError> for Bail {
    /// A path request that the remote leaves to the local filesystem continues in the kernel,
    /// see the module's docs.
    fn from(error: CallError) -> Self {
        match error {
            CallError::LeftLocal(..) => Self::Continue,
            error => Self::Fail(error),
        }
    }
}

impl From<io::Error> for Bail {
    fn from(error: io::Error) -> Self {
        Self::Fail(error.into())
    }
}

impl From<Errno> for Bail {
    fn from(errno: Errno) -> Self {
        Self::Fail(errno.into())
    }
}

type Outcome<T> = Result<T, Bail>;

/// The state of the trapped thread that the file operations check.
impl Call {
    /// The umask of the trapped thread, from its `/proc/<tid>/status`. The supervisor applies it
    /// when it creates a file, because neither the supervisor's umask (0) nor the remote's umask
    /// is the program's.
    ///
    /// Fails when the supervisor can't read it, rather than creating the file with a mode that
    /// the program doesn't allow.
    pub(super) fn thread_umask(&self) -> super::CallResult<libc::mode_t> {
        let status = sys::task_status(self.notif.tid as libc::pid_t)
            .map_err(|error| CallError::Umask(Some(error)))?;

        status.umask.ok_or(CallError::Umask(None))
    }

    /// Fails with `EMFILE` when the trapped thread has no free descriptor below its
    /// `RLIMIT_NOFILE`.
    ///
    /// The kernel takes the program's descriptor before it opens the file, so an open that fails
    /// with `EMFILE` never creates or truncates the file. The supervisor opens the file before it
    /// injects the descriptor into the program, so an open that creates or truncates a remote
    /// file ([`proxied`]) or a local one ([`local`]) checks first. The check races with the
    /// program's other threads. When the supervisor can't tell, the open goes ahead.
    pub(super) fn ensure_free_descriptor(&self) -> io::Result<()> {
        let tid = self.notif.tid;
        // nix's `getrlimit` reads the supervisor's own limits, and rustix's `prlimit` always sets
        // new ones, so the syscall reads the thread's limits directly.
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `prlimit` only writes the current limits into `limits`.
        let read =
            unsafe { libc::prlimit(tid, libc::RLIMIT_NOFILE, std::ptr::null(), &mut limits) };
        if Errno::result(read).is_err() {
            return Ok(());
        }
        let limit = limits.rlim_cur;

        // On the supported kernels, the size of the directory is the number of open descriptors.
        // So when that number is below the limit, the supervisor doesn't need to list the
        // descriptors.
        let path = format!("/proc/{tid}/fd");
        let open = stat(path.as_str()).map_or(0, |fds| fds.st_size as u64);
        if open > 0 && open < limit {
            return Ok(());
        }

        // The number includes the descriptors at or above the limit, which the program may have
        // opened before it lowered the limit, so the supervisor counts the ones below it.
        let Ok(entries) = std::fs::read_dir(&path) else {
            return Ok(());
        };
        let open_below_limit = entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u64>().ok())
            .filter(|&fd| fd < limit)
            .count();
        if open_below_limit as u64 >= limit {
            return Err(io::Error::from(Errno::EMFILE));
        }

        Ok(())
    }
}

/// The handlers of the path syscalls.
impl Call {
    /// Handles a path syscall. The descriptor variants of path syscalls continue (see the module's
    /// docs).
    pub(super) async fn handle_path(&self) -> Response {
        let result = match self.decode() {
            Ok(Decoded::One { path, op }) => self.one_path(path, op).await,
            Ok(Decoded::Two { old, new, op }) => self.two_paths(old, new, op).await,
            Err(bail) => Err(bail),
        };

        match result {
            Ok(response) => response,
            Err(Bail::Continue) => Response::Continue,
            Err(Bail::Fail(error)) => Response::error(error),
        }
    }

    /// The fs filter of the trapped thread's process, see [`super::skip::Skipped::file_filter`].
    fn file_filter(&self) -> Rc<FileFilter> {
        self.state
            .skipped
            .file_filter(self, self.state.setup.file_filter())
    }

    /// Resolves a path argument (see [`Resolved`]).
    ///
    /// `dirfd` is the directory descriptor argument, [`None`] for a syscall without one, and
    /// `empty_path` says whether an empty path refers to `dirfd` itself (`AT_EMPTY_PATH`).
    ///
    /// A relative path is remote when `dirfd` is the dummy of a remote directory (see
    /// [`super::remote::Remote::lookup`]). The supervisor then resolves the path from the remote
    /// directory, unless the configuration keeps the write local (see [`Resolved::beneath`]). A
    /// path relative to the dummy of a file fails with `ENOTDIR`, as in the kernel. In a process
    /// that the configuration skips, the supervisor redirects only an empty path on a dummy.
    ///
    /// Callers must check [`Call::ensure_valid`] afterwards, because the memory and the descriptor
    /// table that this function looked at belong to the trapped thread only if the notification is
    /// still valid.
    async fn resolve_path(
        &self,
        dirfd: Option<RawFd>,
        raw: &CStr,
        access: Access,
        empty_path: bool,
    ) -> io::Result<Resolved> {
        let tid = self.notif.tid;
        let setup = self.state.setup;
        let raw = raw.to_bytes();

        // A skipped process reaches here only for an empty path on a dummy (see `Call::triage`),
        // but its memory may have changed since, and its other paths stay local.
        if !raw.is_empty() && self.state.skipped.is_skipped(self) {
            return Ok(Resolved::Kernel);
        }

        if !access.write
            && access.follow
            && let Some(resolv_conf) = &self.state.resolv_conf
            && self.leads_to_resolv_conf(dirfd, raw).await
            && let Some(mock) = resolv_conf.current().mock.clone()
        {
            return Ok(Resolved::Mock(mock));
        }

        if paths::is_resolv_conf(raw) {
            return Ok(Resolved::Kernel);
        }

        // Without the fs configuration, the supervisor redirects only `resolv.conf`.
        if !setup.fs_hooks_enabled() {
            return Ok(Resolved::Kernel);
        }

        if raw.starts_with(b"/") {
            // An operation that follows the magic link of a dummy reaches the remote file, not the
            // dummy's memfd. So an open opens the remote file again, with its own offset and access
            // mode, as in the kernel. The operation finds a directory and the paths beneath it from
            // the remote directory (see `Resolved::beneath`), and it finds a file by the path that
            // the file was opened with (see `Resolved::reopen`).
            if let Some(link) = paths::ProcFd::parse(raw)
                && (access.follow || !link.rest.is_empty())
                && let Some(dummy) = self.state.remote.lookup(link.task.unwrap_or(tid), link.fd)
            {
                return if dummy.is_dir() {
                    Resolved::beneath(
                        &self.file_filter(),
                        dummy,
                        link.rest,
                        access,
                        setup.prefetched_files(),
                    )
                } else if link.rest.is_empty() {
                    Resolved::reopen(&self.file_filter(), dummy.path(), access)
                } else {
                    Err(io::Error::from(Errno::ENOTDIR))
                };
            }
            return Resolved::classify(
                &self.file_filter(),
                setup.file_remapper(),
                raw,
                access,
                || (task_tgid(tid), tid),
                setup.prefetched_files(),
            );
        }

        // A path relative to the working directory is never remote. Like the `LD_PRELOAD` layer,
        // the supervisor fails it only when the fs configuration doesn't find it.
        let Some(dirfd) = dirfd.filter(|&dirfd| dirfd != libc::AT_FDCWD) else {
            let not_found = std::str::from_utf8(raw)
                .is_ok_and(|path| setup.file_filter().check_not_found(Path::new(path)));
            if !raw.is_empty() && not_found {
                return Err(io::Error::from(Errno::ENOENT));
            }
            return Ok(Resolved::Kernel);
        };

        // Without `AT_EMPTY_PATH`, the kernel fails with `ENOENT`.
        if raw.is_empty() && !empty_path {
            return Ok(Resolved::Kernel);
        }

        let Some(dummy) = self.state.remote.lookup(tid, dirfd) else {
            return Ok(Resolved::Kernel);
        };

        if raw.is_empty() {
            return Ok(Resolved::Dummy(dummy));
        }
        if !dummy.is_dir() {
            return Err(io::Error::from(Errno::ENOTDIR));
        }

        Resolved::beneath(
            &self.file_filter(),
            dummy,
            raw,
            access,
            setup.prefetched_files(),
        )
    }

    /// Whether an operation that follows symlinks on `raw`, relative to `dirfd` (see
    /// [`Self::resolve_path`]), reads the real `/etc/resolv.conf` (see the module's docs).
    ///
    /// The operation can reach the file through the path itself, or through another path to the
    /// file: the target of its symlink, or `resolv.conf` relative to a descriptor of `/etc` or to
    /// the working directory `/etc`.
    async fn leads_to_resolv_conf(&self, dirfd: Option<RawFd>, raw: &[u8]) -> bool {
        if paths::is_resolv_conf(raw) {
            return true;
        }
        // Every path syscall comes here, so the name rules out most paths without a `stat`. The
        // files that `/etc/resolv.conf` links to have similar names, like
        // `/run/systemd/resolve/stub-resolv.conf`.
        if !raw.ends_with(b"resolv.conf") {
            return false;
        }

        // The path as the trapped thread sees it.
        let tid = self.notif.tid;
        let path = if raw.starts_with(b"/") {
            paths::proc_self(raw, true, || (task_tgid(tid), tid)).unwrap_or_else(|| raw.to_vec())
        } else {
            let dir = match dirfd.filter(|&dirfd| dirfd != libc::AT_FDCWD) {
                Some(dirfd) => format!("/proc/{tid}/fd/{dirfd}/"),
                None => format!("/proc/{tid}/cwd/"),
            };
            [dir.as_bytes(), raw].concat()
        };

        // The path may lead anywhere, even to a filesystem that the program serves itself, so the
        // `stat`s run on the blocking pool (see `blocking`).
        let same_file = blocking(move || {
            let file = |path: &Path| {
                std::fs::metadata(path)
                    .ok()
                    .map(|metadata| (metadata.dev(), metadata.ino()))
            };
            let real = file(Path::new(RESOLV_CONF));
            Ok(real.is_some() && file(Path::new(OsStr::from_bytes(&path))) == real)
        });

        same_file.await.unwrap_or(false)
    }

    /// Executes an operation on one path when the path is remote, or when the supervisor must
    /// execute the operation locally.
    async fn one_path(&self, arg: PathArg, op: Op) -> Outcome<Response> {
        let dirfd = arg.dirfd.map(|index| self.arg(index) as RawFd);
        // The `fstat` variants, see the module's docs.
        let fstat = matches!(op, Op::Stat { .. } | Op::Statx { .. }) && op.empty_path();
        if fstat && self.arg(arg.path) == 0 {
            return Err(Bail::Continue);
        }

        let raw = self.read_path(self.arg(arg.path))?;
        if fstat && raw.is_empty() {
            return Err(Bail::Continue);
        }

        let tid = self.notif.tid;
        // `RESOLVE_BENEATH` and `RESOLVE_IN_ROOT` confine the resolution to `dirfd`, even for an
        // absolute path, so the configuration doesn't decide on the path. A relative path is local
        // (see the module's docs), so the kernel resolves the path from a local directory.
        //
        // The kernel fails right away for an empty path, for an absolute path with
        // `RESOLVE_BENEATH`, and for a relative path from the dummy of a file.
        //
        // The protocol can't confine the resolution to a remote directory, so an open from the
        // dummy of a remote directory fails with `EINVAL`, which the kernel returns for a flag
        // that it doesn't support. A process that the configuration skips is the exception (see
        // `Self::resolve_path`).
        if let Op::Open { how: Some(how), .. } = &op
            && how.resolve & (libc::RESOLVE_BENEATH | libc::RESOLVE_IN_ROOT) != 0
        {
            let raw = raw.as_bytes();
            let rejected_by_kernel = raw.is_empty()
                || (how.resolve & libc::RESOLVE_BENEATH != 0 && raw.starts_with(b"/"));
            let from_remote_dir = !rejected_by_kernel
                && dirfd
                    .filter(|&dirfd| dirfd != libc::AT_FDCWD)
                    .and_then(|dirfd| self.state.remote.lookup(tid, dirfd))
                    .is_some_and(|dummy| dummy.is_dir())
                && !self.state.skipped.is_skipped(self);
            // The descriptor table that `lookup` looked at belonged to the trapped thread only if
            // the notification is still valid.
            self.ensure_valid()?;
            return Err(if from_remote_dir {
                Errno::EINVAL.into()
            } else {
                Bail::Continue
            });
        }

        let resolved = self
            .resolve_path(dirfd, &raw, op.access(), op.empty_path())
            .await;
        // The memory that `Self::resolve_path` read belonged to the trapped thread only if the
        // notification is still valid.
        self.ensure_valid()?;

        let response = match resolved? {
            Resolved::Kernel => return Err(Bail::Continue),
            Resolved::Local(path) => {
                tracing::debug!(
                    tid,
                    nr = self.notif.nr,
                    path = %raw.to_string_lossy(),
                    mapped = ?path,
                    "executing a path syscall locally"
                );
                self.execute_locally(path, op).await?
            }
            // The supervisor can't inject an `O_PATH` descriptor (see `local`), and such a
            // descriptor reads nothing, so the program gets the real file's descriptor.
            Resolved::Mock(..) if matches!(op, Op::Open { flags, .. } if flags & libc::O_PATH != 0) =>
            {
                return Err(Bail::Continue);
            }
            // The mock stays open until the operation is done, even when `resolv.conf` changes
            // meanwhile.
            Resolved::Mock(mock) => {
                tracing::debug!(
                    tid,
                    nr = self.notif.nr,
                    path = %raw.to_string_lossy(),
                    "reading the mocked resolv.conf"
                );
                self.execute_locally(mock.path().clone(), op).await?
            }
            Resolved::Remote(path) => {
                tracing::debug!(
                    tid,
                    nr = self.notif.nr,
                    path = %raw.to_string_lossy(),
                    remote = ?path,
                    "redirecting a path syscall"
                );
                self.execute_remotely(path, op).await?
            }
            Resolved::Dummy(dummy) => {
                tracing::debug!(
                    tid,
                    nr = self.notif.nr,
                    ?dirfd,
                    remote = ?dummy,
                    "redirecting a descriptor syscall"
                );
                self.execute_on_dummy(&dummy, op).await?
            }
        };

        Ok(response)
    }

    /// Executes an operation on two paths (`rename` or `link`) when either path is remote, or when
    /// the supervisor must execute the operation locally (see [`Self::resolve_path`]).
    ///
    /// 1. When neither path is the supervisor's, the syscall continues in the kernel.
    /// 2. When both paths are remote, the supervisor executes `rename` remotely (see
    ///    [`paths::RemotePath::rename`]), and `link` fails with `EPERM`, because the protocol has
    ///    no request for it. The paths relative to directory dummies are remote too, so they can be
    ///    mixed with absolute remote paths.
    /// 3. A remote path mixed with a local path fails with `EXDEV`, as across mounts. Tools like
    ///    `mv` then copy the file instead.
    /// 4. The supervisor executes the operation on the local paths that the mapping changed, even
    ///    when the other path is a local path that the mapping didn't change, as the `LD_PRELOAD`
    ///    layer does (see [`Side::unchanged`]).
    async fn two_paths(
        &self,
        old_arg: PathArg,
        new_arg: PathArg,
        op: TwoPathOp,
    ) -> Outcome<Response> {
        let old_raw = self.read_path(self.arg(old_arg.path))?;
        let new_raw = self.read_path(self.arg(new_arg.path))?;
        let tid = self.notif.tid;

        // Both operations change the remote namespace, so they are writes. The module's docs say
        // how the `LD_PRELOAD` layer differs.
        let access = Access {
            write: true,
            follow: false,
            path_use: PathUse::Other,
            prefetchable: false,
        };
        let dirfd = |arg: PathArg| arg.dirfd.map(|index| self.arg(index) as RawFd);
        let link_empty_path =
            matches!(op, TwoPathOp::Link { flags } if flags & libc::AT_EMPTY_PATH != 0);

        let old = self
            .resolve_path(dirfd(old_arg), &old_raw, access, link_empty_path)
            .await;
        let new = self
            .resolve_path(dirfd(new_arg), &new_raw, access, false)
            .await;
        // The memory that `Self::resolve_path` read belonged to the trapped thread only if the
        // notification is still valid.
        self.ensure_valid()?;
        let (old, new) = (old?, new?);

        let is_remote =
            |resolved: &Resolved| matches!(resolved, Resolved::Remote(..) | Resolved::Dummy(..));
        let program_dirfd = |arg: PathArg| dirfd(arg).unwrap_or(libc::AT_FDCWD);

        let (old, new) = match (old, new) {
            (Resolved::Kernel, Resolved::Kernel) => return Err(Bail::Continue),
            (Resolved::Remote(old), Resolved::Remote(new)) => {
                tracing::debug!(
                    tid,
                    nr = self.notif.nr,
                    ?old,
                    ?new,
                    "redirecting a path syscall"
                );
                return match op {
                    TwoPathOp::Rename { flags } => {
                        Ok(Response::Return(old.rename(self, &new, flags).await?))
                    }
                    TwoPathOp::Link { .. } => Err(Errno::EPERM.into()),
                };
            }
            (old, new) if is_remote(&old) && is_remote(&new) => {
                return Err(Errno::EPERM.into());
            }
            (old, new) if is_remote(&old) || is_remote(&new) => {
                return Err(Errno::EXDEV.into());
            }
            (Resolved::Local(old), Resolved::Local(new)) => {
                (Side::absolute(old), Side::absolute(new))
            }
            (Resolved::Local(old), Resolved::Kernel) => {
                let new = Side::unchanged(self, program_dirfd(new_arg), new_raw).await?;
                (Side::absolute(old), new)
            }
            (Resolved::Kernel, Resolved::Local(new)) => {
                let old = Side::unchanged(self, program_dirfd(old_arg), old_raw).await?;
                (old, Side::absolute(new))
            }
            _ => return Err(Errno::EXDEV.into()),
        };

        tracing::debug!(
            tid,
            nr = self.notif.nr,
            old = ?old.path,
            old_dirfd = old.dirfd().as_raw_fd(),
            new = ?new.path,
            new_dirfd = new.dirfd().as_raw_fd(),
            "executing a path syscall locally"
        );

        Ok(op.execute(old, new).await)
    }
}
