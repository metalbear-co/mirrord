//! Implementation of directory listing in the layer. Used in hooks like `opendir`, `closedir` or
//! `readdir` family.

use std::{
    cell::UnsafeCell,
    collections::HashMap,
    ffi::{CStr, CString},
    sync::{Arc, LazyLock, PoisonError},
};

use mirrord_layer_lib::{
    detour::{Bypass, Detour, DetourError},
    error::HookError,
    mutex::Mutex,
};
use mirrord_protocol::file::{CloseDirRequest, DirEntryInternal, ReadDirRequest, ReadDirResponse};

use super::{DirStreamAddr, LocalFd, OPEN_FILES, RemoteFd};
use crate::{CLOSE_FORK_LOCK, common};

/// Global instance of [`OpenDirs`]. Used in hooks.
pub static OPEN_DIRS: LazyLock<OpenDirs> = LazyLock::new(OpenDirs::new);

/// State related to open remote directories.
pub struct OpenDirs {
    inner: Mutex<HashMap<DirStreamAddr, Arc<Mutex<OpenDir>>>>,
}

impl OpenDirs {
    /// Creates an empty state.
    fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Inserts a new entry into this state, and returns the address that the application gets as
    /// its `DIR *`. The address is valid until [`Self::close`].
    ///
    /// # Arguments
    ///
    /// * `remote_fd` - descriptor of the remote directory (received from the agent)
    /// * `base_fd` - descriptor that the application gets from `dirfd`
    pub fn insert(&self, remote_fd: RemoteFd, base_fd: LocalFd) -> Detour<DirStreamAddr> {
        let dir = OpenDir::new(remote_fd, base_fd);
        let dir_stream = dir.stream_addr();
        self.inner
            .lock()?
            .insert(dir_stream, Mutex::new(dir).into());
        Ok(dir_stream)
    }

    /// Reads next entry from the open directory with the given [`DirStreamAddr`].
    pub fn read_r(&self, dir_stream: DirStreamAddr) -> Detour<Option<DirEntryInternal>> {
        let dir = self
            .inner
            .lock()?
            .get(&dir_stream)
            .ok_or(Bypass::LocalDirStreamNotFound(dir_stream))?
            .clone();

        let guard = dir.lock().expect("lock poisoned");

        guard.read_r()
    }

    /// Gets fd used to open dir [`DirStreamAddr`].
    pub fn get_fd(&self, dir_stream: DirStreamAddr) -> Detour<LocalFd> {
        let dir = self
            .inner
            .lock()?
            .get(&dir_stream)
            .ok_or(Bypass::LocalDirStreamNotFound(dir_stream))?
            .clone();

        let guard = dir.lock().expect("lock poisoned");

        Ok(guard.get_base_fd())
    }

    /// Reads next entry from the open directory with the given [`DirStreamAddr`] and copies the
    /// data into an internal buffer. Returns a raw pointer to that buffer.
    ///
    /// If there are no more entries, returns [`std::ptr::null`].
    ///
    /// # Notes
    ///
    /// 1. There is exactly one buffer of this type for each open directory.
    /// 2. The returned pointer is valid as long as the directory remains open.
    /// 3. Consecutive calls of this method overwrite the buffer.
    ///
    /// Given above, the returned pointer is good enough to be used as a result of `readdir`.
    pub fn read(&self, dir_stream: DirStreamAddr) -> Detour<*const libc::dirent> {
        let dir = self
            .inner
            .lock()?
            .get(&dir_stream)
            .ok_or(Bypass::LocalDirStreamNotFound(dir_stream))?
            .clone();

        let mut guard = dir.lock().expect("lock poisoned");

        let Some(entry) = guard.read_r()? else {
            return Ok(std::ptr::null());
        };

        assign_direntry(entry, &mut guard.dirent, false)?;

        Ok(&guard.dirent)
    }

    /// Reads next entry from the open directory with the given [`DirStreamAddr`] and copies the
    /// data into an internal buffer. Returns a raw pointer to that buffer.
    ///
    /// If there are no more entries, returns [`std::ptr::null`].
    ///
    /// # Notes
    ///
    /// 1. There is exactly one buffer of this type for each open directory.
    /// 2. The returned pointer is valid as long as the directory remains open.
    /// 3. Consecutive calls of this method overwrite the buffer.
    ///
    /// Given above, the returned pointer is good enough to be used as a result of `readdir64`.
    #[cfg(target_os = "linux")]
    pub fn read64(&self, dir_stream: DirStreamAddr) -> Detour<*const libc::dirent64> {
        let dir = self
            .inner
            .lock()?
            .get(&dir_stream)
            .ok_or(Bypass::LocalDirStreamNotFound(dir_stream))?
            .clone();

        let mut guard = dir.lock().expect("lock poisoned");

        let Some(entry) = guard.read_r()? else {
            return Ok(std::ptr::null());
        };

        assign_direntry64(entry, &mut guard.dirent64, false)?;

        Ok(&guard.dirent64)
    }

    /// Closes the open directory with the given [`DirStreamAddr`].
    pub fn close(&self, dir_stream: DirStreamAddr) -> Detour<libc::c_int> {
        // Most directories are local, so look first, and only take the lock for a remote one.
        if !self.inner.lock()?.contains_key(&dir_stream) {
            return Err(DetourError::Bypass(Bypass::LocalDirStreamNotFound(
                dir_stream,
            )));
        }
        // A `fork` must not happen between the removal of the directory and its close requests,
        // see [`CLOSE_FORK_LOCK`].
        let _fork_guard = CLOSE_FORK_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = self
            .inner
            .lock()?
            .remove(&dir_stream)
            .ok_or(Bypass::LocalDirStreamNotFound(dir_stream))?;

        let mut guard = dir.lock().expect("lock poisoned");
        guard.closed = true;
        // Dropped after the `OPEN_FILES` guard, see [`OPEN_FILES`].
        let base_file = OPEN_FILES.lock()?.remove(&guard.base_fd);
        drop(base_file);
        Ok(common::make_proxy_request_with_response(CloseDirRequest {
            remote_fd: guard.remote_fd,
        })?
        .map(|()| 0)?)
    }
}

/// The memory behind the `DIR *` that an application gets for a remote directory.
///
/// Our hooks only use its address, but frida cannot hook `dirfd` on every system: the part of the
/// function that frida can overwrite can be shorter than its jump. Then libc's own `dirfd` runs and
/// reads the descriptor from this memory, so `fd` is where glibc and macOS keep it.
#[repr(C)]
struct DirStream {
    fd: LocalFd,
    /// The fields of `DIR` take 48 bytes in glibc and 136 on macOS. This covers both, so that a
    /// libc function without a hook, such as glibc's `rewinddir`, does not write past the end. Such
    /// a function does not move the position in the remote directory.
    _rest: [u64; 32],
}

struct OpenDir {
    closed: bool,
    /// Boxed, so that its address stays the same, and in an [`UnsafeCell`], because libc can write
    /// to it.
    stream: Box<UnsafeCell<DirStream>>,
    remote_fd: RemoteFd,
    // fd used for opening the dir originally
    base_fd: LocalFd,
    dirent: libc::dirent,
    #[cfg(target_os = "linux")]
    dirent64: libc::dirent64,
}

impl OpenDir {
    fn new(remote_fd: RemoteFd, base_fd: LocalFd) -> Self {
        #[cfg(not(target_os = "macos"))]
        let dirent = libc::dirent {
            d_ino: 0,
            d_off: 0,
            d_reclen: 0,
            d_type: 0,
            d_name: [0; 256],
        };

        #[cfg(target_os = "macos")]
        let dirent = libc::dirent {
            d_ino: 0,
            d_reclen: 0,
            d_type: 0,
            d_name: [0; 1024],
            d_seekoff: 0,
            d_namlen: 0,
        };

        Self {
            closed: false,
            stream: Box::new(UnsafeCell::new(DirStream {
                fd: base_fd,
                _rest: Default::default(),
            })),
            remote_fd,
            base_fd,
            dirent,
            #[cfg(target_os = "linux")]
            dirent64: libc::dirent64 {
                d_ino: 0,
                d_off: 0,
                d_reclen: 0,
                d_type: 0,
                d_name: [0; 256],
            },
        }
    }

    #[mirrord_layer_macro::instrument(level = tracing::Level::DEBUG, skip(self), ret)]
    fn read_r(&self) -> Detour<Option<DirEntryInternal>> {
        if self.closed {
            // This thread got this struct from `OpenDirs` before `close` removed it.
            return Err(DetourError::Bypass(Bypass::LocalDirStreamNotFound(
                self.stream_addr(),
            )));
        }

        let ReadDirResponse { direntry } =
            common::make_proxy_request_with_response(ReadDirRequest {
                remote_fd: self.remote_fd,
            })??;
        Ok(direntry)
    }

    fn get_base_fd(&self) -> LocalFd {
        self.base_fd
    }

    fn stream_addr(&self) -> DirStreamAddr {
        self.stream.get().expose_provenance()
    }
}

/// Moves [`DirEntryInternal`] content to the given [`libc::dirent`].
pub fn assign_direntry(
    in_entry: DirEntryInternal,
    out_entry: &mut libc::dirent,
    getdents: bool,
) -> Result<(), HookError> {
    out_entry.d_ino = in_entry.inode;
    out_entry.d_reclen = if getdents {
        // The structs written by the kernel for the getdents syscall do not have a fixed size.
        in_entry.get_d_reclen64()
    } else {
        std::mem::size_of::<libc::dirent>() as u16
    };
    out_entry.d_type = in_entry.file_type;

    let dir_name = CString::new(in_entry.name)?;
    let dir_name_bytes = cstr_as_slice_for_d_name(&dir_name);
    out_entry
        .d_name
        .get_mut(..dir_name_bytes.len())
        .expect("directory name length exceeds limit")
        .copy_from_slice(dir_name_bytes);

    #[cfg(target_os = "macos")]
    {
        out_entry.d_seekoff = in_entry.position;
        // name length should be without null
        out_entry.d_namlen = dir_name.to_bytes().len() as u16;
    }

    #[cfg(target_os = "linux")]
    {
        out_entry.d_off = in_entry.position as i64;
    }
    Ok(())
}

/// Moves [`DirEntryInternal`] content to the given [`libc::dirent64`].
#[cfg(target_os = "linux")]
pub fn assign_direntry64(
    in_entry: DirEntryInternal,
    out_entry: &mut libc::dirent64,
    getdents: bool,
) -> Result<(), HookError> {
    out_entry.d_ino = in_entry.inode;
    out_entry.d_reclen = if getdents {
        // The structs written by the kernel for the getdents syscall do not have a fixed size.
        in_entry.get_d_reclen64()
    } else {
        std::mem::size_of::<libc::dirent64>() as u16
    };
    out_entry.d_type = in_entry.file_type;

    let dir_name = CString::new(in_entry.name)?;
    let dir_name_bytes = cstr_as_slice_for_d_name(&dir_name);
    out_entry
        .d_name
        .get_mut(..dir_name_bytes.len())
        .expect("directory name length exceeds limit")
        .copy_from_slice(dir_name_bytes);

    out_entry.d_off = in_entry.position as i64;

    Ok(())
}

/// Returns [`CStr`]s bytes as a slice compatible with [libc::dirent::d_name] type
/// (including the trailing nul byte).
#[cfg(any(not(target_os = "linux"), not(target_arch = "aarch64")))]
fn cstr_as_slice_for_d_name(s: &CStr) -> &[i8] {
    let len = s.to_bytes_with_nul().len();
    unsafe {
        // u8 has the same alignment as i8, this cast is safe
        core::slice::from_raw_parts(s.as_ptr(), len)
    }
}

/// Returns [`CStr`]s bytes as a slice compatible with [libc::dirent::d_name] type
/// (including the trailing nul byte).
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn cstr_as_slice_for_d_name(s: &CStr) -> &[u8] {
    s.to_bytes_with_nul()
}
