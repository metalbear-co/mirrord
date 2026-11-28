//! Checks the reads of a remote file after each kind of `lseek`: from the start, from the offset,
//! backwards, from the end and past the end, and that the `lseek`s before the start fail with
//! `EINVAL` and keep the offset.
//!
//! The program takes the path of a remote file of `<size>` bytes of [`served_content`], at least
//! 25 bytes.

use std::path::PathBuf;

use clap::Parser;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    unistd::{Whence, lseek, read},
};

use super::{open_remote, served_content};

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
    let mut buffer = [0; 100];
    let size = size as i64;

    assert_eq!(
        lseek(&file, 10, Whence::SeekSet),
        Ok(10),
        "lseek(10, SEEK_SET) should return 10"
    );
    assert_eq!(
        read(&file, &mut buffer[..5]),
        Ok(5),
        "a read after SEEK_SET should read 5 bytes"
    );
    assert_eq!(
        buffer[..5],
        data[10..15],
        "a read after SEEK_SET should read at 10"
    );

    assert_eq!(
        lseek(&file, 5, Whence::SeekCur),
        Ok(20),
        "lseek(5, SEEK_CUR) should return 20"
    );
    assert_eq!(
        read(&file, &mut buffer[..5]),
        Ok(5),
        "a read after SEEK_CUR should read 5 bytes"
    );
    assert_eq!(
        buffer[..5],
        data[20..25],
        "a read after SEEK_CUR should read at 20"
    );

    assert_eq!(
        lseek(&file, -10, Whence::SeekCur),
        Ok(15),
        "lseek(-10, SEEK_CUR) should return 15"
    );
    assert_eq!(
        read(&file, &mut buffer[..1]),
        Ok(1),
        "a read after a backward SEEK_CUR should read 1 byte"
    );
    assert_eq!(
        buffer[0], data[15],
        "a read after a backward SEEK_CUR should read at 15"
    );

    assert_eq!(
        lseek(&file, 0, Whence::SeekEnd),
        Ok(size),
        "lseek(0, SEEK_END) should return the size"
    );
    assert_eq!(
        read(&file, &mut buffer),
        Ok(0),
        "a read after SEEK_END should return 0"
    );

    assert_eq!(
        lseek(&file, -7, Whence::SeekEnd),
        Ok(size - 7),
        "lseek(-7, SEEK_END) should return the size - 7"
    );
    assert_eq!(
        read(&file, &mut buffer),
        Ok(7),
        "a read after SEEK_END - 7 should read 7 bytes"
    );
    assert_eq!(
        buffer[..7],
        data[data.len() - 7..],
        "a read after SEEK_END - 7 should read the last 7 bytes"
    );

    assert_eq!(
        lseek(&file, size + 100, Whence::SeekSet),
        Ok(size + 100),
        "lseek past the end should succeed"
    );
    assert_eq!(
        read(&file, &mut buffer),
        Ok(0),
        "a read past the end should return 0"
    );

    assert_eq!(
        lseek(&file, -1, Whence::SeekSet),
        Err(Errno::EINVAL),
        "lseek(-1, SEEK_SET) should fail with EINVAL"
    );
    assert_eq!(
        lseek(&file, -size - 1, Whence::SeekEnd),
        Err(Errno::EINVAL),
        "lseek before the start should fail with EINVAL"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(size + 100),
        "a failed lseek should keep the offset"
    );
}
