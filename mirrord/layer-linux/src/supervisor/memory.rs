//! Access to the memory of a trapped thread, with `process_vm_readv(2)` and
//! `process_vm_writev(2)`.
//!
//! These take a pid, not a pidfd (there is no pidfd variant as of Linux 7.0), so the thread's tid
//! could be reused between the trap and the access. Callers must check
//! [`Listener::is_valid`](super::notify::Listener::is_valid) after a read and right before a
//! write, which proves that the tid still belongs to the trapped thread (see
//! [`Call::ensure_valid`](super::Call::ensure_valid)). The trapped thread itself doesn't run until
//! the supervisor replies, so only the program's other threads may change the memory meanwhile.
//! Yama (`ptrace_scope=1`) allows the access because the supervisor is an ancestor of every
//! process of the program.
//!
//! The kernel allows the access only to a process that may trace the thread, so it denies the
//! access to the memory of non-dumpable processes (`prctl(PR_SET_DUMPABLE, 0)`, set-uid programs):
//! every operation on them fails with `EPERM`.
//!
//! The addresses and lengths come from the program, so none of these functions may panic on them.

use std::{
    ffi::CString,
    io::{self, IoSlice},
    mem,
    mem::MaybeUninit,
};

use nix::{
    errno::Errno,
    sys::uio::{RemoteIoVec, process_vm_writev},
    unistd::Pid,
};

use crate::sys;

#[cfg(test)]
mod tests;

/// The maximum number of `iovec`s that a syscall takes, `UIO_MAXIOV`, as a `usize`.
pub const UIO_MAXIOV: usize = libc::UIO_MAXIOV as usize;

/// The kernel's `MAX_RW_COUNT`: no read or write transfers more in one call.
pub fn max_rw_count() -> usize {
    (i32::MAX as usize) & !(rustix::param::page_size() - 1)
}

/// Buffers in the program's memory, `(address, length)`, for example of an `iovec` array.
pub type Segments = Vec<(u64, usize)>;

/// `addr + len`, failing with `EFAULT` on overflow.
fn offset(addr: u64, len: usize) -> io::Result<u64> {
    addr.checked_add(len as u64)
        .ok_or_else(|| Errno::EFAULT.into())
}

/// The total length of the segments, failing like the kernel (`EINVAL`) when it overflows
/// `ssize_t`, and capped at [`max_rw_count`], which makes the transfer short.
pub fn total_len(segments: &[(u64, usize)]) -> io::Result<usize> {
    segments
        .iter()
        .try_fold(0usize, |total, &(_, len)| total.checked_add(len))
        .filter(|&total| total <= isize::MAX as usize)
        .map(|total| total.min(max_rw_count()))
        .ok_or_else(|| Errno::EINVAL.into())
}

/// Splits `data` over the segments, in order, and returns where each part goes. Empty parts are
/// skipped.
pub fn scatter<'a>(
    segments: &'a [(u64, usize)],
    data: &'a [u8],
) -> impl Iterator<Item = (u64, &'a [u8])> + Clone {
    segments
        .iter()
        .scan(data, |rest, &(addr, len)| {
            if rest.is_empty() {
                return None;
            }
            let (part, tail) = rest.split_at(len.min(rest.len()));
            *rest = tail;
            Some((addr, part))
        })
        .filter(|(_, part)| !part.is_empty())
}

/// [`scatter`] of the chunks, concatenated, without copying them into one buffer.
pub fn scatter_chunks<'a, C: AsRef<[u8]>>(
    segments: &'a [(u64, usize)],
    chunks: &'a [C],
) -> impl Iterator<Item = (u64, &'a [u8])> {
    let mut segments = segments.iter().copied();
    let mut chunks = chunks
        .iter()
        .map(AsRef::as_ref)
        .filter(|chunk| !chunk.is_empty());
    // What's left of the current segment and of the current chunk.
    let mut segment = (0, 0);
    let mut chunk: &[u8] = &[];
    std::iter::from_fn(move || {
        while segment.1 == 0 {
            segment = segments.next()?;
        }
        if chunk.is_empty() {
            chunk = chunks.next()?;
        }
        let (addr, len) = segment;
        let (part, rest) = chunk.split_at(len.min(chunk.len()));
        chunk = rest;
        segment = (addr.wrapping_add(part.len() as u64), len - part.len());
        Some((addr, part))
    })
}

/// Which way [`Memory::transfer`] moves the bytes.
#[derive(Clone, Copy)]
enum Direction {
    /// The bytes move from the thread's memory into the supervisor's.
    Read,

    /// The bytes move from the supervisor's memory into the thread's.
    Write,
}

/// A buffer in the supervisor's memory, which [`Memory::transfer`] reads into, when the buffer
/// may be written, or writes from.
trait Local {
    /// Which way the bytes move.
    const DIRECTION: Direction;

    /// The `iovec` of the buffer.
    fn iovec(self) -> libc::iovec;
}

impl Local for &mut [MaybeUninit<u8>] {
    const DIRECTION: Direction = Direction::Read;

    fn iovec(self) -> libc::iovec {
        libc::iovec {
            iov_base: self.as_mut_ptr().cast(),
            iov_len: self.len(),
        }
    }
}

impl Local for &[u8] {
    const DIRECTION: Direction = Direction::Write;

    fn iovec(self) -> libc::iovec {
        libc::iovec {
            iov_base: self.as_ptr().cast_mut().cast(),
            iov_len: self.len(),
        }
    }
}

/// The memory of a trapped thread.
#[derive(Debug, Clone, Copy)]
pub struct Memory {
    tid: libc::pid_t,
}

impl Memory {
    pub fn new(tid: libc::pid_t) -> Self {
        Self { tid }
    }

    /// Reads up to `buf.len()` bytes into `buf`. Returns the number of bytes read, which is lower
    /// only when the range is partly unmapped. The kernel initializes the bytes that it reads.
    fn read_partial(&self, addr: u64, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let local = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let remote = libc::iovec {
            iov_base: addr as *mut libc::c_void,
            iov_len: buf.len(),
        };
        // SAFETY: `local` points to `buf`, which is valid for writes of its length.
        let read =
            Errno::result(unsafe { libc::process_vm_readv(self.tid, &local, 1, &remote, 1, 0) })?;

        Ok(read as usize)
    }

    /// Reads exactly `buf.len()` bytes into `buf`, which are then all initialized.
    fn read_exact(&self, addr: u64, buf: &mut [MaybeUninit<u8>]) -> io::Result<()> {
        let mut done = 0;
        while let Some(rest) = buf.get_mut(done..)
            && !rest.is_empty()
        {
            let read = self.read_partial(offset(addr, done)?, rest)?;
            if read == 0 {
                return Err(Errno::EFAULT.into());
            }
            done += read;
        }

        Ok(())
    }

    /// Reads exactly `len` bytes. The caller must bound `len`, because it's allocated upfront.
    pub fn read(&self, addr: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(len);
        // `with_capacity` made room for `len` bytes.
        let spare = buf
            .spare_capacity_mut()
            .get_mut(..len)
            .ok_or(Errno::ENOMEM)?;
        self.read_exact(addr, spare)?;
        // SAFETY: `read_exact` initialized the first `len` bytes of the capacity.
        unsafe { buf.set_len(len) };

        Ok(buf)
    }

    /// Reads a plain-old-data value, such as a libc struct.
    pub fn read_value<T: Copy>(&self, addr: u64) -> io::Result<T> {
        let mut value = MaybeUninit::<T>::uninit();
        // SAFETY: the bytes of the value are valid for writes of its size, and may be
        // uninitialized.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                value.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                mem::size_of::<T>(),
            )
        };
        self.read_exact(addr, bytes)?;
        // SAFETY: `read_exact` initialized all the bytes of the value, and every bit pattern is a
        // valid plain-old-data value.
        Ok(unsafe { value.assume_init() })
    }

    /// Reads exactly `buf.len()` bytes into `buf`, for example a buffer on the stack.
    pub fn read_into(&self, addr: u64, buf: &mut [u8]) -> io::Result<()> {
        // SAFETY: the kernel writes only initialized bytes into the buffer.
        let buf = unsafe { &mut *(buf as *mut [u8] as *mut [MaybeUninit<u8>]) };

        self.read_exact(addr, buf)
    }

    /// Reads an `iovec` array of `count` entries, which the caller bounds, for example by
    /// [`UIO_MAXIOV`]. Fails like the kernel (`EINVAL`) when the total length overflows
    /// `ssize_t`.
    pub fn read_iovecs(&self, addr: u64, count: usize) -> io::Result<Segments> {
        let raw = self.read(addr, count * mem::size_of::<libc::iovec>())?;
        let segments: Segments = raw
            .as_chunks::<{ mem::size_of::<libc::iovec>() }>()
            .0
            .iter()
            .map(|chunk| {
                // SAFETY: the chunk holds the bytes of an `iovec`, which may be unaligned.
                let iov = unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast::<libc::iovec>()) };
                (iov.iov_base as u64, iov.iov_len)
            })
            .collect();
        total_len(&segments)?;

        Ok(segments)
    }

    /// Reads a NUL-terminated string of at most `max` bytes, without the NUL. Fails with
    /// `ENAMETOOLONG` when there is no NUL among the first `max + 1` bytes.
    ///
    /// Reads page by page, so that it never touches the memory past the page of the NUL, and never
    /// reads more than `max + 1` bytes.
    pub fn read_cstr(&self, addr: u64, max: usize) -> io::Result<CString> {
        if addr == 0 {
            return Err(Errno::EFAULT.into());
        }

        let page_size = rustix::param::page_size() as u64;
        let mut result = Vec::<u8>::new();
        let mut cursor = addr;
        loop {
            // At least 1, because `result` is never longer than `max` here.
            let remaining = max.saturating_add(1) - result.len();
            let chunk = ((page_size - cursor % page_size) as usize).min(remaining);
            result.reserve(chunk);
            let start = result.len();
            // `reserve` made room for `chunk` bytes.
            let spare = result
                .spare_capacity_mut()
                .get_mut(..chunk)
                .ok_or(Errno::ENOMEM)?;
            let read = self.read_partial(cursor, spare)?;
            // SAFETY: `read_partial` initialized the first `read` bytes of the spare capacity.
            unsafe { result.set_len(start + read) };
            if read == 0 {
                return Err(Errno::EFAULT.into());
            }

            let nul = result
                .get(start..)
                .and_then(|read| read.iter().position(|&byte| byte == 0));
            if let Some(nul) = nul {
                result.truncate(start + nul + 1);
                // SAFETY: the only NUL is the last byte.
                return Ok(unsafe { CString::from_vec_with_nul_unchecked(result) });
            }
            if result.len() > max {
                return Err(Errno::ENAMETOOLONG.into());
            }
            cursor = offset(cursor, read)?;
        }
    }

    /// Reads the segments, concatenated. The caller must bound their total length, because it's
    /// allocated upfront.
    ///
    /// Stops at the first byte that it can't read, like the kernel's `write` from a buffer that
    /// is partly unmapped, and fails only when it can't read any.
    pub fn read_segments(&self, segments: &[(u64, usize)]) -> io::Result<Vec<u8>> {
        let total = segments.iter().map(|&(_, len)| len).sum();
        let mut buf = Vec::<u8>::with_capacity(total);

        // The pieces split the buffer's spare capacity, which holds `total` bytes.
        let mut spare = buf.spare_capacity_mut();
        let pieces = segments.iter().map(|&(addr, len)| {
            let (piece, rest) = mem::take(&mut spare)
                .split_at_mut_checked(len)
                .unwrap_or_default();
            spare = rest;
            (addr, piece)
        });
        let (read, error) = self.transfer(pieces);
        // SAFETY: the transfer initialized the first `read` bytes of the spare capacity.
        unsafe { buf.set_len(read) };
        match error {
            Some(error) if read == 0 && total > 0 => Err(error),
            _ => Ok(buf),
        }
    }

    /// Writes the parts in order, and returns how many bytes it wrote: all of them, unless it
    /// reaches a byte that it can't write, where it stops, like the kernel's `read` into a
    /// buffer that is partly unmapped.
    pub fn write_parts<'a>(&self, parts: impl IntoIterator<Item = (u64, &'a [u8])>) -> usize {
        self.transfer(parts).0
    }

    /// Moves the bytes of the pieces, `(address in the thread's memory, buffer in the
    /// supervisor's memory)`, in order, with one syscall for up to `BATCH` pieces. Reads into the
    /// buffers, or writes from them, depending on their type, see [`Local`]. Returns how many
    /// bytes it moved, and the error that stopped it before the end.
    fn transfer<'a, L: Local + 'a>(
        &self,
        pieces: impl IntoIterator<Item = (u64, L)>,
    ) -> (usize, Option<io::Error>) {
        /// The maximum number of pieces that one syscall moves, which bounds the `iovec` arrays on
        /// the stack. The syscalls take up to [`UIO_MAXIOV`], but the program's syscalls rarely
        /// have this many buffers, and more pieces take another syscall.
        const BATCH: usize = 64;

        const EMPTY: libc::iovec = libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        };

        let mut pieces = pieces
            .into_iter()
            .map(|(addr, local)| (addr, local.iovec()))
            .filter(|(_, local)| local.iov_len > 0);
        // The pieces of the next syscall, the first `count` of which are filled. After a short
        // transfer, the first one starts at the byte that stopped it.
        let mut local = [EMPTY; BATCH];
        let mut remote = [EMPTY; BATCH];
        let mut count = 0;
        let mut moved = 0;
        loop {
            for (local, remote) in local.iter_mut().zip(&mut remote).skip(count) {
                let Some((addr, piece)) = pieces.next() else {
                    break;
                };
                *remote = libc::iovec {
                    iov_base: addr as *mut libc::c_void,
                    iov_len: piece.iov_len,
                };
                *local = piece;
                count += 1;
            }
            if count == 0 {
                return (moved, None);
            }

            // SAFETY: the local `iovec`s point into the buffers of the pieces, which live as long
            // as `'a`, and which a read may write and a write only reads, see `Local`.
            let result = Errno::result(unsafe {
                match L::DIRECTION {
                    Direction::Read => libc::process_vm_readv(
                        self.tid,
                        local.as_ptr(),
                        count as libc::c_ulong,
                        remote.as_ptr(),
                        count as libc::c_ulong,
                        0,
                    ),
                    Direction::Write => libc::process_vm_writev(
                        self.tid,
                        local.as_ptr(),
                        count as libc::c_ulong,
                        remote.as_ptr(),
                        count as libc::c_ulong,
                        0,
                    ),
                }
            });
            let mut left = match result {
                Ok(0) => return (moved, Some(Errno::EFAULT.into())),
                Ok(done) => done as usize,
                Err(errno) => return (moved, Some(errno.into())),
            };

            // After a short transfer, the next call starts at the byte that stopped it, and fails.
            moved += left;
            let mut done = 0;
            for (local, remote) in local.iter_mut().zip(&mut remote).take(count) {
                if left < local.iov_len {
                    local.iov_base = local.iov_base.cast::<u8>().wrapping_add(left).cast();
                    local.iov_len -= left;
                    remote.iov_base = remote.iov_base.cast::<u8>().wrapping_add(left).cast();
                    remote.iov_len -= left;
                    break;
                }
                left -= local.iov_len;
                done += 1;
            }
            local.copy_within(done..count, 0);
            remote.copy_within(done..count, 0);
            count -= done;
        }
    }

    /// Writes all the bytes.
    pub fn write(&self, addr: u64, data: &[u8]) -> io::Result<()> {
        let mut rest = data;
        let mut target = addr;
        while !rest.is_empty() {
            let remote = RemoteIoVec {
                base: target as usize,
                len: rest.len(),
            };
            let written =
                process_vm_writev(Pid::from_raw(self.tid), &[IoSlice::new(rest)], &[remote])?;
            if written == 0 {
                return Err(Errno::EFAULT.into());
            }
            rest = rest.get(written..).unwrap_or_default();
            target = offset(target, written)?;
        }

        Ok(())
    }

    /// Writes a plain-old-data value, such as a libc struct.
    pub fn write_value<T: Copy>(&self, addr: u64, value: &T) -> io::Result<()> {
        self.write(addr, sys::as_bytes(value))
    }

    /// Writes a socket address like the kernel does for `getpeername`, `recvfrom` and the like
    /// (`move_addr_to_user`): `*len_addr` holds the size of the buffer at `addr`, which gets as
    /// much of `encoded` as fits, and then the full length of `encoded`, so that the program can
    /// tell that the address was truncated.
    ///
    /// Fails as the kernel does. It fails with `EFAULT` when either address isn't writable, for
    /// example because it's NULL, except for `addr` when nothing is written there. It fails with
    /// `EINVAL` when the size is negative, because the kernel reads the size as an `int`.
    pub fn write_sockaddr(&self, addr: u64, len_addr: u64, encoded: &[u8]) -> io::Result<()> {
        let capacity: libc::c_int = self.read_value(len_addr)?;
        let capacity = usize::try_from(capacity).map_err(|_| io::Error::from(Errno::EINVAL))?;
        let fitting = encoded.get(..capacity).unwrap_or(encoded);
        if !fitting.is_empty() {
            self.write(addr, fitting)?;
        }

        self.write_value(len_addr, &(encoded.len() as libc::socklen_t))
    }
}
