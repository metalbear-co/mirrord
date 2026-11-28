//! Checks that the program sees the changes that the remote makes right away, even through a
//! descriptor that was open before them. The program opens the file once, and checks that the
//! `n`th `pread` from the start returns the `n`th version of the content, and that the `fstat` and
//! the `lseek(SEEK_END)` that follow it return that version's size. The test changes the content
//! between the reads.

use std::{fs::File, path::PathBuf};

use clap::Parser;
use nix::{
    sys::{stat::fstat, uio::pread},
    unistd::{Whence, lseek},
};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program reads.
    path: PathBuf,

    /// The content of the file at each read, in order.
    versions: Vec<String>,
}

pub fn main() {
    let Args { path, versions } = Args::parse();
    let file = File::open(path).expect("the file opens");

    for (index, expected) in versions.into_iter().enumerate() {
        let mut buffer = [0; 255];
        let len = pread(&file, &mut buffer, 0).expect("pread");
        assert_eq!(
            String::from_utf8_lossy(&buffer[..len]),
            expected,
            "pread {index} should read the content of that time"
        );
        let size = fstat(&file).expect("fstat").st_size;
        assert_eq!(
            size as usize,
            expected.len(),
            "fstat {index} should return the new size"
        );
        let end = lseek(&file, 0, Whence::SeekEnd).expect("lseek");
        assert_eq!(
            end as usize,
            expected.len(),
            "SEEK_END {index} should use the new size"
        );
    }
}
