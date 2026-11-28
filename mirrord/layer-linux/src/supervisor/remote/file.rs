//! The reads, writes, seeks, stats and mappings of file dummies.

use std::{collections::VecDeque, os::unix::fs::FileExt};

use bytes::Bytes;
use futures::{FutureExt, StreamExt, stream};
use mirrord_protocol::{
    Payload,
    file::{
        MetadataInternal, ReadFileRequest, ReadLimitedFileRequest, SeekFileRequest,
        SeekFromInternal, WriteFileRequest, WriteLimitedFileRequest, XstatRequest,
    },
};
use nix::errno::Errno;

use crate::{
    supervisor::{
        Call, CallError, CallResult, Reply,
        convert::{to_stat, to_statx},
        memory::{Segments, UIO_MAXIOV, scatter_chunks, total_len},
        notify::Response,
    },
    sys,
};

use super::{CHUNK, Dummy, MAX_READ, Remote};

#[cfg(test)]
mod tests;

/// The arguments of a syscall like `read` or `write`: `read` and `write`, `pread64` and
/// `pwrite64`, `readv` and `writev`, `preadv` and `pwritev`, or `preadv2` and `pwritev2`.
pub(super) struct RwArgs {
    pub(super) segments: Segments,

    /// The file offset, [`None`] for the cursor.
    pub(super) offset: Option<u64>,

    /// The `RWF_*` flags of `preadv2` and `pwritev2`, 0 for the other syscalls.
    pub(super) flags: i32,
}

impl RwArgs {
    /// Decodes the arguments of a syscall like `read` or `write`. The `iovec`s of the vectored
    /// syscalls come from the program's memory.
    pub(super) fn decode(call: &Call) -> CallResult<Self> {
        let arg = |i| call.arg(i);
        let nr = call.notif.nr;
        // A file offset argument (`loff_t`) fails with `EINVAL` if it's negative.
        let offset = |raw: u64| {
            if (raw as i64) < 0 {
                Err(Errno::EINVAL)
            } else {
                Ok(raw)
            }
        };

        let (segments, offset) = match nr {
            libc::SYS_read | libc::SYS_write => (vec![(arg(1), arg(2) as usize)], None),
            libc::SYS_pread64 | libc::SYS_pwrite64 => {
                (vec![(arg(1), arg(2) as usize)], Some(offset(arg(3))?))
            }
            _ => {
                let count = arg(2) as u32 as usize;
                if count > UIO_MAXIOV {
                    return Err(Errno::EINVAL.into());
                }
                let segments = call.mem.read_iovecs(arg(1), count)?;
                call.ensure_valid()?;

                let offset = match nr {
                    libc::SYS_readv | libc::SYS_writev => None,
                    libc::SYS_preadv2 | libc::SYS_pwritev2 if arg(3) as i64 == -1 => None,
                    _ => Some(offset(arg(3))?),
                };
                (segments, offset)
            }
        };

        // The kernel checks the `RWF_*` flags of `preadv2` and `pwritev2` before any I/O. The
        // writes honor `RWF_APPEND` and `RWF_NOAPPEND` (see `Remote::append`). `RWF_HIPRI`, a
        // polling hint, `RWF_DSYNC` and `RWF_SYNC` succeed and do nothing, because the protocol
        // has no request that syncs a remote file, which is also why `fsync` of a dummy does
        // nothing. The other flags fail with `EOPNOTSUPP`, which the kernel returns for a file
        // that doesn't support them: `RWF_NOWAIT`, because every remote request may wait,
        // `RWF_ATOMIC`, `RWF_DONTCACHE`, and the unknown flags.
        let flags = match nr {
            libc::SYS_preadv2 | libc::SYS_pwritev2 => arg(5) as i32,
            _ => 0,
        };
        let supported = libc::RWF_HIPRI
            | libc::RWF_DSYNC
            | libc::RWF_SYNC
            | libc::RWF_APPEND
            | libc::RWF_NOAPPEND;
        if flags & !supported != 0 {
            return Err(Errno::EOPNOTSUPP.into());
        }

        Ok(Self {
            segments,
            offset,
            flags,
        })
    }
}

impl Remote {
    /// `read`, `pread`, `readv` and the like, at `offset` or at the remote cursor.
    ///
    /// The read writes the data into the program's memory itself while it still holds the cursor,
    /// rather than leaving it to the [`Reply`]. When a buffer is partly unmapped, the program then
    /// gets the bytes up to the unmapped part, and the cursor moves back over the bytes that the
    /// program didn't get, as in the kernel, which moves the offset only by what it copied.
    pub(super) async fn read(
        &self,
        call: &Call,
        dummy: &Dummy,
        offset: Option<u64>,
        segments: Segments,
    ) -> CallResult<Reply> {
        if !dummy.readable() {
            return Err(Errno::EBADF.into());
        }
        if dummy.dir.is_some() {
            return Err(Errno::EISDIR.into());
        }

        let total = total_len(&segments)?.min(MAX_READ);
        let _cursor = match offset {
            None => Some(dummy.cursor.lock().await),
            Some(_) => None,
        };
        let chunks = self.read_remote(dummy, offset, total).await?;
        let read: usize = chunks.iter().map(Bytes::len).sum();

        let parts = scatter_chunks(&segments, &chunks);
        // The tid could have been reused.
        call.ensure_valid()?;
        let delivered = call.mem.write_parts(parts);

        if delivered < read && offset.is_none() {
            let back = SeekFromInternal::Current(-((read - delivered) as i64));
            if let Err(error) = self.seek(dummy, back).await {
                tracing::warn!(%error, "failed to move a remote cursor back after a short read");
            }
        }
        if delivered == 0 && read > 0 {
            return Err(Errno::EFAULT.into());
        }

        Ok(Response::Return(delivered as i64).into())
    }

    /// Reads up to `total` bytes in [`CHUNK`]s, until the end of the file, and returns the chunks.
    /// When the remote fails after the first chunk, the read is short. The caller holds the cursor
    /// lock if `offset` is [`None`].
    ///
    /// The first chunk is requested alone, because most reads end with it. At an offset, the next
    /// chunks are requested together, because their offsets are known. At the cursor, each chunk
    /// waits for the one before, because the intproxy's buffer of a read-only file follows the
    /// cursor one read at a time.
    pub(super) async fn read_remote(
        &self,
        dummy: &Dummy,
        offset: Option<u64>,
        total: usize,
    ) -> CallResult<Vec<Bytes>> {
        if total == 0 {
            return Ok(Vec::new());
        }

        let want = CHUNK.min(total);
        let first = self.read_once(dummy, offset, want).await?;
        let mut done = first.len();
        let mut chunks = vec![first];
        if done < want {
            return Ok(chunks);
        }

        match offset {
            Some(offset) => {
                let mut rest = stream::iter((done..total).step_by(CHUNK))
                    .map(|start| {
                        let want = CHUNK.min(total - start);
                        let read = self.read_once(dummy, Some(offset + start as u64), want);
                        read.map(move |result| (want, result))
                    })
                    .buffered(MAX_READ / CHUNK);
                while let Some((want, result)) = rest.next().await
                    && push_chunk(&mut chunks, want, result)
                {}
            }
            None => {
                while done < total {
                    let want = CHUNK.min(total - done);
                    let result = self.read_once(dummy, None, want).await;
                    done += result.as_ref().map_or(0, Bytes::len);
                    if !push_chunk(&mut chunks, want, result) {
                        break;
                    }
                }
            }
        }

        Ok(chunks)
    }

    /// Sends one remote read request of up to `len` bytes, at `offset` or at the cursor, which the
    /// caller holds.
    pub(super) async fn read_once(
        &self,
        dummy: &Dummy,
        offset: Option<u64>,
        len: usize,
    ) -> CallResult<Bytes> {
        let remote_fd = dummy.file.fd;
        let buffer_size = len as u64;
        let response = match offset {
            Some(start_from) => {
                self.request(ReadLimitedFileRequest {
                    remote_fd,
                    buffer_size,
                    start_from,
                })
                .await?
            }
            None => {
                self.request(ReadFileRequest {
                    remote_fd,
                    buffer_size,
                })
                .await?
            }
        };

        let bytes = response.bytes.0;

        Ok(bytes.slice(..bytes.len().min(len)))
    }

    /// `write`, `pwrite`, `writev` and the like, at `offset` or at the remote cursor.
    ///
    /// The write writes everything in [`CHUNK`]s, unless the memory or the remote fails, or the
    /// write appends. After a failure, it returns the count written so far, or the error if it
    /// wrote nothing. An appending write writes only the first chunk (see the module's docs).
    pub(super) async fn write(
        &self,
        call: &Call,
        dummy: &Dummy,
        RwArgs {
            segments,
            offset,
            flags,
        }: RwArgs,
    ) -> CallResult<Reply> {
        if !dummy.writable() || dummy.dir.is_some() {
            return Err(Errno::EBADF.into());
        }

        let total = total_len(&segments)?;
        let _cursor = match offset {
            None => Some(dummy.cursor.lock().await),
            Some(_) => None,
        };

        if total == 0 {
            return Ok(Response::Return(0).into());
        }

        // The write appends with `O_APPEND` as it's set on the program's description now, or with
        // the `RWF_*` flags of `pwritev2`, which override it. `RWF_APPEND` appends, and
        // `RWF_NOAPPEND` doesn't append unless `RWF_APPEND` is set too, as in the kernel. A
        // remote file that the program opened with `O_APPEND` appends every write anyway (see
        // `Self::append`).
        let appends =
            flags & libc::RWF_APPEND != 0 || (flags & libc::RWF_NOAPPEND == 0 && dummy.appends());
        let offset = self.append(dummy, offset, appends).await?;

        let mut segments: VecDeque<_> = segments.into();
        let mut written = 0usize;
        let stopped = |written: usize, error: CallError| -> CallResult<Reply> {
            if written == 0 {
                Err(error)
            } else {
                Ok(Response::Return(written as i64).into())
            }
        };

        while written < total {
            let want = CHUNK.min(total - written);
            let chunk = take_front(&mut segments, want);
            let bytes = match call.mem.read_segments(&chunk) {
                Ok(bytes) => bytes,
                Err(error) => return stopped(written, error.into()),
            };
            // The tid could have been reused.
            call.ensure_valid()?;

            // Fewer bytes than wanted come from a buffer that is partly unmapped, which ends the
            // write, as in the kernel.
            let len = bytes.len();
            let offset = offset.map(|offset| offset + written as u64);
            match self.write_once(dummy, offset, bytes.into()).await {
                Ok(n) => {
                    written += n;
                    if n < len || len < want || appends || dummy.remote_appends() {
                        break;
                    }
                }
                Err(error) => return stopped(written, error),
            }
        }

        Ok(Response::Return(written as i64).into())
    }

    /// Sends one remote write request, at `offset` or at the cursor, which the caller holds.
    /// Returns the count written.
    pub(super) async fn write_once(
        &self,
        dummy: &Dummy,
        offset: Option<u64>,
        bytes: Bytes,
    ) -> CallResult<usize> {
        let remote_fd = dummy.file.fd;
        let len = bytes.len();
        let write_bytes = Payload(bytes);

        let response = match offset {
            Some(start_from) => {
                self.request(WriteLimitedFileRequest {
                    remote_fd,
                    start_from,
                    write_bytes,
                })
                .await?
            }
            None => {
                self.request(WriteFileRequest {
                    fd: remote_fd,
                    write_bytes,
                })
                .await?
            }
        };

        Ok((response.written_amount as usize).min(len))
    }

    pub(super) async fn lseek(&self, dummy: &Dummy, offset: i64, whence: i32) -> CallResult<i64> {
        if let Some(dir) = &dummy.dir {
            return self.lseek_dir(dummy, dir, offset, whence).await;
        }

        let _cursor = dummy.cursor.lock().await;
        let seek_from = match whence {
            libc::SEEK_SET if offset < 0 => return Err(Errno::EINVAL.into()),
            libc::SEEK_SET => SeekFromInternal::Start(offset as u64),
            libc::SEEK_CUR => SeekFromInternal::Current(offset),
            libc::SEEK_END => SeekFromInternal::End(offset),
            libc::SEEK_DATA | libc::SEEK_HOLE => {
                // The supervisor knows no holes, so the file is data up to its end, and then a
                // hole.
                let size = self.metadata(dummy).await?.size as i64;
                if offset < 0 || offset >= size {
                    return Err(Errno::ENXIO.into());
                }
                SeekFromInternal::Start(if whence == libc::SEEK_DATA {
                    offset
                } else {
                    size
                } as u64)
            }
            _ => return Err(Errno::EINVAL.into()),
        };

        Ok(self.seek(dummy, seek_from).await? as i64)
    }

    /// Moves the remote cursor, which the caller holds. Returns the new offset.
    pub(super) async fn seek(&self, dummy: &Dummy, seek_from: SeekFromInternal) -> CallResult<u64> {
        let response = self
            .request(SeekFileRequest {
                fd: dummy.file.fd,
                seek_from,
            })
            .await?;

        Ok(response.result_offset)
    }

    /// Prepares a write that `appends`, because of `O_APPEND` as it's set on the program's
    /// description now, or because of the `RWF_*` flags of `pwritev2`, which override it.
    ///
    /// For a write at the cursor, which the caller holds, this moves the cursor to the end. For a
    /// write at an offset, it returns the end as the offset, because `pwrite` appends too on
    /// Linux. For a write that doesn't append, it returns `offset` as it is.
    ///
    /// A remote file that the program opened with `O_APPEND` appends every write itself, even at
    /// an offset, so its writes need no other request (see the module's docs).
    async fn append(
        &self,
        dummy: &Dummy,
        offset: Option<u64>,
        appends: bool,
    ) -> CallResult<Option<u64>> {
        if !appends || dummy.remote_appends() {
            return Ok(offset);
        }

        match offset {
            Some(_) => Ok(Some(self.metadata(dummy).await?.size)),
            None => {
                self.seek(dummy, SeekFromInternal::End(0)).await?;
                Ok(None)
            }
        }
    }

    pub(super) async fn metadata(&self, dummy: &Dummy) -> CallResult<MetadataInternal> {
        let response = self
            .request(XstatRequest {
                path: None,
                fd: Some(dummy.file.fd),
                follow_symlink: true,
            })
            .await?;

        Ok(response.metadata)
    }

    /// `fstat`, or `statx` with its mask, into the program's `buf`.
    pub(super) async fn stat(
        &self,
        dummy: &Dummy,
        buf: u64,
        statx_mask: Option<u32>,
    ) -> CallResult<Reply> {
        let metadata = self.metadata(dummy).await?;
        let bytes = match statx_mask {
            None => sys::as_bytes(&to_stat(&metadata)).to_vec(),
            Some(mask) if mask & libc::STATX__RESERVED as u32 != 0 => {
                return Err(Errno::EINVAL.into());
            }
            Some(_) => sys::as_bytes(&to_statx(&metadata)).to_vec(),
        };

        Ok(Reply {
            response: Response::Return(0),
            writes: vec![(buf, bytes)],
        })
    }

    /// Fills the mapped range of the memfd with the remote content, and then leaves the `mmap`
    /// to the kernel. The chunks of the range are requested together, [`MAX_READ`] at most.
    pub(super) async fn mmap(&self, call: &Call, dummy: &Dummy) -> CallResult<Reply> {
        let (len, prot, flags, offset) = (
            call.arg(1),
            call.arg(2) as i32,
            call.arg(3) as i32,
            call.arg(5),
        );
        if dummy.dir.is_some() {
            return Err(Errno::ENODEV.into());
        }
        if !dummy.readable() {
            return Err(Errno::EACCES.into());
        }

        // A shared mapping of a writable dummy fails even without `PROT_WRITE`, see the module's
        // docs.
        let shared = matches!(flags & 0x0f, libc::MAP_SHARED | libc::MAP_SHARED_VALIDATE);
        if shared && (prot & libc::PROT_WRITE != 0 || dummy.writable()) {
            return Err(Errno::ENODEV.into());
        }

        let size = self.metadata(dummy).await?.size;
        let anchor = &dummy.anchor;
        if anchor.metadata()?.len() != size {
            anchor.set_len(size)?;
        }
        let end = offset.saturating_add(len).min(size);

        let mut chunks = stream::iter((offset..end).step_by(CHUNK))
            .map(|position| {
                let want = CHUNK.min((end - position) as usize);
                let read = self.read_once(dummy, Some(position), want);
                read.map(move |result| (position, result))
            })
            .buffered(MAX_READ / CHUNK);
        while let Some((position, bytes)) = chunks.next().await {
            let bytes = bytes?;
            if bytes.is_empty() {
                break;
            }

            anchor.write_all_at(&bytes, position)?;
        }

        Ok(Response::Continue.into())
    }
}

/// Adds a chunk that a read returned to `chunks`, and returns whether the read continues, which it
/// does when the chunk was as long as wanted. A failed request ends the read short.
fn push_chunk(chunks: &mut Vec<Bytes>, want: usize, result: CallResult<Bytes>) -> bool {
    match result {
        Ok(bytes) => {
            let full = bytes.len() == want;
            chunks.push(bytes);
            full
        }
        Err(error) => {
            tracing::debug!(%error, "short remote read");
            false
        }
    }
}

/// Takes up to `max` bytes off the front of the segments.
fn take_front(segments: &mut VecDeque<(u64, usize)>, max: usize) -> Segments {
    let mut taken = Vec::new();
    let mut left = max;
    while left > 0 {
        let Some((addr, len)) = segments.pop_front() else {
            break;
        };
        if len > left {
            taken.push((addr, left));
            segments.push_front((addr + left as u64, len - left));
            break;
        }
        if len > 0 {
            taken.push((addr, len));
        }
        left -= len;
    }

    taken
}
