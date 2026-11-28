//! Checks that a read of a remote file into a buffer that ends at an unmapped page returns the
//! bytes before the page, and moves the offset only past them, as the kernel does, and that a read
//! of none of them fails with `EFAULT` and keeps the offset. The supervisor writes the data into
//! the program's memory itself, so it must stop where the memory does.
//!
//! The program takes the path of a remote file of `<size>` bytes of [`served_content`], at least
//! 213 bytes.

use std::{os::fd::AsRawFd, path::PathBuf, ptr::NonNull, slice};

use clap::Parser;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    sys::mman::{ProtFlags, munmap},
    unistd::{Whence, lseek},
};

use super::{mapping::Mapping, open_remote, served_content};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file, which holds `size` bytes of the served content.
    file: PathBuf,

    size: usize,
}

pub fn main() {
    let Args { file, size } = Args::parse();
    let data = served_content(size);
    let file = open_remote(&file, OFlag::O_RDONLY);
    let page = rustix::param::page_size();
    let area = Mapping::anonymous(2 * page, ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
        .expect("mmap of 2 pages");
    // A slice can't point to unmapped memory, so the reads into the hole take raw pointers.
    let hole = area.as_ptr().wrapping_add(page);
    // SAFETY: nothing refers to the second page of the area, which the program never used.
    if let Some(hole) = NonNull::new(hole.cast()) {
        let _ = unsafe { munmap(hole, page) };
    }

    let _ = lseek(&file, 100, Whence::SeekSet);
    // SAFETY: the kernel checks the buffer, and fails with `EFAULT` where it's unmapped.
    let read = Errno::result(unsafe { libc::read(file.as_raw_fd(), hole.cast(), 10) });
    assert_eq!(
        read,
        Err(Errno::EFAULT),
        "a read into an unmapped buffer should fail with EFAULT"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(100),
        "a read that fails with EFAULT should keep the offset"
    );

    let before_hole = hole.wrapping_sub(3);
    // SAFETY: as above.
    let read = Errno::result(unsafe { libc::read(file.as_raw_fd(), before_hole.cast(), 10) })
        .map(|len| len as usize);
    let offset = lseek(&file, 0, Whence::SeekCur);
    // SAFETY: the 3 bytes before the hole are mapped, in the area's first page.
    let mapped = unsafe { slice::from_raw_parts(before_hole, 3) };
    let read_before_hole = match read {
        Ok(len @ 1..=3) => mapped[..len] == data[100..100 + len] && offset == Ok(100 + len as i64),
        _ => false,
    };
    assert!(
        read_before_hole,
        "a read into a buffer that ends at an unmapped page should return the 1 to 3 bytes before \
         the page, and move the offset past them, and returns {read:?}, with the offset at \
         {offset:?}"
    );

    let mut a = [0u8; 3];
    let iov = [
        libc::iovec {
            iov_base: a.as_mut_ptr().cast(),
            iov_len: a.len(),
        },
        libc::iovec {
            iov_base: hole.cast(),
            iov_len: 10,
        },
    ];
    let _ = lseek(&file, 200, Whence::SeekSet);
    // SAFETY: as above, and the first buffer is `a`, which outlives the call.
    let read = Errno::result(unsafe { libc::readv(file.as_raw_fd(), iov.as_ptr(), 2) });
    assert_eq!(
        read,
        Ok(3),
        "a readv whose second buffer is unmapped should fill only the first buffer"
    );
    assert_eq!(
        a,
        data[200..203],
        "a readv whose second buffer is unmapped should read the file's content"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(203),
        "a readv whose second buffer is unmapped should move the offset past the first buffer"
    );
}
