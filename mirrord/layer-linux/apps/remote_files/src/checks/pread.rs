//! Checks that `pread` of a remote file reads at its offset, stops at the end of the file, and
//! doesn't move the file's offset, even when it reads several MiB, which the supervisor asks the
//! remote for in several requests.
//!
//! The program takes the path of a remote file of `<size>` bytes of [`served_content`], more than
//! 2 MiB.

use std::path::PathBuf;

use clap::Parser;
use nix::{
    fcntl::OFlag,
    sys::uio::pread,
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

pub fn main() {
    let Args { file, size } = Args::parse();
    let data = served_content(size);
    let file = open_remote(&file, OFlag::O_RDONLY);
    let mut buffer = vec![0; size];

    let preads = [
        (0, 100, 100),
        (50_000, 1000, 1000),
        (size - 10, 100, 10),
        (size, 100, 0),
        (size + 1000, 100, 0),
        (0, size, size),
        (1000, size, size - 1000),
    ];
    for (offset, len, expected) in preads {
        assert_eq!(
            pread(&file, &mut buffer[..len], offset as i64),
            Ok(expected),
            "pread of {len} bytes at {offset} should read {expected} bytes"
        );
        assert!(
            buffer[..expected] == data[offset.min(size)..][..expected],
            "pread of {len} bytes at {offset} should read the file's content"
        );
    }
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(0),
        "pread should not move the offset"
    );
}
