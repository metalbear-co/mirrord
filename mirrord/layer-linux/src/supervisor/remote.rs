//! Remote files: the dummy descriptors and the emulation of their data syscalls.
//!
//! # Dummies
//!
//! When the program opens a remote file, [`super::files`] opens it in the intproxy
//! (`OpenFileRequest`, and `FdOpenDirRequest` for a directory), and hands it to
//! [`Remote::register`], which returns the descriptor to inject into the program. This descriptor
//! is a *dummy*: an empty memfd named [`DUMMY_NAME_PREFIX`]`<id>`. The supervisor opens the memfd
//! again through `/proc/self/fd` with the program's access mode and status flags (`O_APPEND`,
//! `O_NONBLOCK`), so that `F_GETFL` returns them without a trap. So the dummy is an open file
//! description of its own, which `dup`, `fork` and `exec` share like the description of a real
//! file. A directory gets a memfd too, which the kernel sees as a regular file.
//!
//! The supervisor keeps no copy of a dummy's description, only a separate description of the
//! memfd, the *anchor*, which doesn't delay the release. When the program releases the dummy (see
//! [Release detection]), the supervisor closes the remote file (`CloseFileRequest`,
//! `CloseDirRequest`).
//!
//! # Data syscalls
//!
//! The filter traps the data syscalls on every descriptor (see [`super::filter`]), and
//! [`Remote::classify`] picks those on dummies. The others continue in the kernel: right away
//! while no dummy exists, and otherwise once `readlink("/proc/<tid>/fd/<fd>")` shows that the
//! descriptor isn't a dummy. The link shows the memfd's name, and the registry looks up the id in
//! the name. The memfd's inode must also be the dummy's, because the program may have a memfd of
//! its own with the same name.
//!
//! [`Remote::emulate`] emulates these syscalls with the intproxy:
//!
//! - `read`, `readv`, `write`, `writev` and `lseek` at the remote cursor (`ReadFileRequest`,
//!   `WriteFileRequest`, `SeekFileRequest`), as the `LD_PRELOAD` layer does. So the descriptions
//!   that `fork` and `dup` share have one offset, as in POSIX. The syscalls that use the cursor of
//!   a dummy run one after another, as the kernel runs them with `f_pos_lock`.
//! - `pread64`, `pwrite64`, `preadv`, `pwritev`, `preadv2` and `pwritev2`
//!   (`ReadLimitedFileRequest`, `WriteLimitedFileRequest`), and at the cursor for the offset -1
//!   of `preadv2` and `pwritev2`. `file::RwArgs::decode` checks their `RWF_*` flags.
//! - `fstat`, and `newfstatat` and `statx` with `AT_EMPTY_PATH` and an empty or NULL path
//!   (`XstatRequest` by descriptor), and `fstatfs` (`XstatFsRequestV2`).
//! - `ftruncate`, `fchmod`, `fchown` and `futimens`, which is `utimensat` with a NULL path, or
//!   with `AT_EMPTY_PATH` and an empty path, and on x86-64, `futimesat` with a NULL path (the
//!   `Ftruncate`, `Fchmod`, `Fchown` and `Futimens` requests). A change of the mode, owner or times
//!   of a directory fails with `EPERM` when the agent can't change the metadata of a directory
//!   (see [`CallError::for_metadata_change`](super::CallError::for_metadata_change)). Limitation:
//!   these changes reach the remote file even in the fs mode `read`, which keeps the writes to
//!   remote paths local, as in the `LD_PRELOAD` layer. The kernel allows them on a descriptor that
//!   is open only for reading, and the dummy doesn't record whether the configuration keeps a
//!   write to its path local.
//! - `getdents64` and `getdents` on the dummies of directories (`ReadDirRequest`, after `.` and
//!   `..`, which the supervisor makes up). The `d_off` of an entry is the index of the next entry.
//!   `lseek` on these dummies, with `SEEK_SET` or `SEEK_CUR`, starts the stream again
//!   (`FdOpenDirRequest`) and skips to the offset, for `rewinddir` and `seekdir`.
//! - `sendfile`, `splice` and `copy_file_range` with a dummy on either side. The supervisor copies
//!   the data through its own copy of the program's local descriptor (`pidfd_getfd`), on the
//!   blocking pool for a local file (see [`super::blocking`]). A copy into a pipe reads only what
//!   fits into the pipe, and returns once the pipe is full and the copy has written something, as
//!   in the kernel (see `copy::Remote::copy_data`). The data of a pipe leaves the pipe only once
//!   the remote file has taken it, as in the kernel: the supervisor reads the data without
//!   consuming it (`tee`), and consumes it after the remote write. Limitation: the kernel holds
//!   the pipe's lock during the whole copy, but the supervisor can't hold it. So another reader of
//!   the pipe that reads meanwhile gets the copied data too, and the supervisor then consumes the
//!   data that follows it, so that data reaches neither of them. The supervisor warns when it sees
//!   that, unless the data that follows is the same.
//! - `mmap` of a dummy, private, or shared and read-only: the supervisor fills the mapped range of
//!   the memfd with the file's content through the anchor, and the syscall then continues. A
//!   shared mapping of a dummy that the program opened writable fails with `ENODEV`, even without
//!   `PROT_WRITE`, because `mprotect` could make the mapping writable without a trap, and its
//!   writes would never reach the remote file. An existing mapping doesn't see later changes,
//!   neither remote ones nor those of `write`. Limitation: the kernel maps whatever the descriptor
//!   refers to when the syscall continues. So when another thread replaces the dummy with another
//!   dummy (`dup2`) in between, the mapping shows the other dummy's memfd, which is empty unless
//!   that dummy was mapped before, and an access gets `SIGBUS`. The `LD_PRELOAD` layer maps an
//!   empty file for every remote descriptor.
//! - `fcntl(F_SETFL)`, which the supervisor executes on its own copy of the program's descriptor
//!   to learn whether the writes append (see [`Dummy::set_status`]).
//! - `fallocate` fails with `EOPNOTSUPP`, and the `f*xattr` syscalls fail with `ENOTSUP`.
//!
//! `fchownat`, `fchmodat2` and `faccessat2` with `AT_EMPTY_PATH` on dummies are path syscalls,
//! which [`super::files`] emulates through [`Remote::lookup`].
//!
//! The data syscalls enforce the access mode that the program asked for, with `EBADF` like the
//! kernel, because the remote file may be open for more, for example writable to create it with
//! `O_CREAT`. When the program opened the file with `O_APPEND`, the remote file appends every
//! write, so the writes need no other request. When `F_SETFL` puts a description into append mode
//! later, the supervisor moves the description's writes to the end of the file, with a seek to the
//! end before each write. The protocol has no request that does both together, so such a write
//! can land at the same offset as a write through another remote descriptor of the file, for
//! example of another open of the file, and overwrite it, where the kernel appends both. A
//! description that `F_SETFL` takes out of append mode, or a `pwritev2` with `RWF_NOAPPEND`, still
//! appends, because the protocol can't change how the remote file is open.
//!
//! The reads and writes consist of requests of at most [`CHUNK`] bytes. A write continues until it
//! has written everything, as on a local regular file. The exception is an appending write, which
//! stops after the first request, so that the write is short, as POSIX allows. Otherwise the
//! writes through other remote descriptors of the file could append between two requests and
//! split the written data, where the kernel appends it in one piece. A read continues until it has
//! the count or reaches the end of the file, but it stops after [`MAX_READ`] bytes, so a larger
//! read is short. Signals don't interrupt reads and writes: the supervisor holds the thread until
//! the syscall completes, and the thread gets its signals right after the reply (see
//! [`Call::handle_file`]). The supervisor writes the results into the program's memory when it
//! delivers the reply (see [`super::Reply`]), except for the data of the reads and the entries of
//! `getdents`. It writes those while it still holds the cursor or the directory stream, so that
//! the bytes or entries that a partly unmapped buffer doesn't take stay to be read again, as in
//! the kernel.
//!
//! An error of the intproxy becomes the errno that the intproxy reports. Every request has a
//! deadline ([`ProxyClient::request_in_time`]), after which the syscall fails with `EIO`.
//!
//! # Release detection
//!
//! Verified on Linux 7.0 (see the tests): inotify reports `IN_CLOSE_WRITE` or `IN_CLOSE_NOWRITE`
//! on the memfd's inode whenever an open file description of the memfd is released (`__fput`).
//! Inotify doesn't report the close of one of several descriptors that `dup` made, but it reports
//! the close or the exit of the last process that shares the description after `fork`, and the
//! unmapping of the last mapping after `close`. `O_PATH` descriptors never cause events, and they
//! don't count as opens.
//!
//! An event doesn't tell whose description it was, because the program may also open its dummy
//! again, for example from a skipped process through `/proc/self/fd/N`, and close it. So a *lease
//! probe* verifies every event: `F_SETLEASE(F_WRLCK)` on the anchor succeeds only if no other
//! description of the inode is open, for reading or writing, mappings included, and the
//! supervisor drops the lease right away. The anchor is opened again through `/proc/self/fd` like
//! the dummy, because the lease code doesn't count the description that `memfd_create` returns.
//! So coalesced events and the supervisor's own descriptors, like a dummy that it hasn't injected
//! yet, are harmless. So is an overflow of the event queue (`IN_Q_OVERFLOW`), after which the
//! supervisor probes every dummy. The kernel queues the event before the closing task drops its
//! access to the inode (`fsnotify_close` comes first in `__fput`), so a probe right after the
//! event can fail although the dummy is released. So the supervisor repeats a failed probe a few
//! times, from 1 ms to 1 s later. A lease break would send `SIGIO` to the owner of the lease,
//! and `SIGIO` would kill the supervisor. So the anchor's signal is `SIGURG`, which is ignored by
//! default.
//!
//! A dummy without a watch still works: the supervisor probes it every
//! [`UNWATCHED_PROBE_INTERVAL`] instead, and warns once. A dummy has no watch when the
//! `fs.inotify.max_user_watches` limit is reached, when the inotify instance couldn't be made, or
//! when the runtime can't wait for its events. Without leases (`fs.leases-enable = 0`), the
//! supervisor trusts the events as they are. So a dummy that the program opened again and closed
//! early closes the remote file early, and the supervisor can't recover from an overflow.
//!
//! # Untrapped syscalls on dummies
//!
//! The syscalls that the filter doesn't trap act on the empty memfd:
//!
//! - `close`, `dup*`, `fcntl` other than `F_SETFL`, record locks, OFD locks and `flock` only act
//!   locally, on the dummy's memfd. Each open of a remote file gets a memfd of its own, so the
//!   locks exclude each other only on the descriptors of one open, which `dup`, `fork` and `exec`
//!   share, and not across separate opens of the same file, like two workers that each open a
//!   lock file. They never exclude the processes outside the program, as on a network
//!   filesystem without locks.
//! - `fsync`, `fdatasync`, `syncfs`, `sync_file_range`, `fadvise64` and `readahead` succeed and do
//!   nothing, because the protocol has no request for them.
//! - `ioctl` fails with `ENOTTY` for most requests. `FIONREAD` reports 0, or the size of a filled
//!   mapping.
//! - `fchdir` fails with `ENOTDIR`, even for remote directories.
//! - `poll` and `select` report a dummy as always ready, and `epoll_ctl` fails with `EPERM`, as
//!   for regular files.
//! - `fexecve` and `execveat(AT_EMPTY_PATH)` execute the empty memfd, which fails with `ENOEXEC`.
//! - Kernel AIO (`io_submit`) reads the empty memfd. The filter denies io_uring.
//! - `F_ADD_SEALS` and `F_GET_SEALS` reveal that the dummy is a memfd, and a write seal breaks
//!   `mmap` of the dummy.
//! - An `mremap` that grows a mapping of a dummy shows zeros past the range that `mmap` filled.
//!   `mremap` has no descriptor argument, so the filter would have to trap every `mremap`, like
//!   the ones of `realloc` in glibc.
//! - `readlink("/proc/self/fd/N")` shows `/memfd:mirrord-remote-<id> (deleted)`, because it
//!   doesn't follow the link (see [`super::files`]).

use std::{
    cell::{Cell, RefCell},
    ffi::CStr,
    fmt::Display,
    fs::File,
    io::{self, Write},
    os::fd::{OwnedFd, RawFd},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use mirrord_intproxy_protocol::IsLayerRequestWithResponse;
use mirrord_protocol::{
    RemoteResult,
    file::{
        CloseDirRequest, CloseFileRequest, FchmodRequest, FchownRequest, FtruncateRequest,
        FutimensRequest, XstatFsRequestV2,
    },
};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::inotify::{InitFlags, Inotify},
};

use self::{dir::DirState, registry::Registry};
use super::{
    Call, CallError, CallResult, Reply,
    convert::{check_timespec, to_protocol_times, to_statfs},
    filter::SYS_FCHMODAT2,
    notify::Response,
    proxy::{FileTarget, ProxyClient},
};
use crate::sys;

#[cfg(test)]
mod tests;

mod copy;
mod dir;
mod file;
mod registry;

/// The prefix of the dummies' memfd names. `/proc/<pid>/fd/<n>` shows `/memfd:<name> (deleted)`.
pub const DUMMY_NAME_PREFIX: &str = "mirrord-remote-";

/// The maximum number of bytes that a single remote read or write request carries.
pub const CHUNK: usize = 1024 * 1024;

/// The maximum number of bytes that a single emulated read returns, so that a huge `count` doesn't
/// exhaust the supervisor's memory. A larger read is short.
pub const MAX_READ: usize = 16 * CHUNK;

/// How often the supervisor probes the dummies without an inotify watch (see the module's docs).
pub const UNWATCHED_PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// A remote file that the supervisor opened. Dropping it closes the file.
///
/// The handler that opens the file owns it, until it moves the file of a dummy into
/// [`Remote::register`]. So the file is also closed when the handler is dropped while it waits for
/// a later request, because the thread was killed (see [`Call::handle_file`]).
pub struct OwnedRemoteFile {
    proxy: ProxyClient,

    /// The remote descriptor from `OpenFileResponse`.
    pub fd: u64,
}

impl OwnedRemoteFile {
    /// Takes the ownership of the remote file `fd`, which `proxy` opened.
    pub fn new(proxy: ProxyClient, fd: u64) -> Self {
        Self { proxy, fd }
    }
}

impl Drop for OwnedRemoteFile {
    fn drop(&mut self) {
        self.proxy.notify(CloseFileRequest { fd: self.fd });
    }
}

/// A remote directory stream that the supervisor opened with `FdOpenDirRequest`. Dropping it
/// closes the stream.
pub struct RemoteDir {
    proxy: ProxyClient,

    /// The remote stream from `OpenDirResponse`.
    pub fd: u64,
}

impl RemoteDir {
    /// Takes the ownership of the remote directory stream `fd`, which `proxy` opened.
    pub fn new(proxy: ProxyClient, fd: u64) -> Self {
        Self { proxy, fd }
    }
}

impl Drop for RemoteDir {
    fn drop(&mut self) {
        self.proxy.notify(CloseDirRequest { remote_fd: self.fd });
    }
}

/// The id of a dummy, which the name of its memfd holds (see [`DUMMY_NAME_PREFIX`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct DummyId(u64);

/// A registered dummy.
///
/// The dummy owns its remote file and directory stream, which are closed when the last reference
/// to the dummy is dropped. That is the registry's reference, or the reference of an operation
/// that still runs when the dummy is released, like an emulated syscall, or a path syscall
/// relative to the dummy of a remote directory (see [`Remote::lookup`]).
pub struct Dummy {
    /// The remote file that the dummy stands for.
    file: OwnedRemoteFile,

    /// The remote path that the file was opened with, for the requests that take no descriptor.
    path: PathBuf,

    id: DummyId,

    /// The device of the memfd, which tells the dummy from a look-alike together with
    /// [`Self::ino`].
    dev: u64,

    /// The inode of the memfd.
    ino: u64,

    /// The program's open flags. They hold the access mode of the program's description, which
    /// may differ from the remote file's, and `O_APPEND`, which the remote file has too.
    flags: i32,

    /// Whether the program's description is in append mode, which `fcntl(F_SETFL)` changes (see
    /// [`Dummy::set_status`]).
    appending: Cell<bool>,

    /// The supervisor's own description of the memfd (see the module's docs).
    anchor: File,

    /// The lock that makes the syscalls that use the remote cursor run one after another, like
    /// the kernel's `f_pos_lock`.
    cursor: tokio::sync::Mutex<()>,

    /// The state of the remote directory stream, for the dummy of a directory.
    dir: Option<tokio::sync::Mutex<DirState>>,
}

impl Dummy {
    /// The remote descriptor of the file that the dummy stands for.
    pub fn remote_fd(&self) -> u64 {
        self.file.fd
    }

    /// The remote path that the file was opened with.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the dummy stands for a remote directory.
    pub fn is_dir(&self) -> bool {
        self.dir.is_some()
    }

    fn readable(&self) -> bool {
        matches!(self.flags & libc::O_ACCMODE, libc::O_RDONLY | libc::O_RDWR)
    }

    fn writable(&self) -> bool {
        matches!(self.flags & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR)
    }

    /// Whether the program's description is in append mode now.
    fn appends(&self) -> bool {
        self.appending.get()
    }

    /// Whether the remote file appends every write itself, because the program opened it with
    /// `O_APPEND`.
    fn remote_appends(&self) -> bool {
        self.flags & libc::O_APPEND != 0
    }
}

impl std::fmt::Debug for Dummy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dummy")
            .field("id", &self.id)
            .field("remote_fd", &self.file.fd)
            .field("path", &self.path)
            .field("is_dir", &self.is_dir())
            .finish()
    }
}

/// How [`Call::triage`] proceeds with a trapped syscall (see [`Remote::classify`]).
pub enum Classified {
    /// The syscall isn't a data syscall, for example a path syscall with a path, so another
    /// handler takes it.
    Other,

    /// A data syscall on local descriptors, which continues in the kernel.
    Continue,

    /// A data syscall on a dummy, which the supervisor [emulates](Remote::emulate).
    Dummy(DummyOp),
}

/// The dummies that a data syscall operates on.
pub enum DummyOp {
    /// A syscall on one descriptor.
    One(Rc<Dummy>),

    /// A copy (`sendfile`, `splice` or `copy_file_range`). At least one side is a dummy.
    Copy {
        /// The dummy that the copy reads from, [`None`] for a local descriptor.
        src: Option<Rc<Dummy>>,

        /// The dummy that the copy writes to, [`None`] for a local descriptor.
        dst: Option<Rc<Dummy>>,
    },
}

/// The registry of dummies, and the emulation of their data syscalls.
pub struct Remote {
    proxy: ProxyClient,

    /// The inotify instance that watches the dummies for their release, see the module's docs.
    /// [`None`] when it couldn't be created, and every dummy is then probed periodically.
    inotify: Option<Inotify>,

    /// The id of the next dummy, which its memfd's name holds.
    next_id: Cell<DummyId>,

    registry: RefCell<Registry>,

    /// Whether the supervisor warned that a dummy has no inotify watch.
    warned_unwatched: Cell<bool>,

    /// Whether the supervisor warned that the lease probes aren't available.
    warned_no_leases: Cell<bool>,
}

impl Remote {
    pub fn new(proxy: ProxyClient) -> Self {
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
            .inspect_err(|error| {
                tracing::warn!(
                    %error,
                    "no inotify instance, so released remote files are detected by polling"
                );
            })
            .ok();

        Self {
            proxy,
            inotify,
            next_id: Cell::new(DummyId(1)),
            registry: RefCell::default(),
            warned_unwatched: Cell::new(false),
            warned_no_leases: Cell::new(false),
        }
    }

    /// Classifies a trapped syscall: [`Classified::Dummy`] if it's a data syscall on a dummy.
    ///
    /// Some path syscalls may operate on a descriptor: `newfstatat` and `statx` with
    /// `AT_EMPTY_PATH` and an empty or NULL path, and `utimensat` with a NULL path, or with
    /// `AT_EMPTY_PATH` and an empty path. glibc's `fstat`, for example, is
    /// `newfstatat(fd, "", AT_EMPTY_PATH)`. These syscalls are [`Classified::Dummy`] when they
    /// operate on a dummy, and they continue when they operate on another descriptor. With a path,
    /// or while there are no dummies, they are [`Classified::Other`]. On x86-64, `futimesat` with a
    /// NULL path is [`Classified::Dummy`] on a dummy too, and [`Classified::Other`] otherwise.
    pub fn classify(&self, call: &Call) -> Classified {
        let nr = call.notif.nr;
        // The index of the flags argument of the path syscalls that may operate on the descriptor
        // in their first argument, with the path in their second argument.
        let flags_arg = match nr {
            libc::SYS_newfstatat | libc::SYS_utimensat => Some(3),
            libc::SYS_statx => Some(2),
            _ => None,
        };

        if let Some(flags_arg) = flags_arg {
            if !self.has_dummies() || !call.has_empty_path(flags_arg) {
                return Classified::Other;
            }
            return match self.lookup(call.notif.tid, call.arg(0) as RawFd) {
                Some(dummy) => Classified::Dummy(DummyOp::One(dummy)),
                None => Classified::Continue,
            };
        }

        // `futimesat` with a NULL path operates on its descriptor too. On another descriptor, the
        // path syscall's handler leaves it to the kernel.
        #[cfg(target_arch = "x86_64")]
        if nr == libc::SYS_futimesat
            && call.arg(1) == 0
            && self.has_dummies()
            && let Some(dummy) = self.lookup(call.notif.tid, call.arg(0) as RawFd)
        {
            return Classified::Dummy(DummyOp::One(dummy));
        }

        let fd_arg = match nr {
            libc::SYS_read
            | libc::SYS_write
            | libc::SYS_readv
            | libc::SYS_writev
            | libc::SYS_pread64
            | libc::SYS_pwrite64
            | libc::SYS_preadv
            | libc::SYS_pwritev
            | libc::SYS_preadv2
            | libc::SYS_pwritev2
            | libc::SYS_lseek
            | libc::SYS_fstat
            | libc::SYS_fstatfs
            | libc::SYS_ftruncate
            | libc::SYS_fchmod
            | libc::SYS_fchown
            | libc::SYS_fallocate
            | libc::SYS_fgetxattr
            | libc::SYS_fsetxattr
            | libc::SYS_flistxattr
            | libc::SYS_fremovexattr
            | libc::SYS_getdents64 => 0,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_getdents => 0,
            libc::SYS_fcntl if call.arg(1) as i32 == libc::F_SETFL => 0,
            libc::SYS_mmap => {
                if call.arg(3) as i32 & libc::MAP_ANONYMOUS != 0 {
                    return Classified::Continue;
                }
                4
            }
            // (source, destination)
            libc::SYS_sendfile | libc::SYS_splice | libc::SYS_copy_file_range => {
                let (src, dst) = if nr == libc::SYS_sendfile {
                    (1, 0)
                } else {
                    (0, 2)
                };
                let tid = call.notif.tid;
                let src = self.lookup(tid, call.arg(src) as RawFd);
                let dst = self.lookup(tid, call.arg(dst) as RawFd);
                return if src.is_none() && dst.is_none() {
                    Classified::Continue
                } else {
                    Classified::Dummy(DummyOp::Copy { src, dst })
                };
            }
            _ => return Classified::Other,
        };

        match self.lookup(call.notif.tid, call.arg(fd_arg) as RawFd) {
            Some(dummy) => Classified::Dummy(DummyOp::One(dummy)),
            None => Classified::Continue,
        }
    }

    /// Whether a path syscall operates on a dummy with `AT_EMPTY_PATH` and an empty path. These
    /// syscalls are `faccessat2`, `fchmodat2` and `fchownat`, which [`super::files`] emulates
    /// through [`Self::lookup`]. The other descriptor variants of path syscalls are
    /// [classified](Self::classify) like data syscalls.
    ///
    /// The result is only a hint for [`Call::triage`], because the handler reads the path again.
    pub fn is_empty_path_on_dummy(&self, call: &Call) -> bool {
        let flags_arg = match call.notif.nr {
            libc::SYS_faccessat2 | SYS_FCHMODAT2 => 3,
            libc::SYS_fchownat => 4,
            _ => return false,
        };

        self.has_dummies()
            && call.has_empty_path(flags_arg)
            && self.lookup(call.notif.tid, call.arg(0) as RawFd).is_some()
    }

    /// Emulates a data syscall on a dummy. The reply holds the results to write into the program's
    /// memory (see [`Reply`]).
    pub async fn emulate(&self, call: &Call, op: DummyOp) -> Reply {
        let result = match op {
            DummyOp::One(dummy) => self.emulate_one(call, &dummy).await,
            DummyOp::Copy { src, dst } => self.copy(call, src, dst).await,
        };

        match result {
            Ok(reply) => reply,
            Err(error) => Response::error(error).into(),
        }
    }

    /// Sends a request on the remote file of a dummy, see [`ProxyClient::file_request`].
    async fn request<R, T>(&self, request: R) -> CallResult<T>
    where
        R: IsLayerRequestWithResponse<Response = RemoteResult<T>> + std::fmt::Debug,
    {
        self.proxy
            .file_request(request, FileTarget::Descriptor)
            .await
    }

    /// Emulates a syscall on one dummy, see [`Self::emulate`]. Fails with the errno of the
    /// syscall, which [`Self::emulate`] replies.
    async fn emulate_one(&self, call: &Call, dummy: &Rc<Dummy>) -> CallResult<Reply> {
        let arg = |i| call.arg(i);
        let fd = dummy.file.fd;
        let futimens = async |times| -> CallResult<Reply> {
            self.request(FutimensRequest {
                fd,
                times: to_protocol_times(times),
            })
            .await
            .map_err(CallError::for_metadata_change)?;
            Ok(Response::Return(0).into())
        };

        let reply = match call.notif.nr {
            libc::SYS_read
            | libc::SYS_pread64
            | libc::SYS_readv
            | libc::SYS_preadv
            | libc::SYS_preadv2 => {
                let args = file::RwArgs::decode(call)?;
                self.read(call, dummy, args.offset, args.segments).await?
            }
            libc::SYS_write
            | libc::SYS_pwrite64
            | libc::SYS_writev
            | libc::SYS_pwritev
            | libc::SYS_pwritev2 => {
                let args = file::RwArgs::decode(call)?;
                self.write(call, dummy, args).await?
            }
            libc::SYS_lseek => {
                Response::Return(self.lseek(dummy, arg(1) as i64, arg(2) as i32).await?).into()
            }
            libc::SYS_fstat => self.stat(dummy, arg(1), None).await?,
            libc::SYS_newfstatat => self.stat(dummy, arg(2), None).await?,
            libc::SYS_statx => self.stat(dummy, arg(4), Some(arg(3) as u32)).await?,
            libc::SYS_fstatfs => {
                let statfs = self.request(XstatFsRequestV2 { fd }).await?;
                Reply {
                    response: Response::Return(0),
                    writes: vec![(arg(1), sys::as_bytes(&to_statfs(&statfs.metadata)).to_vec())],
                }
            }
            libc::SYS_ftruncate => {
                let length = arg(1) as i64;
                if length < 0 || dummy.dir.is_some() || !dummy.writable() {
                    return Err(Errno::EINVAL.into());
                }
                self.request(FtruncateRequest { fd, length }).await?;
                Response::Return(0).into()
            }
            libc::SYS_fchmod => {
                let mode = arg(1) as u32 & 0o7777;
                self.request(FchmodRequest { fd, mode })
                    .await
                    .map_err(CallError::for_metadata_change)?;
                Response::Return(0).into()
            }
            libc::SYS_fchown => {
                self.request(FchownRequest {
                    fd,
                    owner: arg(1) as u32,
                    group: arg(2) as u32,
                })
                .await
                .map_err(CallError::for_metadata_change)?;
                Response::Return(0).into()
            }
            libc::SYS_utimensat => {
                let times = if arg(2) == 0 {
                    None
                } else {
                    let times: [libc::timespec; 2] = call.mem.read_value(arg(2))?;
                    call.ensure_valid()?;
                    times.iter().try_for_each(check_timespec)?;
                    Some(times)
                };
                futimens(times).await?
            }
            #[cfg(target_arch = "x86_64")]
            libc::SYS_futimesat => {
                let times = if arg(2) == 0 {
                    None
                } else {
                    let [atime, mtime]: [libc::timeval; 2] = call.mem.read_value(arg(2))?;
                    call.ensure_valid()?;
                    Some([
                        super::convert::timeval_to_timespec(atime)?,
                        super::convert::timeval_to_timespec(mtime)?,
                    ])
                };
                futimens(times).await?
            }
            libc::SYS_getdents64 => {
                self.getdents(call, dummy, arg(1), arg(2) as u32 as usize, false)
                    .await?
            }
            #[cfg(target_arch = "x86_64")]
            libc::SYS_getdents => {
                self.getdents(call, dummy, arg(1), arg(2) as u32 as usize, true)
                    .await?
            }
            libc::SYS_mmap => self.mmap(call, dummy).await?,
            libc::SYS_fcntl => dummy.set_status(call).into(),
            libc::SYS_fallocate => return Err(Errno::EOPNOTSUPP.into()),
            libc::SYS_fgetxattr
            | libc::SYS_fsetxattr
            | libc::SYS_flistxattr
            | libc::SYS_fremovexattr => {
                return Err(Errno::ENOTSUP.into());
            }
            nr => {
                tracing::error!(nr, "unexpected data syscall on a dummy");
                return Err(Errno::ENOSYS.into());
            }
        };

        Ok(reply)
    }
}

impl Dummy {
    /// `fcntl(F_SETFL)` on the dummy. The supervisor executes it on a copy of the program's
    /// descriptor, so that it learns the new status flags of the description, and with them
    /// whether the writes append (see [`Self::appends`]).
    ///
    /// The remote file keeps the `O_APPEND` that the program opened it with (see the module's
    /// docs).
    fn set_status(&self, call: &Call) -> Response {
        let flags = call.arg(2) as libc::c_int;
        let set = |fd: &OwnedFd| {
            fcntl(fd, FcntlArg::F_SETFL(OFlag::from_bits_retain(flags)))?;
            fcntl(fd, FcntlArg::F_GETFL)
        };

        match call.take_fd(call.arg(0) as RawFd) {
            Ok(fd) => match set(&fd) {
                Ok(status) => {
                    let appending = status & libc::O_APPEND != 0;
                    self.appending.set(appending);
                    Response::Return(0)
                }
                Err(error) => Response::error(io::Error::from(error)),
            },
            // The kernel then executes the call, and the dummy takes the `O_APPEND` that the
            // program asks for, which is the result unless the kernel rejects another flag.
            Err(error) => {
                tracing::debug!(%error, "failed to take a dummy for `F_SETFL`");
                let appending = flags & libc::O_APPEND != 0;
                self.appending.set(appending);
                Response::Continue
            }
        }
    }
}

impl Call {
    /// Whether the path in the second argument makes an `*at` syscall operate on the descriptor
    /// in its first argument, with the flags in the argument at the index `flags_arg`.
    fn has_empty_path(&self, flags_arg: usize) -> bool {
        let nr = self.notif.nr;
        let flags = self.arg(flags_arg) as i32;
        let addr = self.arg(1);
        if addr == 0 {
            // `futimens`, and `statx` and `newfstatat` with `AT_EMPTY_PATH` since Linux 6.11.
            return nr == libc::SYS_utimensat
                || (matches!(nr, libc::SYS_statx | libc::SYS_newfstatat)
                    && flags & libc::AT_EMPTY_PATH != 0);
        }

        flags & libc::AT_EMPTY_PATH != 0 && matches!(self.mem.read_value::<u8>(addr), Ok(0))
    }
}

/// A `/proc/<pid>/fd/<fd>` path, formatted without allocating.
struct ProcFdPath([u8; 48]);

impl ProcFdPath {
    /// The path of the descriptor `fd` of `pid`, which is a pid or `self`.
    fn new(pid: impl Display, fd: RawFd) -> Self {
        let mut buf = [0; 48];
        // The longest path, `/proc/-2147483648/fd/-2147483648` and the NUL, fits in the buffer.
        write!(buf.as_mut_slice(), "/proc/{pid}/fd/{fd}\0").expect("the path fits");

        Self(buf)
    }

    fn as_cstr(&self) -> &CStr {
        // `new` wrote the NUL.
        CStr::from_bytes_until_nul(&self.0).expect("the path ends with a NUL")
    }
}
