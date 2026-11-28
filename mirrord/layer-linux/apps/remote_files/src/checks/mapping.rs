//! [`Mapping`], a memory mapping that the checks make of a file or of anonymous memory.

use std::{ffi::c_void, num::NonZeroUsize, os::fd::AsFd, ptr::NonNull, slice};

use nix::{
    errno::Errno,
    sys::mman::{MapFlags, MsFlags, ProtFlags, mmap, mmap_anonymous, msync, munmap},
};

/// A memory mapping, which `munmap` removes on drop.
pub struct Mapping {
    address: NonNull<c_void>,
    len: NonZeroUsize,
}

impl Mapping {
    /// Maps `len` bytes of `file` from `offset`.
    pub fn file(
        file: impl AsFd,
        len: usize,
        protection: ProtFlags,
        flags: MapFlags,
        offset: i64,
    ) -> nix::Result<Self> {
        let len = NonZeroUsize::new(len).ok_or(Errno::EINVAL)?;
        // SAFETY: the mapping is new, so it changes no memory that the program uses.
        let address = unsafe { mmap(None, len, protection, flags, file, offset) }?;
        Ok(Self { address, len })
    }

    /// Maps `len` bytes of private anonymous memory.
    pub fn anonymous(len: usize, protection: ProtFlags) -> nix::Result<Self> {
        let len = NonZeroUsize::new(len).ok_or(Errno::EINVAL)?;
        // SAFETY: the mapping is new, so it changes no memory that the program uses.
        let address = unsafe { mmap_anonymous(None, len, protection, MapFlags::MAP_PRIVATE) }?;

        Ok(Self { address, len })
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.address.as_ptr().cast()
    }

    /// Writes the changes of a shared mapping to the file, and waits until they're written.
    pub fn sync(&self) -> nix::Result<()> {
        // SAFETY: the range is the whole mapping.
        unsafe { msync(self.address, self.len.get(), MsFlags::MS_SYNC) }
    }

    /// The mapped bytes, of a mapping with `PROT_READ`.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is `len` bytes long, and lives as long as `self`.
        unsafe { slice::from_raw_parts(self.as_ptr(), self.len.get()) }
    }

    /// The mapped bytes, of a mapping with `PROT_READ` and `PROT_WRITE`.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is `len` bytes long, and lives as long as `self`.
        unsafe { slice::from_raw_parts_mut(self.as_ptr(), self.len.get()) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: no reference into the mapping outlives `self`.
        let _ = unsafe { munmap(self.address, self.len.get()) };
    }
}
