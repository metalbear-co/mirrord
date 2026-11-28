//! Checks `readv`, `preadv` and `preadv2` of a remote file, including `preadv2` at the offset -1,
//! which reads at the file's offset.
//!
//! The program takes the path of a remote file of `<size>` bytes of [`served_content`], at least
//! 4119 bytes.

use std::{
    io::IoSliceMut,
    os::fd::{AsFd, AsRawFd},
    path::PathBuf,
};

use clap::Parser;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    sys::uio::{preadv, readv},
    unistd::{Whence, lseek},
};

use super::{open_remote, served_content};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file, which holds `size` bytes of the served content.
    file: PathBuf,

    size: usize,
}

/// `preadv2(2)` into one buffer, at `offset`, or at the file's offset when it's -1.
fn preadv2(fd: impl AsFd, buffer: &mut [u8], offset: i64) -> nix::Result<usize> {
    let iov = [libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    }];
    // SAFETY: the vector describes `buffer`, which outlives the call.
    let len = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_preadv2,
            fd.as_fd().as_raw_fd(),
            iov.as_ptr(),
            1,
            offset,
            0,
            0,
        )
    })?;

    Ok(len as usize)
}

pub fn main() {
    let Args { file, size } = Args::parse();
    let data = served_content(size);
    let file = open_remote(&file, OFlag::O_RDONLY);
    let (mut a, mut c, mut d) = ([0; 3], [0; 10], [0; 4096]);

    let read = readv(
        &file,
        &mut [
            IoSliceMut::new(&mut a),
            IoSliceMut::new(&mut []),
            IoSliceMut::new(&mut c),
            IoSliceMut::new(&mut d),
        ],
    );
    assert_eq!(
        read,
        Ok(4109),
        "readv of 3 + 0 + 10 + 4096 bytes should fill the buffers"
    );
    assert_eq!(
        (&a[..], &c[..]),
        (&data[..3], &data[3..13]),
        "readv of 3 + 0 + 10 + 4096 bytes should read the file's content"
    );
    assert!(
        d == data[13..4109],
        "readv of 3 + 0 + 10 + 4096 bytes should read the file's content into the last buffer"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(4109),
        "readv should advance the offset"
    );

    let read = preadv(
        &file,
        &mut [IoSliceMut::new(&mut a), IoSliceMut::new(&mut c)],
        1000,
    );
    assert_eq!(
        read,
        Ok(13),
        "preadv of 3 + 10 bytes at 1000 should fill the buffers"
    );
    assert_eq!(
        (&a[..], &c[..]),
        (&data[1000..1003], &data[1003..1013]),
        "preadv of 3 + 10 bytes at 1000 should read the file's content"
    );

    assert_eq!(
        preadv2(&file, &mut c, 2000),
        Ok(10),
        "preadv2 at 2000 should fill the buffer"
    );
    assert_eq!(
        c,
        data[2000..2010],
        "preadv2 at 2000 should read the file's content"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(4109),
        "preadv and preadv2 with an offset should not move the offset"
    );

    assert_eq!(
        preadv2(&file, &mut c, -1),
        Ok(10),
        "preadv2 at the offset -1 should fill the buffer"
    );
    assert_eq!(
        c,
        data[4109..4119],
        "preadv2 at the offset -1 should read at the file's offset"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(4119),
        "preadv2 at the offset -1 should advance the offset"
    );
}
