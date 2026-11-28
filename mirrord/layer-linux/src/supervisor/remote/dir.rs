//! Directory dummies: `getdents`, and `lseek` for `rewinddir` and `seekdir`.
//!
//! The entries come one at a time with `ReadDirRequest`, which the `LD_PRELOAD` layer sends for
//! `readdir`, so the intproxy serves them as it serves that layer: it fetches them from the agent
//! in batches, and answers the requests from its buffer. The supervisor sends the requests of a
//! stream one after the other, because the intproxy keeps a single buffer per stream, and a second
//! batch that a concurrent request fetched would replace it.

use std::{collections::VecDeque, mem};

use mirrord_protocol::file::{DirEntryInternal, FdOpenDirRequest, ReadDirRequest, XstatRequest};
use nix::errno::Errno;

use crate::supervisor::{Call, CallResult, Reply, notify::Response};

use super::{Dummy, Remote, RemoteDir};

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests;

/// The stream of a directory dummy.
pub(super) struct DirState {
    /// The current remote stream, which a new stream replaces when the directory is rewound.
    stream: RemoteDir,

    /// The index of the next entry to return, which is the `d_off` of the last returned entry.
    position: u64,

    /// The entries that were fetched but not returned yet, starting at `position`.
    pending: VecDeque<DirEntryInternal>,

    /// Whether `.` and `..` are still to be queued, because the stream is at its start.
    needs_dots: bool,

    /// The inodes of `.` and `..`, once known.
    dot_inodes: Option<(u64, u64)>,
}

impl DirState {
    /// The state of a new `stream`, which is at its start.
    pub(super) fn new(stream: RemoteDir) -> Self {
        Self {
            stream,
            position: 0,
            pending: VecDeque::new(),
            needs_dots: true,
            dot_inodes: None,
        }
    }
}

impl Remote {
    /// `lseek` on a directory dummy, which moves the stream to the entry `offset` (`SEEK_SET`), or
    /// by `offset` entries (`SEEK_CUR`).
    pub(super) async fn lseek_dir(
        &self,
        dummy: &Dummy,
        dir: &tokio::sync::Mutex<DirState>,
        offset: i64,
        whence: i32,
    ) -> CallResult<i64> {
        let mut dir = dir.lock().await;
        let target = match whence {
            libc::SEEK_SET => offset,
            libc::SEEK_CUR => (dir.position as i64)
                .checked_add(offset)
                .ok_or(Errno::EINVAL)?,
            _ => return Err(Errno::EINVAL.into()),
        };

        if target < 0 {
            return Err(Errno::EINVAL.into());
        }

        self.seek_dir(dummy, &mut dir, target as u64).await?;

        Ok(target)
    }

    /// Moves the directory stream to the entry `target`: restarts the remote stream, and skips the
    /// entries before `target`.
    async fn seek_dir(&self, dummy: &Dummy, dir: &mut DirState, target: u64) -> CallResult<()> {
        if target == dir.position {
            return Ok(());
        }

        let opened = self
            .request(FdOpenDirRequest {
                remote_fd: dummy.file.fd,
            })
            .await?;
        // The assignment drops the old stream, which closes it.
        *dir = DirState {
            dot_inodes: dir.dot_inodes,
            ..DirState::new(RemoteDir::new(self.proxy.clone(), opened.fd))
        };

        self.queue_dots(dummy, dir).await;
        while dir.position < target {
            if dir.pending.is_empty() && !self.fetch_entry(dir).await? {
                break;
            }
            dir.pending.pop_front();
            dir.position += 1;
        }

        // Past the end, later `getdents` calls return 0, and `telldir` returns the requested
        // offset.
        dir.position = target.max(dir.position);

        Ok(())
    }

    /// Fetches the next entry of the remote stream into `pending` (see the module's docs). Returns
    /// whether there was an entry, which there isn't at the end of the stream.
    async fn fetch_entry(&self, dir: &mut DirState) -> CallResult<bool> {
        let response = self
            .request(ReadDirRequest {
                remote_fd: dir.stream.fd,
            })
            .await?;
        let Some(entry) = response.direntry else {
            return Ok(false);
        };

        dir.pending.push_back(entry);

        Ok(true)
    }

    /// Queues the made-up `.` and `..` at the start of the stream, because the protocol's listings
    /// leave them out. Their inodes are those of the directory and of its parent, or the
    /// directory's again if the parent can't be looked up.
    async fn queue_dots(&self, dummy: &Dummy, dir: &mut DirState) {
        if !dir.needs_dots {
            return;
        }
        dir.needs_dots = false;

        let (dot, dotdot) = match dir.dot_inodes {
            Some(inodes) => inodes,
            None => {
                let parent = dummy.path.parent().unwrap_or(&dummy.path).to_path_buf();
                let parent_request = XstatRequest {
                    path: Some(parent),
                    fd: None,
                    follow_symlink: true,
                };
                // Neither depends on the other, so they run concurrently, in one round trip.
                let (dot, dotdot) =
                    futures::join!(self.metadata(dummy), self.request(parent_request));
                let dot = dot.map_or(1, |meta| meta.inode.max(1));
                let dotdot = dotdot.map_or(dot, |response| response.metadata.inode.max(1));
                dir.dot_inodes = Some((dot, dotdot));
                (dot, dotdot)
            }
        };

        for (name, inode) in [("..", dotdot), (".", dot)] {
            dir.pending.push_front(DirEntryInternal {
                inode,
                position: 0,
                name: name.into(),
                file_type: libc::DT_DIR,
            });
        }
    }

    /// `getdents64`, or `getdents` if `old`, into the program's `buf` of `count` bytes. The
    /// entries that fit go into the buffer, and the supervisor fetches them one at a time (see the
    /// module's docs).
    ///
    /// Like a read, it writes the entries into the program's memory itself while it holds the
    /// stream, so that the entries whose records the memory doesn't take stay in the stream, as
    /// in the kernel.
    pub(super) async fn getdents(
        &self,
        call: &Call,
        dummy: &Dummy,
        buf: u64,
        count: usize,
        old: bool,
    ) -> CallResult<Reply> {
        let Some(dir) = &dummy.dir else {
            return Err(Errno::ENOTDIR.into());
        };
        let mut dir = dir.lock().await;
        self.queue_dots(dummy, &mut dir).await;

        let mut out = Vec::new();
        // Where each record ends in `out`.
        let mut ends = Vec::new();
        loop {
            if ends.len() == dir.pending.len() {
                match self.fetch_entry(&mut dir).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) if ends.is_empty() => return Err(error),
                    Err(error) => {
                        tracing::debug!(%error, "short remote directory listing");
                        break;
                    }
                }
            }

            let Some(entry) = dir.pending.get(ends.len()) else {
                break;
            };
            let reclen = dirent_reclen(entry.name.len());
            if out.len() + reclen > count {
                if out.is_empty() {
                    return Err(Errno::EINVAL.into());
                }
                break;
            }

            let d_off = dir.position + ends.len() as u64 + 1;
            encode_dirent(&mut out, entry, d_off, old);
            ends.push(out.len());
        }

        // The tid could have been reused.
        call.ensure_valid()?;
        let delivered = call.mem.write_parts([(buf, out.as_slice())]);

        let records = ends.iter().take_while(|&&end| end <= delivered).count();
        if records == 0 && !out.is_empty() {
            return Err(Errno::EFAULT.into());
        }

        dir.pending.drain(..records);
        dir.position += records as u64;

        let returned = records
            .checked_sub(1)
            .and_then(|last| ends.get(last))
            .copied()
            .unwrap_or_default();

        Ok(Response::Return(returned as i64).into())
    }
}

/// The `d_reclen` of an entry, which is the same for `linux_dirent64` and `linux_dirent`.
fn dirent_reclen(name_len: usize) -> usize {
    // The size of `linux_dirent64` up to `d_name`.
    let header = mem::offset_of!(libc::dirent64, d_name);
    (header + name_len + 1).next_multiple_of(8)
}

/// Appends a `linux_dirent64`, or with `old` the `linux_dirent` of `getdents`, which has `d_type`
/// in its last byte.
fn encode_dirent(out: &mut Vec<u8>, entry: &DirEntryInternal, d_off: u64, old: bool) {
    let name = entry.name.as_bytes();
    let reclen = dirent_reclen(name.len());
    let start = out.len();

    out.extend_from_slice(&entry.inode.to_ne_bytes());
    out.extend_from_slice(&d_off.to_ne_bytes());
    out.extend_from_slice(&(reclen as u16).to_ne_bytes());
    if !old {
        out.push(entry.file_type);
    }
    out.extend_from_slice(name);
    if old {
        // The name's NUL and the padding, with `d_type` in the last byte.
        out.resize(start + reclen - 1, 0);
        out.push(entry.file_type);
    } else {
        out.resize(start + reclen, 0);
    }
}
