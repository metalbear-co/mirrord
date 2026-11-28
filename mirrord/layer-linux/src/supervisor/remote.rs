//! Remote files: the dummy descriptors that stand for them.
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
    io::Write,
    os::fd::RawFd,
    path::{Path, PathBuf},
    time::Duration,
};

use mirrord_protocol::file::{CloseDirRequest, CloseFileRequest};
use nix::sys::inotify::{InitFlags, Inotify};

use self::{dir::DirState, registry::Registry};
use super::proxy::ProxyClient;

#[cfg(test)]
mod tests;

mod dir;
mod registry;

/// The prefix of the dummies' memfd names. `/proc/<pid>/fd/<n>` shows `/memfd:<name> (deleted)`.
pub const DUMMY_NAME_PREFIX: &str = "mirrord-remote-";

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

    /// The supervisor's own description of the memfd (see the module's docs).
    anchor: File,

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

/// The registry of dummies.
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
