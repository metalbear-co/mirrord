//! `sendfile`, `splice` and `copy_file_range` with a dummy on either side.

use std::{
    io::{self, IoSlice},
    os::fd::{AsFd, OwnedFd, RawFd},
    rc::Rc,
    sync::Arc,
};

use bytes::{Bytes, BytesMut};
use itertools::Itertools;
use mirrord_protocol::file::{MetadataInternal, SeekFromInternal};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, SpliceFFlags, fcntl, tee},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::stat::fstat,
    unistd::{Whence, lseek},
};
use rustix::{
    io::{ReadWriteFlags, pwritev2},
    process::{Pid, PidfdFlags, pidfd_open},
};
use tokio::io::Interest;

use crate::{
    supervisor::{
        Call, CallError, CallResult, Reply, blocking, memory::max_rw_count, notify::Response,
        wait::wait_ready,
    },
    sys,
};

use super::{CHUNK, Dummy, Remote};

/// The program's local descriptor in a copy.
struct Local {
    /// The supervisor's copy of the program's descriptor, which the reads and writes of a file on
    /// the blocking pool share (see [`Self::read`]).
    fd: Arc<OwnedFd>,

    /// The explicit offset of a regular file, [`None`] for the description's own offset.
    offset: Option<i64>,

    /// Whether to fail with `EAGAIN` instead of waiting.
    nonblocking: bool,

    /// Whether the reads and writes never wait for readiness, as on regular files and block
    /// devices.
    seekable: bool,

    /// Whether the descriptor is a pipe, whose data a copy consumes only once the destination has
    /// taken it (see [`Self::peek`]).
    pipe: bool,

    /// The supervisor's pipe that [`Self::peek`] copies a pipe's data into, as `(read end, write
    /// end)`, once it's needed.
    peek_pipe: Option<(io::PipeReader, io::PipeWriter)>,

    /// The buffer that [`Self::read`] reads each chunk into. A chunk shares the buffer until the
    /// copy drops the chunk, and the next read then reuses the buffer. So a copy allocates one
    /// buffer rather than one per chunk, which matters because musl's allocator, which the
    /// supervisor of `mirrord container` uses, maps a fresh buffer of this size for each
    /// allocation.
    buf: BytesMut,

    /// The buffer that [`Self::commit`] consumes a pipe's data into, which each chunk reuses like
    /// [`Self::buf`].
    consumed: Vec<u8>,
}

impl Local {
    /// Takes the program's descriptor in the argument at the index `fd_arg`.
    ///
    /// Fails as the kernel does when the syscall doesn't take the descriptor's kind, or, for the
    /// `destination`, its `O_APPEND`. `splice_nonblock` is the `SPLICE_F_NONBLOCK` of `splice`.
    async fn new(
        call: &Call,
        fd_arg: usize,
        offset: Option<i64>,
        destination: bool,
        splice_nonblock: bool,
    ) -> CallResult<Self> {
        let nr = call.notif.nr;
        let fd = Arc::new(call.take_fd(call.arg(fd_arg) as RawFd)?);

        // The `stat` of a file asks its filesystem (see `blocking`).
        let stat = {
            let fd = fd.clone();
            blocking(move || Ok(fstat(&fd)?)).await?
        };
        let kind = stat.st_mode & libc::S_IFMT;
        let status = fcntl(&fd, FcntlArg::F_GETFL).map_err(io::Error::from)?;
        let status = OFlag::from_bits_retain(status);

        if nr == libc::SYS_splice && kind != libc::S_IFIFO {
            return Err(Errno::EINVAL.into());
        }
        if nr == libc::SYS_splice && offset.is_some() {
            return Err(Errno::ESPIPE.into());
        }
        // `sendfile` into a dummy, which is a regular file in the kernel, reads only from a
        // regular file or a block device, as in the kernel's `splice_direct_to_actor`. An offset
        // fails first on a pipe or a socket, which can't take one.
        if nr == libc::SYS_sendfile
            && !destination
            && kind != libc::S_IFREG
            && kind != libc::S_IFBLK
        {
            let pipe_or_socket = kind == libc::S_IFIFO || kind == libc::S_IFSOCK;
            let errno = if offset.is_some() && pipe_or_socket {
                Errno::ESPIPE
            } else {
                Errno::EINVAL
            };
            return Err(errno.into());
        }
        // `copy_file_range` takes only regular files, as in the kernel. Programs rely on its error:
        // Go's `io.Copy`, for example, then falls back to `read` and `write`.
        if nr == libc::SYS_copy_file_range && kind != libc::S_IFREG {
            let errno = if kind == libc::S_IFDIR {
                Errno::EISDIR
            } else {
                Errno::EINVAL
            };
            return Err(errno.into());
        }
        // As in the kernel, and as `Call::check_dummies` does for a dummy, a copy to an `O_APPEND`
        // description other than a pipe's fails.
        if destination && kind != libc::S_IFIFO && status.contains(OFlag::O_APPEND) {
            let errno = if nr == libc::SYS_copy_file_range {
                Errno::EBADF
            } else {
                Errno::EINVAL
            };
            return Err(errno.into());
        }

        Ok(Self {
            fd,
            offset,
            nonblocking: status.contains(OFlag::O_NONBLOCK) || splice_nonblock,
            seekable: kind == libc::S_IFREG || kind == libc::S_IFBLK,
            pipe: kind == libc::S_IFIFO,
            peek_pipe: None,
            buf: BytesMut::new(),
            consumed: Vec::new(),
        })
    }

    /// Reads up to `len` bytes, waiting for data unless non-blocking. A pipe keeps the data
    /// until [`Self::commit`] consumes it.
    ///
    /// A descriptor that may block reads with `RWF_NOWAIT`, so that the supervisor waits for its
    /// readiness instead. A regular file can't be polled for readiness, and its read waits for its
    /// filesystem, so the file is read on the blocking pool (see [`blocking`]).
    async fn read(&mut self, len: usize) -> io::Result<Bytes> {
        // `reserve` takes back the memory of the last chunk, which was split off the buffer, when
        // the copy has dropped that chunk (see `buf`).
        self.buf.reserve(len);
        if self.pipe {
            return self.peek(len).await;
        }

        // The buffer stays uninitialized, because zeroing up to a chunk for every read costs more
        // than the read itself. The kernel initializes the bytes that it reads.
        loop {
            let offset = self.offset.unwrap_or(-1);
            let result = if self.seekable {
                let fd = self.fd.clone();
                let mut buf = std::mem::take(&mut self.buf);
                let (filled, result) = blocking(move || {
                    let spare = buf.spare_capacity_mut().get_mut(..len).unwrap_or_default();
                    let result = sys::preadv2(fd.as_fd(), spare, offset, 0);
                    Ok((buf, result))
                })
                .await?;
                self.buf = filled;
                result
            } else {
                let spare = self
                    .buf
                    .spare_capacity_mut()
                    .get_mut(..len)
                    .unwrap_or_default();
                sys::preadv2(self.fd.as_fd(), spare, offset, libc::RWF_NOWAIT)
            };

            match result {
                Ok(read) => {
                    // SAFETY: the kernel initialized the `read` bytes that it read.
                    unsafe { self.buf.set_len(read) };
                    self.advance(read);
                    return Ok(self.buf.split().freeze());
                }
                Err(error) => match error.raw_os_error() {
                    Some(libc::EINTR) => {}
                    Some(libc::EAGAIN) if !self.nonblocking => {
                        self.wait(Interest::READABLE).await?
                    }
                    // Some character devices don't support `RWF_NOWAIT`, so they get plain reads.
                    Some(libc::EOPNOTSUPP) if !self.seekable => self.seekable = true,
                    _ => return Err(error),
                },
            }
        }
    }

    /// Copies up to `len` bytes of a pipe, waiting for data unless non-blocking, without
    /// consuming them: `tee` copies them into a pipe of the supervisor's, which the supervisor
    /// reads. So the data that the destination doesn't take stays in the program's pipe, as with
    /// `splice`.
    async fn peek(&mut self, len: usize) -> io::Result<Bytes> {
        if self.peek_pipe.is_none() {
            let (peek_rx, peek_tx) = io::pipe()?;
            // A larger pipe takes a whole chunk in one call, but the default size works too.
            let _ = fcntl(&peek_tx, FcntlArg::F_SETPIPE_SZ(CHUNK as libc::c_int));
            self.peek_pipe = Some((peek_rx, peek_tx));
        }

        loop {
            let (peek_rx, peek_tx) = self.peek_pipe.as_ref().expect("the pipe exists");
            let error = match tee(&self.fd, peek_tx, len, SpliceFFlags::SPLICE_F_NONBLOCK) {
                Ok(teed) => {
                    let spare = self
                        .buf
                        .spare_capacity_mut()
                        .get_mut(..teed)
                        .unwrap_or_default();
                    // The supervisor's pipe holds the `teed` bytes, so one read takes them all
                    // without waiting.
                    let (read, _) = rustix::io::read(peek_rx, spare)?;
                    let read = read.len();
                    // SAFETY: the kernel initialized the `read` bytes that it read.
                    unsafe { self.buf.set_len(read) };
                    return Ok(self.buf.split().freeze());
                }
                Err(error) => error,
            };

            match error {
                Errno::EINTR => {}
                Errno::EAGAIN if !self.nonblocking => self.wait(Interest::READABLE).await?,
                _ => return Err(error.into()),
            }
        }
    }

    /// Consumes the data of a pipe that [`Self::peek`] copied, and that the destination took. The
    /// reads of other descriptors consume their data themselves.
    ///
    /// Another reader of the pipe may have read the data meanwhile (see [`super`]). The supervisor
    /// then consumes other data, which it sees unless the other data is the same.
    fn commit(&mut self, taken: &[u8]) {
        if !self.pipe || taken.is_empty() {
            return;
        }

        self.consumed.clear();
        self.consumed.reserve(taken.len());
        let spare = self
            .consumed
            .spare_capacity_mut()
            .get_mut(..taken.len())
            .unwrap_or_default();
        let read = sys::preadv2(self.fd.as_fd(), spare, -1, libc::RWF_NOWAIT);
        if let Ok(read) = read {
            // SAFETY: the kernel initialized the `read` bytes that it read.
            unsafe { self.consumed.set_len(read) };
        }
        match read {
            Ok(read) if read == taken.len() && self.consumed == taken => {}
            result => tracing::warn!(
                len = taken.len(),
                ?result,
                "another reader took the data of a pipe that was copied to a remote file, so that \
                 reader got the copied data too, and other data was lost"
            ),
        }
    }

    /// Writes as much of `data` as possible, which is all of it unless the descriptor is
    /// non-blocking or a pipe. Fails only if nothing was written. A file is written on the blocking
    /// pool, as in [`Self::read`].
    ///
    /// A write into a full pipe waits for room only while it has written nothing, and returns once
    /// the pipe is full after that, as the kernel's `splice` and `sendfile` into a pipe do. A
    /// thread that copies a file into its own pipe and drains the pipe afterwards relies on that.
    async fn write(&mut self, data: &Bytes) -> io::Result<usize> {
        let mut done = 0;
        while done < data.len() {
            let rest = data.slice(done..);
            // For the file's own offset, rustix takes `u64::MAX`, which is -1 cast.
            let offset = self.offset.unwrap_or(-1) as u64;
            let result = if self.seekable {
                let fd = self.fd.clone();
                blocking(move || {
                    Ok(pwritev2(
                        fd.as_fd(),
                        &[IoSlice::new(&rest)],
                        offset,
                        ReadWriteFlags::empty(),
                    )?)
                })
                .await
            } else {
                pwritev2(
                    self.fd.as_fd(),
                    &[IoSlice::new(&rest)],
                    offset,
                    ReadWriteFlags::NOWAIT,
                )
                .map_err(io::Error::from)
            };

            let error = match result {
                Ok(written) => {
                    done += written;
                    self.advance(written);
                    continue;
                }
                Err(error) => error,
            };

            match error.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EOPNOTSUPP) if !self.seekable => self.seekable = true,
                Some(libc::EAGAIN) if self.pipe && done > 0 => return Ok(done),
                Some(libc::EAGAIN) if !self.nonblocking => {
                    if let Err(error) = self.wait(Interest::WRITABLE).await {
                        return if done > 0 { Ok(done) } else { Err(error) };
                    }
                }
                _ if done > 0 => return Ok(done),
                _ => return Err(error),
            }
        }

        Ok(done)
    }

    /// How many bytes fit into the pipe now, at least 1, or [`None`] when the supervisor can't
    /// tell. This is the pipe's size minus the data in it.
    ///
    /// The kernel keeps a pipe's data in pages, and a page that holds only a few bytes still takes
    /// a page of the pipe's size, so the pipe may take less, and the write is then short.
    fn pipe_room(&self) -> Option<usize> {
        let size = fcntl(&self.fd, FcntlArg::F_GETPIPE_SZ).ok()?;
        let queued = rustix::io::ioctl_fionread(&self.fd).ok()?;
        let room = (size as u64).saturating_sub(queued).max(1);

        Some(room.try_into().unwrap_or(usize::MAX))
    }

    /// Moves the explicit offset past a transfer.
    fn advance(&mut self, len: usize) {
        if let Some(offset) = &mut self.offset {
            *offset += len as i64;
        }
    }

    /// Waits for readiness as long as it takes, because signals don't interrupt the copy (see
    /// [`crate::supervisor::Call::handle_file`]).
    async fn wait(&mut self, interest: Interest) -> io::Result<()> {
        match wait_ready(self.fd.as_fd(), interest).await {
            // The descriptor isn't pollable, so it's a file after all, for example one whose read
            // with `RWF_NOWAIT` met an uncached page.
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                self.seekable = true;
                Ok(())
            }
            result => result,
        }
    }

    /// Moves the description's offset back over the data that was read but not written.
    fn unread(&mut self, len: usize) {
        match &mut self.offset {
            Some(offset) => *offset -= len as i64,
            None if self.pipe => {}
            None if self.seekable => {
                let _ = lseek(&self.fd, -(len as i64), Whence::SeekCur);
            }
            None => tracing::warn!(len, "data copied from a stream to a remote file was lost"),
        }
    }
}

/// One side of a copy.
enum End {
    Remote {
        dummy: Rc<Dummy>,

        /// The explicit offset, [`None`] for the remote cursor.
        offset: Option<u64>,
    },

    Local(Local),
}

impl End {
    /// The dummy, or the program's local descriptor in the argument at the index `fd_arg` (see
    /// [`Local::new`]).
    async fn new(
        call: &Call,
        dummy: Option<Rc<Dummy>>,
        fd_arg: usize,
        offset: Option<i64>,
        destination: bool,
        splice_nonblock: bool,
    ) -> CallResult<Self> {
        Ok(match dummy {
            Some(dummy) => End::Remote {
                dummy,
                offset: offset.map(|offset| offset as u64),
            },
            None => {
                End::Local(Local::new(call, fd_arg, offset, destination, splice_nonblock).await?)
            }
        })
    }

    /// The dummies whose remote cursor the copy uses, in the order of their ids, so that two copies
    /// in opposite directions can't deadlock. Each dummy comes once, because the same dummy may be
    /// on both sides.
    fn cursors<'a>(src: &'a End, dst: &'a End) -> impl Iterator<Item = &'a Rc<Dummy>> {
        [src, dst]
            .into_iter()
            .filter_map(|side| match side {
                End::Remote {
                    dummy,
                    offset: None,
                } => Some(dummy),
                _ => None,
            })
            .sorted_unstable_by_key(|dummy| dummy.id)
            .dedup_by(|first, second| first.id == second.id)
    }
}

impl Call {
    /// Reads the `loff_t *` argument at `addr`, [`None`] for NULL.
    fn read_offset(&self, addr: u64) -> CallResult<Option<i64>> {
        if addr == 0 {
            return Ok(None);
        }

        let offset: i64 = self.mem.read_value(addr)?;
        self.ensure_valid()?;
        if offset < 0 {
            return Err(Errno::EINVAL.into());
        }

        Ok(Some(offset))
    }

    /// Sends `SIGPIPE` to the trapped thread through a pidfd, so that a thread whose tid was
    /// reused never gets it (see [`Call::ensure_valid`]).
    fn send_sigpipe(&self) -> CallResult<()> {
        let tid = Pid::from_raw(self.notif.tid).ok_or(Errno::ESRCH)?;
        let pidfd = pidfd_open(tid, PidfdFlags::from_bits_retain(libc::PIDFD_THREAD))?;
        self.ensure_valid()?;
        sys::pidfd_send_signal(pidfd.as_fd(), libc::SIGPIPE)?;

        Ok(())
    }

    /// Fails as the kernel does for the dummies that the syscall doesn't take.
    fn check_dummies(&self, src: Option<&Dummy>, dst: Option<&Dummy>) -> CallResult<()> {
        let nr = self.notif.nr;
        if nr == libc::SYS_splice && src.is_some() && dst.is_some() {
            // Neither side is a pipe.
            return Err(Errno::EINVAL.into());
        }
        if [src, dst]
            .into_iter()
            .flatten()
            .any(|dummy| dummy.dir.is_some())
        {
            let errno = if nr == libc::SYS_copy_file_range {
                Errno::EISDIR
            } else {
                Errno::EINVAL
            };
            return Err(errno.into());
        }
        if src.is_some_and(|dummy| !dummy.readable()) || dst.is_some_and(|dummy| !dummy.writable())
        {
            return Err(Errno::EBADF.into());
        }
        // As in the kernel, a copy to an `O_APPEND` description fails.
        if dst.is_some_and(|dummy| dummy.appends()) {
            let errno = if nr == libc::SYS_copy_file_range {
                Errno::EBADF
            } else {
                Errno::EINVAL
            };
            return Err(errno.into());
        }

        Ok(())
    }
}

impl Remote {
    /// `sendfile`, `splice` and `copy_file_range` with a dummy on either side (see
    /// [`Self::copy_data`]).
    pub(super) async fn copy(
        &self,
        call: &Call,
        src: Option<Rc<Dummy>>,
        dst: Option<Rc<Dummy>>,
    ) -> CallResult<Reply> {
        let nr = call.notif.nr;
        let arg = |i| call.arg(i);
        // (source fd, source offset pointer, destination fd, destination offset pointer, length)
        let (src_fd, src_off, dst_fd, dst_off, len) = match nr {
            libc::SYS_sendfile => (1, arg(2), 0, 0, arg(3)),
            _ => (0, arg(1), 2, arg(3), arg(4)),
        };
        let flags = arg(5) as u32;
        if nr == libc::SYS_copy_file_range && flags != 0 {
            return Err(Errno::EINVAL.into());
        }

        let len = (len as usize).min(max_rw_count());
        let src_offset = call.read_offset(src_off)?;
        let dst_offset = call.read_offset(dst_off)?;
        call.check_dummies(src.as_deref(), dst.as_deref())?;

        let splice_nonblock = nr == libc::SYS_splice && flags & libc::SPLICE_F_NONBLOCK != 0;
        let mut src = End::new(call, src, src_fd, src_offset, false, splice_nonblock).await?;
        let mut dst = End::new(call, dst, dst_fd, dst_offset, true, splice_nonblock).await?;

        // The copy holds the remote cursors that it uses until it's done.
        let done = {
            // The locks borrow the dummies while the copy changes `src` and `dst`, so the copy
            // holds the dummies itself too.
            let cursors = End::cursors(&src, &dst).cloned().collect_vec();
            let mut locks = Vec::with_capacity(cursors.len());
            for dummy in &cursors {
                locks.push(dummy.cursor.lock().await);
            }

            if nr == libc::SYS_copy_file_range
                && let End::Remote {
                    dummy: src_dummy,
                    offset: src_offset,
                } = &src
                && let End::Remote {
                    dummy: dst_dummy,
                    offset: dst_offset,
                } = &dst
            {
                self.check_overlap((src_dummy, *src_offset), (dst_dummy, *dst_offset), len)
                    .await?;
            }

            let copied = self.copy_data(&mut src, &mut dst, len).await;
            // A write to a pipe or a socket whose reader is gone fails with `EPIPE`, and the
            // kernel sends `SIGPIPE` to the writing thread too. The supervisor ignores `SIGPIPE`,
            // so it sends the signal to the program's thread itself, which gets it right after
            // the reply.
            if let End::Local(..) = dst
                && let Err(error) = &copied
                && error.raw_os_error() == Some(libc::EPIPE)
                && let Err(error) = call.send_sigpipe()
            {
                tracing::debug!(%error, "failed to send `SIGPIPE` after a copy");
            }
            copied?
        };

        let writes = [(src_off, src_offset), (dst_off, dst_offset)]
            .into_iter()
            .filter_map(|(addr, start)| Some((addr, (start? + done as i64).to_ne_bytes().to_vec())))
            .collect();

        Ok(Reply {
            response: Response::Return(done as i64),
            writes,
        })
    }

    /// Copies up to `len` bytes in [`CHUNK`]s. Stops at the end of the source, when a
    /// non-blocking destination takes less, or when a pipe is full after the copy has written
    /// something (see [`Local::write`]). When the destination takes less than the copy read, the
    /// copy moves the source's position back over the rest, if the source has a position. Fails
    /// only if nothing was copied.
    ///
    /// A copy into a pipe reads only as much as fits into the pipe, as the kernel's
    /// `splice_file_to_pipe` does. Otherwise a copy from a remote file into a pipe that a slower
    /// reader drains would fetch a whole chunk from the remote for each pipe's worth that it
    /// delivers, and seek the remote file back over the rest.
    async fn copy_data(&self, src: &mut End, dst: &mut End, len: usize) -> CallResult<usize> {
        let mut done = 0;
        while done < len {
            let mut want = CHUNK.min(len - done);

            if let End::Local(local) = dst
                && (local.pipe || !local.seekable)
            {
                // One poll tells both whether the destination has room and whether a pipe has lost
                // its readers, which the kernel reports with `POLLERR` whatever events the poll
                // asks for.
                let mut pollfds = [PollFd::new(local.fd.as_fd(), PollFlags::POLLOUT)];
                let polled = poll(&mut pollfds, PollTimeout::ZERO);
                let [pollfd] = pollfds;
                let revents = polled
                    .ok()
                    .and(pollfd.revents())
                    .unwrap_or(PollFlags::empty());

                // A copy into a pipe without readers fails with `EPIPE` before it reads, even when
                // the pipe is full and the copy non-blocking, as in the kernel's `wait_for_space`.
                // The caller then sends `SIGPIPE`.
                if local.pipe && revents.contains(PollFlags::POLLERR) {
                    if done == 0 {
                        return Err(Errno::EPIPE.into());
                    }
                    break;
                }

                if !local.seekable && !revents.contains(PollFlags::POLLOUT) {
                    // A full local destination ends a non-blocking copy, and it ends a copy into a
                    // pipe once the copy has written something. The copy then reads nothing that
                    // it couldn't write.
                    if local.nonblocking || (local.pipe && done > 0) {
                        if done == 0 {
                            return Err(Errno::EAGAIN.into());
                        }
                        break;
                    }

                    // A blocking copy waits for room in a pipe before it reads, as in the kernel,
                    // to learn how much fits. Nothing was copied yet, so a failure fails the copy.
                    if local.pipe {
                        local.wait(Interest::WRITABLE).await?;
                    }
                }
            }

            if let End::Local(local) = dst
                && local.pipe
                && let Some(room) = local.pipe_room()
            {
                want = want.min(room);
            }

            let data = match src {
                End::Remote { dummy, offset } => {
                    let offset = offset.map(|offset| offset + done as u64);
                    self.read_once(dummy, offset, want).await
                }
                End::Local(local) => local.read(want).await.map_err(CallError::from),
            };
            let data = match data {
                Ok(data) => data,
                Err(error) if done == 0 => return Err(error),
                Err(_) => break,
            };

            if data.is_empty() {
                break;
            }

            let written = match dst {
                End::Remote { dummy, offset } => {
                    let offset = offset.map(|offset| offset + done as u64);
                    self.write_remote(dummy, offset, &data).await
                }
                End::Local(local) => local.write(&data).await.map_err(CallError::from),
            };
            let written = match written {
                Ok(written) => written,
                Err(error) => {
                    self.unread(src, data.len()).await;
                    if done == 0 {
                        return Err(error);
                    }
                    break;
                }
            };

            if let End::Local(local) = src {
                local.commit(&data.slice(..written));
            }

            done += written;
            if written < data.len() {
                self.unread(src, data.len() - written).await;
                break;
            }
            if data.len() < want {
                break;
            }
        }

        Ok(done)
    }

    /// Fails with `EINVAL`, as the kernel does, when a `copy_file_range` within one remote file
    /// would write into the range that it reads, which a copy in chunks would read again after it
    /// wrote it. Each side is a `(dummy, offset)`, with the offset [`None`] for the cursor, which
    /// the caller holds.
    ///
    /// The dummies may stand for the same remote file through different remote descriptors, so
    /// their device and inode decide, as in the kernel's `generic_copy_file_checks`. The kernel
    /// also looks only at the part of the range that the source holds.
    async fn check_overlap(
        &self,
        (src, src_offset): (&Dummy, Option<u64>),
        (dst, dst_offset): (&Dummy, Option<u64>),
        len: usize,
    ) -> CallResult<()> {
        let (src_metadata, dst_metadata) =
            futures::try_join!(self.metadata(src), self.metadata(dst))?;
        let identity = |metadata: &MetadataInternal| (metadata.device_id, metadata.inode);
        if identity(&src_metadata) != identity(&dst_metadata) {
            return Ok(());
        }

        let position = async |dummy, offset| match offset {
            Some(offset) => Ok(offset),
            None => self.seek(dummy, SeekFromInternal::Current(0)).await,
        };
        let src_position = position(src, src_offset).await?;
        let dst_position = position(dst, dst_offset).await?;

        let len = (len as u64).min(src_metadata.size.saturating_sub(src_position));
        if dst_position.saturating_add(len) > src_position
            && dst_position < src_position.saturating_add(len)
        {
            return Err(Errno::EINVAL.into());
        }

        Ok(())
    }

    /// Writes all of `data` to the remote file, at `offset` or at the cursor, which the caller
    /// holds. Fails only if nothing was written.
    async fn write_remote(
        &self,
        dummy: &Dummy,
        offset: Option<u64>,
        data: &Bytes,
    ) -> CallResult<usize> {
        let mut written = 0;
        while written < data.len() {
            let bytes = data.slice(written..(written + CHUNK).min(data.len()));
            let len = bytes.len();
            let offset = offset.map(|offset| offset + written as u64);

            match self.write_once(dummy, offset, bytes).await {
                Ok(n) => {
                    written += n;
                    if n < len {
                        break;
                    }
                }
                Err(error) if written == 0 => return Err(error),
                Err(_) => break,
            }
        }

        Ok(written)
    }

    /// Moves the source's position back over the `len` bytes that were read but not copied.
    async fn unread(&self, src: &mut End, len: usize) {
        match src {
            End::Remote {
                offset: Some(_), ..
            } => {}
            End::Remote {
                dummy,
                offset: None,
            } => {
                let seek_from = SeekFromInternal::Current(-(len as i64));
                if let Err(error) = self.seek(dummy, seek_from).await {
                    tracing::warn!(%error, "failed to rewind a remote file after a short copy");
                }
            }
            End::Local(local) => local.unread(len),
        }
    }
}
