//! Checks that the reads and writes of a remote file that the access mode of its open doesn't
//! allow fail with `EBADF`, as in the kernel, because the remote file may be open for more.
//!
//! The program takes the path of a remote file. The test fails any write to the file.

use std::path::PathBuf;

use clap::Parser;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    unistd::{read, write},
};

use super::open_remote;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file.
    file: PathBuf,
}

pub fn main() {
    let path = Args::parse().file;

    let read_only = open_remote(&path, OFlag::O_RDONLY);
    assert_eq!(
        write(&read_only, b"x"),
        Err(Errno::EBADF),
        "a write to an O_RDONLY descriptor should fail with EBADF"
    );

    let write_only = open_remote(&path, OFlag::O_WRONLY);
    assert_eq!(
        read(&write_only, &mut [0; 1]),
        Err(Errno::EBADF),
        "a read from an O_WRONLY descriptor should fail with EBADF"
    );
}
