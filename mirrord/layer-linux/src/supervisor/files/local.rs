//! The local operations that the supervisor executes for the program.
//!
//! The supervisor executes an operation locally on a local path that `feature.fs.mapping` changed,
//! on a copy that `feature.fs.prefetch` made (see [`super::paths::Resolved::classify`]), and on
//! the local path of a write that is relative to a remote directory and that the configuration
//! keeps local (see [`super::paths::Resolved::beneath`]). The operations run on the blocking pool,
//! because they may block (see [`crate::supervisor::blocking`]).
//!
//! Like every file syscall, a local operation holds the thread until it completes (see
//! [`Call::handle_file`]), but it has no deadline. So the open of a FIFO without a peer holds the
//! thread until the thread is killed, where without mirrord a signal would interrupt the open. An
//! open of a FIFO waits for an open of the FIFO's other side. It waits on a thread of its own
//! rather than on the blocking pool, so that such opens never take the pool's threads from the
//! opens of their peers (see [`crate::supervisor::blocking`]). When the thread is killed, the
//! supervisor ends the open that still waits, so that the open neither holds a thread nor becomes
//! the peer of a later open of the FIFO (see [`FifoUnblocker`]).
//!
//! The operations run with the supervisor's mount namespace, root directory and credentials. These
//! are the program's unless the program changed its own, for example with `unshare`, `chroot` or
//! `setuid`. The supervisor can't switch to the program's: entering another mount namespace needs
//! `CAP_SYS_ADMIN`, and a path under `/proc/<pid>/root` would resolve an absolute symlink in the
//! supervisor's root, except with `openat2` and `RESOLVE_IN_ROOT`.

use std::{
    ffi::{CStr, CString, OsStr},
    io, mem,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd, RawFd},
        unix::ffi::{OsStrExt, OsStringExt},
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    fcntl::{AT_FDCWD, AtFlags, OFlag, OpenHow, ResolveFlag, openat2},
    sys::{
        stat::{Mode, fstatat, mkdirat},
        statfs::statfs,
    },
    unistd::{Gid, Uid, fchownat, linkat, symlinkat, truncate},
};
use tokio::sync::oneshot;

use super::decode::{Op, TwoPathOp, XATTR_SIZE_MAX, opens_for_create};
use crate::supervisor::{Call, CallResult, blocking, filter::SYS_FCHMODAT2, notify::Response};

/// Runs a call on the blocking pool, and returns its result.
async fn local_syscall<T, E>(f: impl FnOnce() -> Result<T, E> + Send + 'static) -> Response
where
    T: Into<i64> + Send + 'static,
    io::Error: From<E>,
{
    Response::from_result(blocking(move || Ok(f()?)).await)
}

/// The local operations that the supervisor executes for the program.
impl Call {
    /// Runs a call that returns a `T` on the blocking pool, and writes the `T` to the program's
    /// `buf`. `T` is a struct that the kernel defines, like `struct stat`.
    async fn local_out<T, E>(
        &self,
        buf: u64,
        f: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> CallResult<Response>
    where
        T: Copy + Send + 'static,
        io::Error: From<E>,
    {
        let value = blocking(move || Ok(f()?)).await?;

        self.ensure_valid()?;
        self.mem.write_value(buf, &value)?;

        Ok(Response::Return(0))
    }

    /// Runs a call that fills a buffer of `len` bytes on the blocking pool, and writes the filled
    /// part to the program's `buf`. The call returns the length that it filled. With `len` 0, the
    /// call fills nothing, and returns the length that it would fill.
    async fn local_bytes(
        &self,
        buf: u64,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> rustix::io::Result<usize> + Send + 'static,
    ) -> CallResult<Response> {
        let (data, returned) = blocking(move || {
            let mut data = vec![0u8; len];
            let returned = f(&mut data)?;
            data.truncate(returned);
            Ok((data, returned))
        })
        .await?;

        if len > 0 {
            self.ensure_valid()?;
            self.mem.write(buf, &data)?;
        }

        Ok(Response::Return(returned as i64))
    }

    /// Executes the operation on a local path (see the module's docs).
    pub(super) async fn execute_locally(&self, path: CString, op: Op) -> CallResult<Response> {
        let response = match op {
            Op::Open { flags, mode, how } => self.open_locally(path, flags, mode, how).await?,
            Op::Stat { flags, buf } => {
                self.local_out(buf, move || {
                    fstatat(AT_FDCWD, path.as_c_str(), AtFlags::from_bits_retain(flags))
                })
                .await?
            }
            Op::Statx { flags, mask, buf } => {
                self.local_out(buf, move || {
                    rustix::fs::statx(
                        rustix::fs::CWD,
                        path.as_c_str(),
                        rustix::fs::AtFlags::from_bits_retain(flags as u32),
                        rustix::fs::StatxFlags::from_bits_retain(mask),
                    )
                })
                .await?
            }
            Op::Statfs { buf } => {
                // nix's `Statfs` is the program's `struct statfs`, which it wraps transparently.
                self.local_out(buf, move || statfs(path.as_c_str())).await?
            }
            // The program's flags must reach `faccessat2` as they are: libc's `faccessat` emulates
            // some flags, and rustix's `accessat` refuses `AT_EMPTY_PATH`, which the kernel
            // accepts.
            Op::Access { mode, flags } => {
                local_syscall(move || {
                    // SAFETY: `path` is a NUL-terminated string that outlives the call.
                    Errno::result(unsafe {
                        libc::syscall(
                            libc::SYS_faccessat2,
                            libc::AT_FDCWD,
                            path.as_ptr(),
                            mode,
                            flags,
                        )
                    })
                })
                .await
            }
            Op::Readlink { buf, size } => {
                let target =
                    blocking(move || std::fs::read_link(OsStr::from_bytes(path.as_bytes())));
                let mut target = target.await?.into_os_string().into_vec();
                target.truncate(size);

                self.ensure_valid()?;
                self.mem.write(buf, &target)?;
                Response::Return(target.len() as i64)
            }
            Op::Mkdir { mode } => {
                let mode = Mode::from_bits_retain(mode & !self.thread_umask()?);
                local_syscall(move || mkdirat(AT_FDCWD, path.as_c_str(), mode).map(|()| 0)).await
            }
            // The kernel must see the program's flags, including the invalid ones.
            Op::Unlink { flags } => {
                local_syscall(move || {
                    let flags = rustix::fs::AtFlags::from_bits_retain(flags as u32);
                    rustix::fs::unlinkat(rustix::fs::CWD, path.as_c_str(), flags).map(|()| 0)
                })
                .await
            }
            Op::Truncate { len } => {
                local_syscall(move || truncate(path.as_c_str(), len).map(|()| 0)).await
            }
            // rustix's `chmodat` calls `fchmodat`, which has no flags, so it refuses the
            // `AT_SYMLINK_NOFOLLOW` that `fchmodat2` honors on files other than symlinks.
            Op::Chmod { mode, flags } => {
                local_syscall(move || {
                    // SAFETY: `path` is a NUL-terminated string that outlives the call.
                    Errno::result(unsafe {
                        libc::syscall(SYS_FCHMODAT2, libc::AT_FDCWD, path.as_ptr(), mode, flags)
                    })
                })
                .await
            }
            Op::Chown { uid, gid, flags } => {
                local_syscall(move || {
                    fchownat(
                        AT_FDCWD,
                        path.as_c_str(),
                        Some(Uid::from_raw(uid)),
                        Some(Gid::from_raw(gid)),
                        AtFlags::from_bits_retain(flags),
                    )
                    .map(|()| 0)
                })
                .await
            }
            // Without times, both times are `UTIME_NOW`, which the kernel treats as NULL times. The
            // kernel must see the program's flags, including the invalid ones.
            Op::Utimens { times, flags } => {
                let now = rustix::fs::Timespec {
                    tv_sec: 0,
                    tv_nsec: rustix::fs::UTIME_NOW,
                };
                let [last_access, last_modification] = times.map_or([now; 2], |times| {
                    times.map(|time| rustix::fs::Timespec {
                        tv_sec: time.tv_sec,
                        tv_nsec: time.tv_nsec,
                    })
                });
                let times = rustix::fs::Timestamps {
                    last_access,
                    last_modification,
                };
                local_syscall(move || {
                    let flags = rustix::fs::AtFlags::from_bits_retain(flags as u32);
                    rustix::fs::utimensat(rustix::fs::CWD, path.as_c_str(), &times, flags)
                        .map(|()| 0)
                })
                .await
            }
            Op::Symlink { target } => {
                local_syscall(move || {
                    symlinkat(target.as_c_str(), AT_FDCWD, path.as_c_str()).map(|()| 0)
                })
                .await
            }
            // An empty buffer asks for the length, which rustix's `*_query` functions return.
            Op::GetXattr {
                name,
                buf,
                size,
                nofollow,
            } => {
                // The kernel never returns a value longer than `XATTR_SIZE_MAX`.
                self.local_bytes(buf, size.min(XATTR_SIZE_MAX), move |value| {
                    let (path, name) = (path.as_c_str(), name.as_c_str());
                    match (nofollow, value.is_empty()) {
                        (false, true) => rustix::fs::getxattr_query(path, name),
                        (false, false) => rustix::fs::getxattr(path, name, value),
                        (true, true) => rustix::fs::lgetxattr_query(path, name),
                        (true, false) => rustix::fs::lgetxattr(path, name, value),
                    }
                })
                .await?
            }
            Op::ListXattr {
                buf,
                size,
                nofollow,
            } => {
                // The kernel never returns a longer list than `XATTR_LIST_MAX`, the same 64 KiB as
                // `XATTR_SIZE_MAX`.
                self.local_bytes(buf, size.min(XATTR_SIZE_MAX), move |names| {
                    let path = path.as_c_str();
                    match (nofollow, names.is_empty()) {
                        (false, true) => rustix::fs::listxattr_query(path),
                        (false, false) => rustix::fs::listxattr(path, names),
                        (true, true) => rustix::fs::llistxattr_query(path),
                        (true, false) => rustix::fs::llistxattr(path, names),
                    }
                })
                .await?
            }
            Op::SetXattr {
                name,
                value,
                flags,
                nofollow,
            } => {
                local_syscall(move || {
                    let (path, name) = (path.as_c_str(), name.as_c_str());
                    let flags = rustix::fs::XattrFlags::from_bits_retain(flags as u32);
                    let set = if nofollow {
                        rustix::fs::lsetxattr(path, name, &value, flags)
                    } else {
                        rustix::fs::setxattr(path, name, &value, flags)
                    };
                    set.map(|()| 0)
                })
                .await
            }
            Op::RemoveXattr { name, nofollow } => {
                local_syscall(move || {
                    let (path, name) = (path.as_c_str(), name.as_c_str());
                    let removed = if nofollow {
                        rustix::fs::lremovexattr(path, name)
                    } else {
                        rustix::fs::removexattr(path, name)
                    };
                    removed.map(|()| 0)
                })
                .await
            }
        };

        Ok(response)
    }

    /// Opens the file for the program, with the program's umask.
    ///
    /// The open runs on the blocking pool, or on a thread of its own for a FIFO (see the module's
    /// docs). When the program's thread is killed meanwhile, the thread that runs the open closes
    /// the descriptor once the open returns.
    ///
    /// An open that creates or truncates the file first checks that the program has a free
    /// descriptor (see [`Call::ensure_free_descriptor`]).
    async fn open_locally(
        &self,
        path: CString,
        flags: i32,
        mode: libc::mode_t,
        how: Option<libc::open_how>,
    ) -> CallResult<Response> {
        // `SECCOMP_IOCTL_NOTIF_ADDFD` can't inject an `O_PATH` descriptor, because it takes the
        // supervisor's descriptor with `fget`, which skips `O_PATH` descriptors. So the open fails
        // like the `O_PATH` open of a remote path (see `super::proxied`).
        if flags & libc::O_PATH != 0 {
            return Err(Errno::EOPNOTSUPP.into());
        }

        // The supervisor leads a session without a controlling terminal, so opening a terminal
        // without `O_NOCTTY` would make it the supervisor's controlling terminal, and a hangup of
        // the terminal would send the supervisor `SIGHUP`. The program doesn't get the terminal as
        // its controlling terminal either way, because the supervisor opens it.
        let flags = flags | libc::O_NOCTTY;
        let cloexec = flags & libc::O_CLOEXEC != 0;
        let creates = opens_for_create(flags);
        let mode = if creates || flags & libc::O_TRUNC != 0 {
            self.ensure_free_descriptor()?;
            let mode = if creates {
                mode & !self.thread_umask()?
            } else {
                mode
            };
            // The descriptor table and the umask belonged to the trapped thread only if the
            // notification is still valid.
            self.ensure_valid()?;
            mode
        } else {
            mode
        };

        let unblocker = FifoUnblocker {
            path: path.clone(),
            flags,
            state: Arc::default(),
        };
        let state = unblocker.state.clone();
        let opening = blocking(move || {
            if state.cancelled.load(Ordering::SeqCst) {
                state.finished.store(true, Ordering::SeqCst);
                return Err(io::Error::from(Errno::EINTR));
            }

            // An open of a FIFO for reading or for writing waits for its peer, which may be another
            // open of the program. So the open runs on a thread of its own, because such opens
            // could otherwise take every thread of the pool.
            let waits_for_peer = flags & libc::O_NONBLOCK == 0
                && matches!(flags & libc::O_ACCMODE, libc::O_RDONLY | libc::O_WRONLY)
                && nix::sys::stat::stat(path.as_c_str())
                    .is_ok_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFIFO);
            if waits_for_peer {
                let (opened_tx, opened_rx) = oneshot::channel();
                let opener_state = state.clone();
                let spawned = std::thread::Builder::new()
                    .name("mirrord-fifo-open".to_owned())
                    .spawn(move || {
                        let opened = open_now(&path, flags, mode, how);
                        opener_state.finished.store(true, Ordering::SeqCst);
                        // The descriptor is closed on this thread when nobody waits for it anymore.
                        let _ = opened_tx.send(opened);
                    });
                if let Err(error) = spawned {
                    state.finished.store(true, Ordering::SeqCst);
                    return Err(error);
                }
                return Ok(Opening::Waiting(opened_rx));
            }

            let opened = open_now(&path, flags, mode, how);
            state.finished.store(true, Ordering::SeqCst);
            Ok(Opening::Done(opened?))
        })
        .await?;
        let fd = match opening {
            Opening::Done(fd) => fd,
            Opening::Waiting(opened_rx) => opened_rx.await.map_err(|_| Errno::EIO)??,
        };

        Ok(Response::InjectFd { fd, cloexec })
    }
}

/// An open of [`Call::open_locally`], once the thread of the blocking pool that started it is
/// done.
enum Opening {
    /// The open returned this descriptor.
    Done(OwnedFd),

    /// The open of a FIFO waits for its peer on a thread of its own, which sends the result.
    Waiting(oneshot::Receiver<nix::Result<OwnedFd>>),
}

/// How far the open of [`Call::open_locally`] got. The open's [`FifoUnblocker`] and the thread that
/// opens the file share this state.
#[derive(Default)]
struct OpenState {
    /// Whether the handler that waits for the open is gone. An open that hasn't started yet then
    /// never starts.
    cancelled: AtomicBool,

    /// Whether the open returned or never started.
    finished: AtomicBool,
}

/// Ends the open of a FIFO that waits for its peer when the handler that waits for the open is
/// dropped, because the program's thread was killed (see [`Call::handle_file`]).
///
/// Otherwise the open would hold its thread until a peer comes, and that peer, the next open of the
/// other side of the FIFO, would get a reader or a writer that closes its end right away.
///
/// The supervisor opens the other side of the FIFO without blocking and closes it right away,
/// which ends the open. Opening the other side also ends the opens of the same side that wait in
/// other processes at the same time, and these opens then see a peer that closed early. The
/// supervisor repeats this until the open returns, because the thread may not have entered the
/// kernel's open yet. It stops after a second, because the path may no longer lead to the FIFO.
struct FifoUnblocker {
    path: CString,

    /// The flags of the open.
    flags: i32,

    state: Arc<OpenState>,
}

impl Drop for FifoUnblocker {
    fn drop(&mut self) {
        /// How long the supervisor tries to end the open, see [`FifoUnblocker`].
        const UNBLOCK_TIMEOUT: Duration = Duration::from_secs(1);

        self.state.cancelled.store(true, Ordering::SeqCst);
        if self.state.finished.load(Ordering::SeqCst) {
            return;
        }

        // Only an open for reading or for writing waits for a peer.
        let peer = match self.flags & libc::O_ACCMODE {
            libc::O_RDONLY => OFlag::O_WRONLY,
            libc::O_WRONLY => OFlag::O_RDONLY,
            _ => return,
        };

        let path = mem::take(&mut self.path);
        let state = self.state.clone();
        // The other side is opened on a thread of its own, because the path may be on a
        // filesystem that blocks, and the blocking pool may be full.
        let unblocking = std::thread::Builder::new()
            .name("mirrord-unblock".to_owned())
            .spawn(move || {
                let is_fifo = nix::sys::stat::stat(path.as_c_str())
                    .is_ok_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFIFO);
                if !is_fifo {
                    return;
                }

                let deadline = Instant::now() + UNBLOCK_TIMEOUT;
                while !state.finished.load(Ordering::SeqCst) && Instant::now() < deadline {
                    let flags = peer | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
                    // The descriptor is closed right away.
                    let _ = nix::fcntl::open(path.as_c_str(), flags, Mode::empty());
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        if let Err(error) = unblocking {
            tracing::warn!(%error, "failed to end the open of a FIFO that a killed thread left");
        }
    }
}

/// The open of [`Call::open_locally`], on the thread that opens the file. `flags` has the program's
/// `O_CLOEXEC`, which the supervisor's descriptor doesn't get, because the injection sets it.
fn open_now(
    path: &CStr,
    flags: i32,
    mode: libc::mode_t,
    how: Option<libc::open_how>,
) -> nix::Result<OwnedFd> {
    let flags = OFlag::from_bits_retain(flags & !libc::O_CLOEXEC);
    let mode = Mode::from_bits_retain(mode);

    match how {
        None => nix::fcntl::open(path, flags, mode),
        // `flags` holds all the program's flags: `Call::decode` failed an `openat2` with a flag
        // that the kernel doesn't know, as the kernel does, and the known ones fit in an `int`.
        Some(how) => {
            let resolve = ResolveFlag::from_bits_retain(how.resolve);
            openat2(
                AT_FDCWD,
                path,
                OpenHow::new().flags(flags).mode(mode).resolve(resolve),
            )
        }
    }
}

/// One path of an operation on two paths, as the supervisor passes it to the kernel.
pub(super) struct Side {
    /// The directory that `path` is relative to, [`None`] for the supervisor's `AT_FDCWD`, which
    /// only absolute paths use.
    pub(super) dir: Option<OwnedFd>,

    pub(super) path: CString,
}

impl Side {
    pub(super) fn absolute(path: CString) -> Self {
        Self { dir: None, path }
    }

    /// The side of a `path` that is relative to the program's directory descriptor `dirfd`.
    ///
    /// The supervisor takes a copy of `dirfd` ([`Call::take_fd`]), or opens the program's working
    /// directory on the blocking pool for `AT_FDCWD`. It checks [`Call::ensure_valid`] afterwards,
    /// because the tid may have been reused.
    pub(super) async fn relative(call: &Call, dirfd: RawFd, path: CString) -> CallResult<Self> {
        if dirfd != libc::AT_FDCWD {
            return Ok(Self {
                dir: Some(call.take_fd(dirfd)?),
                path,
            });
        }

        let tid = call.notif.tid;
        let cwd = blocking(move || {
            let path = format!("/proc/{tid}/cwd");
            let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
            Ok(nix::fcntl::open(path.as_str(), flags, Mode::empty())?)
        })
        .await?;

        if let Err(error) = call.ensure_valid() {
            // The directory may be on a slow network filesystem, so it's closed on the blocking
            // pool too.
            let _ = blocking(move || {
                drop(cwd);
                Ok(())
            })
            .await;
            return Err(error);
        }

        Ok(Self {
            dir: Some(cwd),
            path,
        })
    }

    /// The side of a local `path` that the mapping didn't change, in an operation whose other path
    /// the mapping changed, which the supervisor then executes for the program as the kernel
    /// would. A relative path is relative to the program's directory descriptor `dirfd`, see
    /// [`Self::relative`].
    ///
    /// An absolute path under `/proc` or `/dev` fails with `EXDEV`, because it may name the
    /// program's own process, like `/proc/self/fd/3` or `/dev/fd/3` in
    /// `linkat(AT_FDCWD, "/proc/self/fd/3", AT_FDCWD, "/mapped/x", AT_SYMLINK_FOLLOW)`, and the
    /// supervisor would resolve it to its own process.
    pub(super) async fn unchanged(call: &Call, dirfd: RawFd, path: CString) -> CallResult<Self> {
        let bytes = path.as_bytes();
        if !bytes.starts_with(b"/") {
            return Self::relative(call, dirfd, path).await;
        }
        if bytes.starts_with(b"/proc/") || bytes.starts_with(b"/dev/") {
            return Err(Errno::EXDEV.into());
        }

        Ok(Self::absolute(path))
    }

    pub(super) fn dirfd(&self) -> BorrowedFd<'_> {
        self.dir.as_ref().map_or(AT_FDCWD, AsFd::as_fd)
    }
}

impl TwoPathOp {
    /// Executes the operation on the two paths. The descriptors of the sides are dropped on the
    /// blocking pool too.
    pub(super) async fn execute(self, old: Side, new: Side) -> Response {
        match self {
            Self::Rename { flags } => {
                local_syscall(move || {
                    let flags = rustix::fs::RenameFlags::from_bits_retain(flags);
                    rustix::fs::renameat_with(
                        old.dirfd(),
                        old.path.as_c_str(),
                        new.dirfd(),
                        new.path.as_c_str(),
                        flags,
                    )
                    .map(|()| 0)
                })
                .await
            }
            Self::Link { flags } => {
                local_syscall(move || {
                    linkat(
                        old.dirfd(),
                        old.path.as_c_str(),
                        new.dirfd(),
                        new.path.as_c_str(),
                        AtFlags::from_bits_retain(flags),
                    )
                    .map(|()| 0)
                })
                .await
            }
        }
    }
}
