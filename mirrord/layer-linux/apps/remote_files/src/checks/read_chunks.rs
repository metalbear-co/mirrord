//! Checks that every read of a remote file returns all that it can, from reads of a byte to reads
//! of a MiB, to the end of the file, and that the reads at the end return 0.
//!
//! The program takes the path of a remote file of `<size>` bytes of [`served_content`]. The check
//! reads with nix's `read` rather than `std::io::Read::read_to_end`, because it checks the count
//! that each call returns.

use std::path::PathBuf;

use clap::Parser;
use nix::{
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
    const CHUNKS: [usize; 7] = [1, 7, 4096, 3, 65536, 1000, 2];
    const MIB: usize = 1 << 20;

    let Args { file, size } = Args::parse();
    let data = served_content(size);
    let file = open_remote(&file, OFlag::O_RDONLY);
    let mut buffer = vec![0; size + MIB];

    let mut total = 0;
    let mut calls = 0;
    loop {
        let chunk = CHUNKS[calls % CHUNKS.len()];
        let len = read(&file, &mut buffer[total..total + chunk])
            .unwrap_or_else(|error| panic!("read({chunk}) at {total}: {error}"));
        if len == 0 {
            break;
        }
        let expected = chunk.min(size - total);
        assert_eq!(
            len, expected,
            "read({chunk}) at {total} should read all that it can"
        );
        total += len;
        calls += 1;
    }
    assert_eq!(
        total, size,
        "reads in chunks of 1 B to 64 KiB should read the whole file, in {calls} calls"
    );
    assert!(
        buffer[..total] == data,
        "reads in chunks of 1 B to 64 KiB should read the file's content"
    );

    assert_eq!(
        read(&file, &mut buffer[..10]),
        Ok(0),
        "a read at the end should return 0"
    );
    assert_eq!(
        read(&file, &mut buffer[..0]),
        Ok(0),
        "a read of 0 bytes should return 0"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(size as i64),
        "the offset should be at the end"
    );

    // The reads take 1 MiB each, the most that the supervisor asks the remote for in one request.
    assert_eq!(
        lseek(&file, 0, Whence::SeekSet),
        Ok(0),
        "lseek to the start"
    );
    let mut total = 0;
    while let Ok(len @ 1..) = read(&file, &mut buffer[total..total + MIB]) {
        total += len;
    }
    assert_eq!(total, size, "reads of 1 MiB should read the whole file");
    assert!(
        buffer[..size] == data,
        "reads of 1 MiB should read the file's content"
    );
}
