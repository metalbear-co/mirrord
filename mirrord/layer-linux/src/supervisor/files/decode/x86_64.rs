//! The decoding of the path syscalls that only x86-64 has. AArch64 has only their `*at` variants,
//! which [`Call::decode`] decodes on both architectures.

use super::{Decoded, Op, Outcome, PathArg, TwoPathOp};
use crate::supervisor::{Call, convert::timeval_to_timespec};

impl Call {
    /// Decodes the path syscalls that only x86-64 has, [`None`] for the others.
    pub(super) fn decode_x86_64(&self) -> Outcome<Option<Decoded>> {
        let arg = |index| self.arg(index);
        let plain = |op| Decoded::One {
            path: PathArg::plain(0),
            op,
        };
        let two_plain = |op| Decoded::Two {
            old: PathArg::plain(0),
            new: PathArg::plain(1),
            op,
        };

        let decoded = match self.notif.nr {
            libc::SYS_rename => two_plain(TwoPathOp::Rename { flags: 0 }),
            libc::SYS_link => two_plain(TwoPathOp::Link { flags: 0 }),
            libc::SYS_open => plain(Op::Open {
                flags: arg(1) as i32,
                mode: arg(2) as _,
                how: None,
            }),
            libc::SYS_creat => plain(Op::Open {
                flags: libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC,
                mode: arg(1) as _,
                how: None,
            }),
            libc::SYS_stat => plain(Op::Stat {
                flags: 0,
                buf: arg(1),
            }),
            libc::SYS_lstat => plain(Op::Stat {
                flags: libc::AT_SYMLINK_NOFOLLOW,
                buf: arg(1),
            }),
            libc::SYS_access => plain(Op::Access {
                mode: arg(1) as i32,
                flags: 0,
            }),
            libc::SYS_readlink => Decoded::readlink(PathArg::plain(0), arg(1), arg(2))?,
            libc::SYS_mkdir => plain(Op::Mkdir { mode: arg(1) as _ }),
            libc::SYS_rmdir => plain(Op::Unlink {
                flags: libc::AT_REMOVEDIR,
            }),
            libc::SYS_unlink => plain(Op::Unlink { flags: 0 }),
            libc::SYS_chmod => plain(Op::Chmod {
                mode: arg(1) as _,
                flags: 0,
            }),
            libc::SYS_chown => plain(Op::Chown {
                uid: arg(1) as _,
                gid: arg(2) as _,
                flags: 0,
            }),
            libc::SYS_lchown => plain(Op::Chown {
                uid: arg(1) as _,
                gid: arg(2) as _,
                flags: libc::AT_SYMLINK_NOFOLLOW,
            }),
            libc::SYS_utime => plain(Op::Utimens {
                times: self.read_utimbuf(arg(1))?,
                flags: 0,
            }),
            libc::SYS_utimes => plain(Op::Utimens {
                times: self.read_timevals(arg(1))?,
                flags: 0,
            }),
            libc::SYS_futimesat => Decoded::One {
                path: PathArg::at(0, 1),
                op: Op::Utimens {
                    times: self.read_timevals(arg(2))?,
                    flags: 0,
                },
            },
            libc::SYS_symlink => Decoded::symlink(self, PathArg::plain(1))?,
            _ => return Ok(None),
        };

        Ok(Some(decoded))
    }

    /// Reads the `utimbuf` of `utime`, [`None`] for the current time.
    fn read_utimbuf(&self, addr: u64) -> Outcome<Option<[libc::timespec; 2]>> {
        if addr == 0 {
            return Ok(None);
        }

        let buf: libc::utimbuf = self.read_arg(addr)?;

        Ok(Some([
            libc::timespec {
                tv_sec: buf.actime,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: buf.modtime,
                tv_nsec: 0,
            },
        ]))
    }

    /// Reads the `timeval`s of `utimes` and `futimesat`, [`None`] for the current time.
    fn read_timevals(&self, addr: u64) -> Outcome<Option<[libc::timespec; 2]>> {
        if addr == 0 {
            return Ok(None);
        }

        let [atime, mtime]: [libc::timeval; 2] = self.read_arg(addr)?;

        Ok(Some([
            timeval_to_timespec(atime)?,
            timeval_to_timespec(mtime)?,
        ]))
    }
}
