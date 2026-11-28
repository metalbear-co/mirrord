//! Decodes the trapped path syscalls into operations, and reads their arguments from the
//! program's memory.

use std::{ffi::CString, io, mem, sync::Mutex};

use mirrord_layer_lib::file::filter::PathUse;
use nix::errno::Errno;

use crate::{
    supervisor::{Call, convert::check_timespec, filter::SYS_FCHMODAT2},
    sys::task_tgid,
};

use super::{Bail, Outcome, paths::Access};

#[cfg(test)]
mod tests;

#[cfg(target_arch = "x86_64")]
mod x86_64;

const PATH_MAX: usize = libc::PATH_MAX as usize;

/// The longest path that the kernel accepts, without the terminator. `getname` fails with
/// `ENAMETOOLONG` if there is no NUL among the first [`PATH_MAX`] bytes.
const PATH_LEN_MAX: usize = PATH_MAX - 1;

pub(super) const XATTR_SIZE_MAX: usize = 64 * 1024;

/// A single-path operation that the supervisor executes.
pub(super) enum Op {
    /// `open`, `creat`, `openat` and `openat2`.
    Open {
        flags: i32,
        mode: libc::mode_t,

        /// The `open_how` of `openat2`, [`None`] for the other opens.
        how: Option<libc::open_how>,
    },

    /// `stat`, `lstat` and `newfstatat`.
    Stat {
        flags: i32,

        /// The address of the program's `struct stat`.
        buf: u64,
    },

    Statx {
        flags: i32,
        mask: u32,

        /// The address of the program's `struct statx`.
        buf: u64,
    },

    Statfs {
        /// The address of the program's `struct statfs`.
        buf: u64,
    },

    /// `access`, `faccessat` and `faccessat2`.
    Access {
        mode: i32,
        flags: i32,
    },

    /// `readlink` and `readlinkat`.
    Readlink {
        /// The address of the program's buffer for the target.
        buf: u64,

        /// The size of the program's buffer.
        size: usize,
    },

    /// `mkdir` and `mkdirat`.
    Mkdir {
        mode: libc::mode_t,
    },

    /// `unlink`, `rmdir` and `unlinkat`.
    Unlink {
        flags: i32,
    },

    Truncate {
        len: i64,
    },

    /// `chmod`, `fchmodat` and `fchmodat2`.
    Chmod {
        mode: libc::mode_t,
        flags: i32,
    },

    /// `chown`, `lchown` and `fchownat`.
    Chown {
        uid: libc::uid_t,
        gid: libc::gid_t,
        flags: i32,
    },

    /// `utime`, `utimes`, `futimesat` and `utimensat`.
    Utimens {
        /// The access and the modification time, [`None`] for the current time.
        times: Option<[libc::timespec; 2]>,

        flags: i32,
    },

    /// `symlink` and `symlinkat`.
    Symlink {
        /// The target of the new symlink.
        target: CString,
    },

    /// `getxattr` and `lgetxattr`.
    GetXattr {
        name: CString,

        /// The address of the program's buffer for the value.
        buf: u64,

        /// The size of the program's buffer. With 0, the call returns the size of the value.
        size: usize,

        /// Whether the call acts on a symlink itself, rather than on its target.
        nofollow: bool,
    },

    /// `listxattr` and `llistxattr`.
    ListXattr {
        /// The address of the program's buffer for the names.
        buf: u64,

        /// The size of the program's buffer. With 0, the call returns the size of the names.
        size: usize,

        /// Whether the call acts on a symlink itself, rather than on its target.
        nofollow: bool,
    },

    /// `setxattr` and `lsetxattr`.
    SetXattr {
        name: CString,
        value: Vec<u8>,
        flags: i32,

        /// Whether the call acts on a symlink itself, rather than on its target.
        nofollow: bool,
    },

    /// `removexattr` and `lremovexattr`.
    RemoveXattr {
        name: CString,

        /// Whether the call acts on a symlink itself, rather than on its target.
        nofollow: bool,
    },
}

impl Op {
    pub(super) fn access(&self) -> Access {
        let nofollow = |flags: i32| flags & libc::AT_SYMLINK_NOFOLLOW != 0;
        let (write, follow) = match self {
            Self::Open { flags, how, .. } => {
                // An open that may modify the file is a write, even with `O_RDONLY` and
                // `O_APPEND`, like `OpenOptionsInternal::is_write` of the `LD_PRELOAD` layer.
                let write = flags & libc::O_ACCMODE != libc::O_RDONLY
                    || flags & (libc::O_TRUNC | libc::O_APPEND) != 0
                    || opens_for_create(*flags);
                let follow = flags & libc::O_NOFOLLOW == 0
                    && how.is_none_or(|how| how.resolve & libc::RESOLVE_NO_SYMLINKS == 0);
                (write, follow)
            }
            Self::Stat { flags, .. } | Self::Statx { flags, .. } => (false, !nofollow(*flags)),
            Self::Statfs { .. } => (false, true),
            Self::Access { mode, flags } => (mode & libc::W_OK != 0, !nofollow(*flags)),
            Self::Readlink { .. } => (false, false),
            Self::GetXattr { nofollow, .. } | Self::ListXattr { nofollow, .. } => {
                (false, !nofollow)
            }
            Self::SetXattr { nofollow, .. } | Self::RemoveXattr { nofollow, .. } => {
                (true, !nofollow)
            }
            Self::Truncate { .. } => (true, true),
            Self::Chmod { flags, .. } | Self::Chown { flags, .. } | Self::Utimens { flags, .. } => {
                (true, !nofollow(*flags))
            }
            Self::Mkdir { .. } | Self::Unlink { .. } | Self::Symlink { .. } => (true, false),
        };

        // The operations that the `LD_PRELOAD` layer treats as describing the entry.
        let path_use = match self {
            Self::Stat { .. }
            | Self::Statx { .. }
            | Self::Statfs { .. }
            | Self::Access { .. }
            | Self::Readlink { .. } => PathUse::Describe,
            _ => PathUse::Other,
        };

        // The operations on the file's content and attributes. The `LD_PRELOAD` layer serves
        // `open`, `stat` and `access` from the copy, and doesn't trap the path syscalls that change
        // the attributes, like `chmod`. The supervisor sends the changes of the attributes to the
        // copy too, because `feature.fs.prefetch` promises that the writes to a copied file never
        // reach the remote.
        let prefetchable = !matches!(
            self,
            Self::Statfs { .. }
                | Self::Readlink { .. }
                | Self::Mkdir { .. }
                | Self::Unlink { .. }
                | Self::Symlink { .. }
        );

        Access {
            write,
            follow,
            path_use,
            prefetchable,
        }
    }

    /// Whether an empty path refers to the directory descriptor itself (`AT_EMPTY_PATH`).
    pub(super) fn empty_path(&self) -> bool {
        match self {
            Self::Stat { flags, .. }
            | Self::Statx { flags, .. }
            | Self::Access { flags, .. }
            | Self::Chmod { flags, .. }
            | Self::Chown { flags, .. }
            | Self::Utimens { flags, .. } => flags & libc::AT_EMPTY_PATH != 0,
            _ => false,
        }
    }
}

/// An operation on two paths.
#[derive(Debug, Clone, Copy)]
pub(super) enum TwoPathOp {
    /// `rename`, `renameat` and `renameat2`.
    Rename { flags: u32 },

    /// `link` and `linkat`.
    Link { flags: i32 },
}

/// The positions of a path argument and of its directory descriptor argument in a syscall.
#[derive(Debug, Clone, Copy)]
pub(super) struct PathArg {
    /// The index of the directory descriptor argument, [`None`] for a syscall without one.
    pub(super) dirfd: Option<usize>,

    /// The index of the path argument.
    pub(super) path: usize,
}

impl PathArg {
    const fn plain(path: usize) -> Self {
        Self { dirfd: None, path }
    }

    const fn at(dirfd: usize, path: usize) -> Self {
        Self {
            dirfd: Some(dirfd),
            path,
        }
    }
}

/// A decoded path syscall.
pub(super) enum Decoded {
    One {
        path: PathArg,
        op: Op,
    },

    /// `rename` or `link`.
    Two {
        old: PathArg,
        new: PathArg,
        op: TwoPathOp,
    },
}

impl Decoded {
    /// `readlink` of the path at `path` into the program's buffer `buf` of `size` bytes.
    fn readlink(path: PathArg, buf: u64, size: u64) -> Outcome<Self> {
        // The kernel takes an `int`.
        let size = size as i32;
        if size <= 0 {
            return Err(Errno::EINVAL.into());
        }

        Ok(Self::One {
            path,
            op: Op::Readlink {
                buf,
                size: size as usize,
            },
        })
    }

    /// `symlink` of the link at `link` to the target in the first argument.
    fn symlink(call: &Call, link: PathArg) -> Outcome<Self> {
        if call.arg(0) == 0 {
            return Err(Bail::Continue);
        }

        let target = call.read_cstr(call.arg(0), PATH_LEN_MAX, Errno::ENAMETOOLONG)?;

        Ok(Self::One {
            path: link,
            op: Op::Symlink { target },
        })
    }
}

/// Whether the open may create a file.
pub(super) fn opens_for_create(flags: i32) -> bool {
    flags & libc::O_CREAT != 0 || is_tmpfile(flags)
}

/// Whether the open creates an unnamed temporary file. `O_TMPFILE` includes the bit of
/// `O_DIRECTORY`, so all its bits must be set.
pub(super) fn is_tmpfile(flags: i32) -> bool {
    flags & libc::O_TMPFILE == libc::O_TMPFILE
}

/// The decoding of the path syscalls.
impl Call {
    /// Decodes a path syscall.
    ///
    /// A syscall that isn't a path syscall continues. Invalid arguments fail as they do in the
    /// kernel, which checks them before it looks up the path, so a local and a remote path get the
    /// same error.
    ///
    /// AArch64 has only the `*at` variants of most path syscalls. x86-64 has them too, and
    /// `decode_x86_64` decodes its other variants.
    pub(super) fn decode(&self) -> Outcome<Decoded> {
        let arg = |index| self.arg(index);
        let nr = self.notif.nr;
        let at = |op| Decoded::One {
            path: PathArg::at(0, 1),
            op,
        };
        let plain = |op| Decoded::One {
            path: PathArg::plain(0),
            op,
        };
        let two_at = |op| Decoded::Two {
            old: PathArg::at(0, 1),
            new: PathArg::at(2, 3),
            op,
        };

        #[cfg(target_arch = "x86_64")]
        if let Some(decoded) = self.decode_x86_64()? {
            return Ok(decoded);
        }

        let decoded = match nr {
            libc::SYS_renameat => two_at(TwoPathOp::Rename { flags: 0 }),
            libc::SYS_renameat2 => two_at(TwoPathOp::Rename {
                flags: arg(4) as u32,
            }),
            libc::SYS_linkat => two_at(TwoPathOp::Link {
                flags: arg(4) as i32,
            }),
            libc::SYS_openat => at(Op::Open {
                flags: arg(2) as i32,
                mode: arg(3) as _,
                how: None,
            }),
            libc::SYS_openat2 => {
                // The kernel's `O_LARGEFILE`, which libc defines as 0 on x86-64, because the kernel
                // sets it on every open of a 64-bit program.
                const KERNEL_O_LARGEFILE: i32 = if cfg!(target_arch = "x86_64") {
                    0o100000
                } else {
                    0o400000
                };
                // The kernel's `VALID_OPEN_FLAGS`.
                const VALID_OPEN_FLAGS: u64 = (libc::O_ACCMODE
                    | libc::O_CREAT
                    | libc::O_EXCL
                    | libc::O_NOCTTY
                    | libc::O_TRUNC
                    | libc::O_APPEND
                    | libc::O_NONBLOCK
                    | libc::O_SYNC
                    | libc::O_DSYNC
                    | libc::O_ASYNC
                    | libc::O_DIRECT
                    | KERNEL_O_LARGEFILE
                    | libc::O_DIRECTORY
                    | libc::O_NOFOLLOW
                    | libc::O_NOATIME
                    | libc::O_CLOEXEC
                    | libc::O_PATH
                    | libc::O_TMPFILE) as u64;

                let how = self.read_open_how(arg(2), arg(3) as usize)?;
                // `open` and `openat` ignore the flags that they don't know, but `openat2` fails
                // with them, so the check must come before the flags are narrowed to the `int` of
                // the other opens.
                if how.flags & !VALID_OPEN_FLAGS != 0 {
                    return Err(Errno::EINVAL.into());
                }
                at(Op::Open {
                    flags: how.flags as i32,
                    mode: how.mode as _,
                    how: Some(how),
                })
            }
            libc::SYS_newfstatat => at(Op::Stat {
                flags: arg(3) as i32,
                buf: arg(2),
            }),
            libc::SYS_statx => at(Op::Statx {
                flags: arg(2) as i32,
                mask: arg(3) as u32,
                buf: arg(4),
            }),
            libc::SYS_statfs => plain(Op::Statfs { buf: arg(1) }),
            libc::SYS_faccessat => at(Op::Access {
                mode: arg(2) as i32,
                flags: 0,
            }),
            libc::SYS_faccessat2 => at(Op::Access {
                mode: arg(2) as i32,
                flags: arg(3) as i32,
            }),
            libc::SYS_readlinkat => Decoded::readlink(PathArg::at(0, 1), arg(2), arg(3))?,
            libc::SYS_mkdirat => at(Op::Mkdir { mode: arg(2) as _ }),
            libc::SYS_unlinkat => at(Op::Unlink {
                flags: arg(2) as i32,
            }),
            libc::SYS_truncate => plain(Op::Truncate { len: arg(1) as i64 }),
            libc::SYS_fchmodat => at(Op::Chmod {
                mode: arg(2) as _,
                flags: 0,
            }),
            SYS_FCHMODAT2 => at(Op::Chmod {
                mode: arg(2) as _,
                flags: arg(3) as i32,
            }),
            libc::SYS_fchownat => at(Op::Chown {
                uid: arg(2) as _,
                gid: arg(3) as _,
                flags: arg(4) as i32,
            }),
            libc::SYS_utimensat => {
                // A NULL path means `futimens` on the descriptor, see `super::super::remote`.
                if arg(1) == 0 {
                    return Err(Bail::Continue);
                }
                let times = if arg(2) == 0 {
                    None
                } else {
                    let times: [libc::timespec; 2] = self.read_arg(arg(2))?;
                    times.iter().try_for_each(check_timespec)?;
                    Some(times)
                };
                at(Op::Utimens {
                    times,
                    flags: arg(3) as i32,
                })
            }
            libc::SYS_symlinkat => Decoded::symlink(self, PathArg::at(1, 2))?,
            libc::SYS_getxattr | libc::SYS_lgetxattr => plain(Op::GetXattr {
                name: self.read_xattr_name(arg(1))?,
                buf: arg(2),
                size: arg(3) as usize,
                nofollow: nr == libc::SYS_lgetxattr,
            }),
            libc::SYS_listxattr | libc::SYS_llistxattr => plain(Op::ListXattr {
                buf: arg(1),
                size: arg(2) as usize,
                nofollow: nr == libc::SYS_llistxattr,
            }),
            libc::SYS_setxattr | libc::SYS_lsetxattr => {
                let name = self.read_xattr_name(arg(1))?;
                let size = arg(3) as usize;
                if size > XATTR_SIZE_MAX {
                    return Err(Errno::E2BIG.into());
                }
                let value = self
                    .mem
                    .read(arg(2), size)
                    .map_err(|error| self.unreadable(error))?;
                plain(Op::SetXattr {
                    name,
                    value,
                    flags: arg(4) as i32,
                    nofollow: nr == libc::SYS_lsetxattr,
                })
            }
            libc::SYS_removexattr | libc::SYS_lremovexattr => plain(Op::RemoveXattr {
                name: self.read_xattr_name(arg(1))?,
                nofollow: nr == libc::SYS_lremovexattr,
            }),
            _ => return Err(Bail::Continue),
        };

        Ok(decoded)
    }
}

/// The reads of a path syscall's arguments from the program's memory.
impl Call {
    /// Reads a path argument. A NULL path continues in the kernel, which fails with `EFAULT`, see
    /// [`Call::one_path`] for the exceptions.
    pub(super) fn read_path(&self, addr: u64) -> Outcome<CString> {
        if addr == 0 {
            return Err(Bail::Continue);
        }

        self.read_cstr(addr, PATH_LEN_MAX, Errno::ENAMETOOLONG)
    }

    /// Reads a plain-old-data argument.
    fn read_arg<T: Copy>(&self, addr: u64) -> Outcome<T> {
        self.mem
            .read_value(addr)
            .map_err(|error| self.unreadable(error))
    }

    /// Reads a NUL-terminated argument of at most `max` bytes, and fails with `too_long` if it's
    /// longer.
    fn read_cstr(&self, addr: u64, max: usize, too_long: Errno) -> Outcome<CString> {
        match self.mem.read_cstr(addr, max) {
            Ok(cstr) => Ok(cstr),
            Err(error) if error.raw_os_error() == Some(libc::ENAMETOOLONG) => Err(too_long.into()),
            Err(error) => Err(self.unreadable(error)),
        }
    }

    /// Reads an xattr name. It fails with `ERANGE`, as the kernel does, if the name is empty or too
    /// long.
    fn read_xattr_name(&self, addr: u64) -> Outcome<CString> {
        const XATTR_NAME_MAX: usize = 255;

        let name = self.read_cstr(addr, XATTR_NAME_MAX, Errno::ERANGE)?;
        if name.is_empty() {
            return Err(Errno::ERANGE.into());
        }

        Ok(name)
    }

    /// Reads the `open_how` of `openat2`, which is `size` bytes long.
    fn read_open_how(&self, addr: u64, size: usize) -> Outcome<libc::open_how> {
        if size < mem::size_of::<libc::open_how>() {
            return Err(Errno::EINVAL.into());
        }

        if size > rustix::param::page_size() {
            return Err(Errno::E2BIG.into());
        }

        let how: libc::open_how = self.read_arg(addr)?;

        // The kernel accepts a larger (newer) struct only if the fields that it doesn't know are
        // zero.
        let tail_len = size - mem::size_of::<libc::open_how>();
        if tail_len > 0 {
            let tail = addr
                .checked_add(mem::size_of::<libc::open_how>() as u64)
                .ok_or(Bail::Continue)
                .and_then(|tail| {
                    self.mem
                        .read(tail, tail_len)
                        .map_err(|error| self.unreadable(error))
                })?;
            if tail.iter().any(|&b| b != 0) {
                return Err(Errno::E2BIG.into());
            }
        }

        Ok(how)
    }

    /// Leaves the syscall to the kernel after a read of the program's memory failed.
    ///
    /// The kernel gives the right result for bad pointers, which fail with `EFAULT`, and for local
    /// paths.
    ///
    /// Limitation: `process_vm_readv` needs ptrace access, which the kernel denies for a
    /// non-dumpable process (`prctl(PR_SET_DUMPABLE, 0)`, set-user-ID binaries, ...), even to an
    /// ancestor. So the supervisor never redirects the path syscalls of such a process, and its
    /// remote paths fail as they would without mirrord, with `ENOENT`. The supervisor warns once
    /// per process.
    fn unreadable(&self, error: io::Error) -> Bail {
        /// The tgids of the non-dumpable processes that the supervisor already warned about.
        static WARNED_UNREADABLE: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());

        let tid = self.notif.tid;
        if error.raw_os_error() == Some(libc::EPERM) {
            let tgid = task_tgid(tid);
            let mut warned = WARNED_UNREADABLE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !warned.contains(&tgid) {
                if warned.len() >= 1024 {
                    warned.clear();
                }
                warned.push(tgid);
                tracing::warn!(
                    tid,
                    tgid,
                    "cannot read the memory of a non-dumpable process, \
                     its path syscalls are left to the kernel (remote paths will not be found)"
                );
            }
        } else {
            tracing::debug!(
                tid,
                nr = self.notif.nr,
                %error,
                "cannot read syscall arguments, continuing"
            );
        }

        Bail::Continue
    }
}
