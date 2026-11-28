//! Directory listings with nix's [`Dir`], which lists with libc's `readdir(3)`, and with the raw
//! `getdents64(2)`: one call with [`getdents64`], or a whole listing with rustix's `RawDir`. The
//! checks don't list with `std::fs::read_dir`, because it hides the `.` and `..` entries that a
//! listing must have, and can't list from a descriptor like `fdopendir(3)`.

use std::os::fd::{AsFd, AsRawFd};

use itertools::Itertools;
use nix::{
    dir::{self, Dir, Type},
    errno::Errno,
};
use rustix::fs::{FileType, RawDirEntry};

/// An entry of a directory listing.
#[derive(Debug)]
pub struct Entry {
    pub name: String,

    /// The type of the entry, or `None` when the listing doesn't know it.
    pub kind: Option<Type>,

    pub inode: u64,
}

impl From<dir::Entry> for Entry {
    fn from(entry: dir::Entry) -> Self {
        Self {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind: entry.file_type(),
            inode: entry.ino(),
        }
    }
}

impl From<RawDirEntry<'_>> for Entry {
    fn from(entry: RawDirEntry<'_>) -> Self {
        let kind = match entry.file_type() {
            FileType::Fifo => Some(Type::Fifo),
            FileType::CharacterDevice => Some(Type::CharacterDevice),
            FileType::Directory => Some(Type::Directory),
            FileType::BlockDevice => Some(Type::BlockDevice),
            FileType::RegularFile => Some(Type::File),
            FileType::Symlink => Some(Type::Symlink),
            FileType::Socket => Some(Type::Socket),
            FileType::Unknown => None,
        };

        Self {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind,
            inode: entry.ino(),
        }
    }
}

/// Lists `dir` with `readdir` to its end. Fails with the error of the first `readdir` that fails.
pub fn list(dir: Dir) -> nix::Result<Vec<Entry>> {
    dir.into_iter().map_ok(Entry::from).collect()
}

/// Lists the entries of `directory` from its offset into `buffer` with the raw `getdents64(2)`,
/// and returns how many bytes of records it wrote.
pub fn getdents64(directory: impl AsFd, buffer: &mut [u8]) -> nix::Result<usize> {
    // SAFETY: the kernel writes at most `buffer.len()` bytes into `buffer`.
    let len = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_getdents64,
            directory.as_fd().as_raw_fd(),
            buffer.as_mut_ptr(),
            buffer.len(),
        )
    })?;

    Ok(len as usize)
}
