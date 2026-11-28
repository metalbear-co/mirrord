//! The remote filesystem of the [fake intproxy](super::fake_intproxy). It's a local directory, and
//! the supervisor's file requests read and write its files with real filesystem operations.
//!
//! The remote path `/x/y` is `<root>/x/y`, and a path that escapes the root fails with `ENOENT`.
//! The root starts with the files that the test programs expect:
//!
//! - `/remote/hello.txt`: [`HELLO_CONTENT`];
//! - `/remote/config/app.json`: [`APP_JSON_CONTENT`];
//! - `/remote/data/`: an empty directory.
//!
//! The remote filesystem serves the requests that the supervisor sends, and fails the others with
//! [`ResponseError::NotImplemented`]. An error is a [`ResponseError::RemoteIO`] with the errno,
//! except where the agent answers with another error, like [`ResponseError::NotFile`] for a read
//! of a directory (see [`Entry`]). The times of [`MetadataInternal`] are nanoseconds since the
//! epoch. A remote descriptor is the key of an open file or directory stream in a table, and is
//! never reused.
//!
//! The operations block, so the fake intproxy runs them on the blocking pool.

use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions, ReadDir},
    io::{self, Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, DirEntryExt, FileExt, FileTypeExt},
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use mirrord_protocol::{
    FileRequest, FileResponse, RemoteResult, ResponseError,
    file::{
        AccessFileRequest, AccessFileResponse, CloseDirRequest, CloseFileRequest, DirEntryInternal,
        FchmodRequest, FchownRequest, FdOpenDirRequest, FtruncateRequest, FutimensRequest,
        MakeDirAtRequest, MakeDirRequest, MetadataInternal, OpenDirResponse, OpenFileRequest,
        OpenFileResponse, OpenRelativeFileRequest, ReadDirRequest, ReadDirResponse,
        ReadFileRequest, ReadFileResponse, ReadLimitedFileRequest, ReadLinkFileRequest,
        ReadLinkFileResponse, RemoveDirRequest, RenameRequest, SeekFileRequest, SeekFileResponse,
        SeekFromInternal, StatFsRequestV2, Timespec, UnlinkAtRequest, UnlinkRequest,
        WriteFileRequest, WriteFileResponse, WriteLimitedFileRequest, XstatFsRequestV2,
        XstatFsResponseV2, XstatRequest, XstatResponse,
    },
};
use nix::{
    errno::Errno,
    sys::{
        stat::{Mode, fchmod, futimens},
        time::TimeSpec,
    },
    unistd::{AccessFlags, Gid, Uid, access, fchown},
};

/// The content of `/remote/hello.txt`.
pub const HELLO_CONTENT: &str = "Hello from the remote filesystem!\n";

/// The content of `/remote/config/app.json`.
pub const APP_JSON_CONTENT: &str = "{\"name\": \"mirrord\", \"remote\": true}\n";

/// A remote directory stream, which [`FileRequest::FdOpenDir`] opens.
struct DirStream {
    entries: ReadDir,

    /// The position of the next entry.
    position: u64,
}

impl DirStream {
    fn open(file: &File) -> io::Result<Self> {
        // A new stream of the same directory, which std lists without `.` and `..`.
        let entries = fs::read_dir(format!("/proc/self/fd/{}", file.as_raw_fd()))?;

        Ok(Self {
            entries,
            position: 0,
        })
    }

    /// Returns and consumes the next entry.
    fn next(&mut self) -> io::Result<Option<DirEntryInternal>> {
        let entry = match self.entries.next() {
            None => return Ok(None),
            Some(entry) => entry?,
        };
        let file_type = match entry.file_type() {
            Ok(kind) if kind.is_dir() => libc::DT_DIR,
            Ok(kind) if kind.is_file() => libc::DT_REG,
            Ok(kind) if kind.is_symlink() => libc::DT_LNK,
            Ok(kind) if kind.is_block_device() => libc::DT_BLK,
            Ok(kind) if kind.is_char_device() => libc::DT_CHR,
            Ok(kind) if kind.is_fifo() => libc::DT_FIFO,
            Ok(kind) if kind.is_socket() => libc::DT_SOCK,
            _ => libc::DT_UNKNOWN,
        };
        let entry = DirEntryInternal {
            inode: entry.ino(),
            position: self.position,
            name: entry.file_name().to_string_lossy().into_owned(),
            file_type,
        };
        self.position += 1;

        Ok(Some(entry))
    }
}

/// An entry of the remote descriptor table. As in the agent, a directory that
/// [`FileRequest::Open`] opened is an entry of its own, whose reads, writes and seeks fail with
/// [`ResponseError::NotFile`].
enum Entry {
    /// A file that [`FileRequest::Open`] opened, other than a directory.
    File(Arc<File>),

    /// A directory that [`FileRequest::Open`] opened.
    Dir(Arc<File>),

    /// The result of [`FileRequest::FdOpenDir`].
    DirStream(Arc<Mutex<DirStream>>),
}

/// The remote descriptor table.
#[derive(Default)]
struct Table {
    /// The descriptor of the next entry.
    next_fd: u64,

    entries: HashMap<u64, Entry>,
}

/// The remote filesystem. All its methods take `&self`, so that the tasks of the fake intproxy can
/// share it.
pub struct RemoteFs {
    root: PathBuf,
    table: Mutex<Table>,

    /// How many `Close` and `CloseDir` requests came for descriptors that aren't open.
    unknown_closes: AtomicUsize,

    /// How many `Open` requests came for FIFOs, sockets and devices.
    special_opens: AtomicUsize,

    /// How many `Seek` requests moved a file's position back from where it was, see
    /// [`Self::rewinds`].
    rewinds: AtomicUsize,
}

impl RemoteFs {
    /// Creates the initial files under `root`.
    pub fn new(root: &Path) -> io::Result<Self> {
        for dir in ["remote/config", "remote/data"] {
            fs::create_dir_all(root.join(dir))?;
        }
        fs::write(root.join("remote/hello.txt"), HELLO_CONTENT)?;
        fs::write(root.join("remote/config/app.json"), APP_JSON_CONTENT)?;
        let root = root.canonicalize()?;

        Ok(Self {
            root,
            table: Mutex::new(Table {
                next_fd: 1,
                ..Default::default()
            }),
            unknown_closes: AtomicUsize::new(0),
            special_opens: AtomicUsize::new(0),
            rewinds: AtomicUsize::new(0),
        })
    }

    /// The local directory that holds the remote root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many `Close` and `CloseDir` requests came for descriptors that aren't open. The
    /// supervisor must never send such a request.
    pub fn unknown_closes(&self) -> usize {
        self.unknown_closes.load(Ordering::Relaxed)
    }

    /// How many `Open` requests came for FIFOs, sockets and devices. The supervisor must never
    /// send such a request, because the agent executes it, and the agent's open of a FIFO would
    /// block.
    pub fn special_opens(&self) -> usize {
        self.special_opens.load(Ordering::Relaxed)
    }

    /// How many `Seek` requests moved a file's position back from where it was
    /// ([`SeekFromInternal::Current`] with a negative offset). The supervisor sends one when a copy
    /// reads more from a remote file than it can write, to move the file's position back over the
    /// data that it didn't write.
    pub fn rewinds(&self) -> usize {
        self.rewinds.load(Ordering::Relaxed)
    }

    /// The local path of the remote `path`. A relative `path` resolves from the remote directory
    /// `dir`, at the place where the directory is now, as in the agent.
    fn resolve_at(&self, dir: Option<u64>, path: &Path) -> RemoteResult<PathBuf> {
        match dir {
            Some(dir) if path.is_relative() => {
                let file = self.directory(dir)?;
                let current = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
                let current = current
                    .strip_prefix(&self.root)
                    .map_err(|_| io::Error::from(Errno::ENOENT))?;
                resolve(&self.root, &Path::new("/").join(current).join(path))
            }
            _ => resolve(&self.root, path),
        }
    }

    /// Executes the request, and returns its response, or [`None`] for a request that has no
    /// response.
    pub fn execute(&self, request: FileRequest) -> Option<FileResponse> {
        let response = match request {
            FileRequest::Open(OpenFileRequest { path, open_options }) => {
                FileResponse::Open(self.open(None, &path, open_options.into()))
            }
            FileRequest::OpenRelative(OpenRelativeFileRequest {
                relative_fd,
                path,
                open_options,
            }) => FileResponse::Open(self.open(Some(relative_fd), &path, open_options.into())),
            FileRequest::Read(ReadFileRequest {
                remote_fd,
                buffer_size,
            }) => FileResponse::Read(self.read(remote_fd, buffer_size, None)),
            FileRequest::ReadLimited(ReadLimitedFileRequest {
                remote_fd,
                buffer_size,
                start_from,
            }) => FileResponse::ReadLimited(self.read(remote_fd, buffer_size, Some(start_from))),
            FileRequest::Write(WriteFileRequest { fd, write_bytes }) => {
                FileResponse::Write(self.write(fd, &write_bytes, None))
            }
            FileRequest::WriteLimited(WriteLimitedFileRequest {
                remote_fd,
                start_from,
                write_bytes,
            }) => FileResponse::WriteLimited(self.write(remote_fd, &write_bytes, Some(start_from))),
            FileRequest::Seek(SeekFileRequest { fd, seek_from }) => {
                if matches!(seek_from, SeekFromInternal::Current(offset) if offset < 0) {
                    self.rewinds.fetch_add(1, Ordering::Relaxed);
                }
                FileResponse::Seek(self.file(fd).and_then(|file| {
                    let result_offset = file.as_ref().seek(seek_from.into())?;
                    Ok(SeekFileResponse { result_offset })
                }))
            }
            FileRequest::Close(CloseFileRequest { fd }) => {
                self.close(fd);
                return None;
            }
            FileRequest::CloseDir(CloseDirRequest { remote_fd }) => {
                self.close(remote_fd);
                return None;
            }
            FileRequest::Access(AccessFileRequest { pathname, mode }) => {
                FileResponse::Access(self.access(&pathname, mode))
            }
            FileRequest::Xstat(request) => FileResponse::Xstat(self.xstat(request)),
            FileRequest::XstatFsV2(XstatFsRequestV2 { fd }) => {
                FileResponse::XstatFsV2(self.fstatfs(fd))
            }
            FileRequest::StatFsV2(StatFsRequestV2 { path }) => {
                FileResponse::XstatFsV2(self.statfs(&path))
            }
            FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd }) => {
                FileResponse::OpenDir(self.fdopendir(remote_fd))
            }
            FileRequest::ReadDir(ReadDirRequest { remote_fd }) => {
                FileResponse::ReadDir(self.readdir(remote_fd))
            }
            FileRequest::ReadLink(ReadLinkFileRequest { path }) => FileResponse::ReadLink(
                resolve(&self.root, &path)
                    .and_then(|path| Ok(fs::read_link(path)?))
                    .map(|path| ReadLinkFileResponse { path }),
            ),
            FileRequest::MakeDir(MakeDirRequest { pathname, mode }) => FileResponse::MakeDir(
                resolve(&self.root, &pathname)
                    .and_then(|path| Ok(DirBuilder::new().mode(mode).create(path)?)),
            ),
            FileRequest::MakeDirAt(MakeDirAtRequest {
                dirfd,
                pathname,
                mode,
            }) => FileResponse::MakeDir(
                self.resolve_at(Some(dirfd), &pathname)
                    .and_then(|path| Ok(DirBuilder::new().mode(mode).create(path)?)),
            ),
            FileRequest::RemoveDir(RemoveDirRequest { pathname }) => FileResponse::RemoveDir(
                resolve(&self.root, &pathname).and_then(|path| Ok(fs::remove_dir(path)?)),
            ),
            FileRequest::Unlink(UnlinkRequest { pathname }) => FileResponse::Unlink(
                resolve(&self.root, &pathname).and_then(|path| Ok(fs::remove_file(path)?)),
            ),
            FileRequest::UnlinkAt(UnlinkAtRequest {
                dirfd,
                pathname,
                flags,
            }) => FileResponse::Unlink(self.resolve_at(dirfd, &pathname).and_then(|path| {
                if flags & libc::AT_REMOVEDIR as u32 != 0 {
                    Ok(fs::remove_dir(path)?)
                } else {
                    Ok(fs::remove_file(path)?)
                }
            })),
            FileRequest::Rename(RenameRequest { old_path, new_path }) => {
                FileResponse::Rename(self.rename(&old_path, &new_path))
            }
            FileRequest::Ftruncate(FtruncateRequest { fd, length }) => {
                FileResponse::Ftruncate(self.file(fd).and_then(|file| {
                    let length =
                        u64::try_from(length).map_err(|_| io::Error::from(Errno::EINVAL))?;
                    Ok(file.set_len(length)?)
                }))
            }
            FileRequest::Futimens(FutimensRequest { fd, times }) => {
                FileResponse::Futimens(self.futimens(fd, times))
            }
            FileRequest::Fchown(FchownRequest { fd, owner, group }) => {
                FileResponse::Fchown(self.opened(fd).and_then(|file| {
                    let owner = Some(Uid::from_raw(owner));
                    let group = Some(Gid::from_raw(group));
                    Ok(fchown(&file, owner, group).map_err(io::Error::from)?)
                }))
            }
            FileRequest::Fchmod(FchmodRequest { fd, mode }) => {
                FileResponse::Fchmod(self.opened(fd).and_then(|file| {
                    let mode = Mode::from_bits_retain(mode as libc::mode_t);
                    Ok(fchmod(&file, mode).map_err(io::Error::from)?)
                }))
            }
            // Only the intproxy sends this one, to the agent, for `ReadDir`.
            FileRequest::ReadDirBatch(..) => {
                FileResponse::ReadDirBatch(Err(ResponseError::NotImplemented))
            }
            FileRequest::GetDEnts64(..) => {
                FileResponse::GetDEnts64(Err(ResponseError::NotImplemented))
            }
            FileRequest::XstatFs(..) | FileRequest::StatFs(..) => {
                FileResponse::XstatFs(Err(ResponseError::NotImplemented))
            }
        };

        Some(response)
    }

    fn insert(&self, entry: Entry) -> u64 {
        let mut table = self.table();
        let fd = table.next_fd;
        table.next_fd += 1;
        table.entries.insert(fd, entry);

        fd
    }

    fn close(&self, fd: u64) {
        if self.table().entries.remove(&fd).is_none() {
            self.unknown_closes.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The file behind a descriptor from [`FileRequest::Open`], other than a directory.
    fn file(&self, fd: u64) -> RemoteResult<Arc<File>> {
        match self.table().entries.get(&fd) {
            Some(Entry::File(file)) => Ok(file.clone()),
            Some(Entry::Dir(..)) => Err(ResponseError::NotFile(fd)),
            Some(Entry::DirStream(..)) | None => Err(io::Error::from(Errno::EBADF).into()),
        }
    }

    /// The directory behind a descriptor from [`FileRequest::Open`].
    fn directory(&self, fd: u64) -> RemoteResult<Arc<File>> {
        match self.table().entries.get(&fd) {
            Some(Entry::Dir(dir)) => Ok(dir.clone()),
            Some(Entry::File(..)) => Err(ResponseError::NotDirectory(fd)),
            Some(Entry::DirStream(..)) | None => Err(io::Error::from(Errno::EBADF).into()),
        }
    }

    /// The file or the directory behind a descriptor from [`FileRequest::Open`].
    fn opened(&self, fd: u64) -> RemoteResult<Arc<File>> {
        match self.table().entries.get(&fd) {
            Some(Entry::File(file) | Entry::Dir(file)) => Ok(file.clone()),
            Some(Entry::DirStream(..)) | None => Err(io::Error::from(Errno::EBADF).into()),
        }
    }

    /// The stream behind a descriptor from [`FileRequest::FdOpenDir`].
    fn stream(&self, fd: u64) -> RemoteResult<Arc<Mutex<DirStream>>> {
        match self.table().entries.get(&fd) {
            Some(Entry::DirStream(stream)) => Ok(stream.clone()),
            Some(Entry::File(..) | Entry::Dir(..)) => Err(io::Error::from(Errno::ENOTDIR).into()),
            None => Err(io::Error::from(Errno::EBADF).into()),
        }
    }

    fn open(
        &self,
        dir: Option<u64>,
        path: &Path,
        options: OpenOptions,
    ) -> RemoteResult<OpenFileResponse> {
        let path = self.resolve_at(dir, path)?;
        // The agent's open of a FIFO would block, so the remote filesystem fails such an open and
        // counts it in `special_opens`, which the tests check, rather than block a worker.
        let special = fs::metadata(&path).is_ok_and(|metadata| {
            let kind = metadata.file_type();
            !kind.is_file() && !kind.is_dir()
        });
        if special {
            self.special_opens.fetch_add(1, Ordering::Relaxed);
            return Err(io::Error::from(Errno::ENXIO).into());
        }
        let file = options.open(&path)?;
        let entry = if file.metadata()?.is_dir() {
            Entry::Dir(Arc::new(file))
        } else {
            Entry::File(Arc::new(file))
        };
        let fd = self.insert(entry);
        Ok(OpenFileResponse { fd })
    }

    /// Reads from the file at `offset` like `pread`, or from the file's position like `read` when
    /// there is no `offset`.
    fn read(
        &self,
        fd: u64,
        buffer_size: u64,
        offset: Option<u64>,
    ) -> RemoteResult<ReadFileResponse> {
        /// The maximum number of bytes that a single read returns, so that a bogus `buffer_size`
        /// doesn't exhaust the memory.
        const MAX_READ: u64 = 16 * 1024 * 1024;

        let file = self.file(fd)?;
        let len = buffer_size.min(MAX_READ);
        let bytes = match offset {
            // As in the agent, a read at an offset is one `pread`, which is short only at the end
            // of a regular file.
            Some(offset) => {
                let mut buffer = vec![0; len as usize];
                let read = file.read_at(&mut buffer, offset)?;
                buffer.truncate(read);
                buffer
            }
            None => {
                let mut buffer = Vec::new();
                file.as_ref().take(len).read_to_end(&mut buffer)?;
                buffer
            }
        };
        Ok(ReadFileResponse {
            read_amount: bytes.len() as u64,
            bytes: bytes.into(),
        })
    }

    /// Writes to the file at `offset` like `pwrite`, or at the file's position like `write` when
    /// there is no `offset`.
    fn write(&self, fd: u64, bytes: &[u8], offset: Option<u64>) -> RemoteResult<WriteFileResponse> {
        let file = self.file(fd)?;
        match offset {
            Some(offset) => file.write_all_at(bytes, offset)?,
            None => file.as_ref().write_all(bytes)?,
        }

        Ok(WriteFileResponse {
            written_amount: bytes.len() as u64,
        })
    }

    fn access(&self, path: &Path, mode: u8) -> RemoteResult<AccessFileResponse> {
        let path = resolve(&self.root, path)?;
        access(&path, AccessFlags::from_bits_retain(mode.into())).map_err(io::Error::from)?;

        Ok(AccessFileResponse)
    }

    /// The metadata of a path, like `stat` or `lstat`, or of a descriptor, like `fstat`.
    fn xstat(
        &self,
        XstatRequest {
            path,
            fd,
            follow_symlink,
        }: XstatRequest,
    ) -> RemoteResult<XstatResponse> {
        let metadata = match (path, fd) {
            (Some(path), dir) => {
                let path = self.resolve_at(dir, &path)?;
                if follow_symlink {
                    fs::metadata(path)?
                } else {
                    fs::symlink_metadata(path)?
                }
            }
            (None, Some(fd)) => self.opened(fd)?.metadata()?,
            (None, None) => return Err(io::Error::from(Errno::EINVAL).into()),
        };

        Ok(XstatResponse {
            metadata: MetadataInternal::with_full_times(metadata),
        })
    }

    fn fstatfs(&self, fd: u64) -> RemoteResult<XstatFsResponseV2> {
        let file = self.opened(fd)?;
        let metadata = nix::sys::statfs::fstatfs(file.as_ref()).map_err(io::Error::from)?;

        Ok(XstatFsResponseV2 {
            metadata: metadata.into(),
        })
    }

    fn statfs(&self, path: &Path) -> RemoteResult<XstatFsResponseV2> {
        let path = resolve(&self.root, path)?;
        let metadata = nix::sys::statfs::statfs(&path).map_err(io::Error::from)?;

        Ok(XstatFsResponseV2 {
            metadata: metadata.into(),
        })
    }

    fn rename(&self, old_path: &Path, new_path: &Path) -> RemoteResult<()> {
        let old_path = resolve(&self.root, old_path)?;
        let new_path = resolve(&self.root, new_path)?;

        Ok(fs::rename(old_path, new_path)?)
    }

    fn fdopendir(&self, fd: u64) -> RemoteResult<OpenDirResponse> {
        let file = self.directory(fd)?;
        let stream = DirStream::open(&file)?;
        let fd = self.insert(Entry::DirStream(Arc::new(Mutex::new(stream))));

        Ok(OpenDirResponse { fd })
    }

    /// Returns the next entry of the stream, or [`None`] at its end.
    fn readdir(&self, fd: u64) -> RemoteResult<ReadDirResponse> {
        let stream = self.stream(fd)?;
        let direntry = stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .next()?;

        Ok(ReadDirResponse { direntry })
    }

    /// Sets the access and modification times of the file. [`None`] sets both to now.
    fn futimens(&self, fd: u64, times: Option<[Timespec; 2]>) -> RemoteResult<()> {
        let file = self.opened(fd)?;
        let [access_time, modification_time] = times.map_or([TimeSpec::UTIME_NOW; 2], |times| {
            times.map(|time| TimeSpec::new(time.tv_sec as libc::time_t, time.tv_nsec as _))
        });
        Ok(futimens(&file, &access_time, &modification_time).map_err(io::Error::from)?)
    }
}

/// Maps a remote path to a local one under `root`. Relative paths are relative to `/`, and paths
/// whose `..` leave the root fail with `ENOENT`.
///
/// The local path keeps the `..`, so that the kernel resolves a `..` after a symlink from the
/// symlink's target, as the agent's `openat2(RESOLVE_IN_ROOT)` does.
fn resolve(root: &Path, path: &Path) -> RemoteResult<PathBuf> {
    let mut resolved = root.to_owned();
    let mut depth = 0_usize;
    for component in path.components() {
        match component {
            Component::Normal(name) => {
                resolved.push(name);
                depth += 1;
            }
            Component::ParentDir => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| io::Error::from(Errno::ENOENT))?;
                resolved.push("..");
            }
            Component::CurDir | Component::RootDir | Component::Prefix(..) => {}
        }
    }

    Ok(resolved)
}
