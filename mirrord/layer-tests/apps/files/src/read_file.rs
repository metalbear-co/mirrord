//! Reads a file in every way that a program reads a file, and checks that each read returns the
//! part of the content that it should: `read` in small chunks to the end of the file, `pread`,
//! `readv`, `preadv`, and `read` after an `lseek` from the start, from the current offset and from
//! the end: `read-file <path> <content>`. The program makes these syscalls with nix, because they
//! are the calls under test.

use std::{fs::File, io::IoSliceMut, path::PathBuf};

use clap::Parser;
use nix::{
    sys::uio::{pread, preadv, readv},
    unistd::{Whence, lseek, read},
};

#[derive(Parser)]
struct Arguments {
    /// The file to read.
    path: PathBuf,

    /// The content of the file, longer than the offsets of the reads.
    content: String,
}

pub fn main() {
    let Arguments { path, content } = Arguments::parse();
    let expected = content.into_bytes();
    assert!(
        expected.len() > 8,
        "the content should be longer than 8 bytes"
    );
    let file = File::open(&path).expect("open the file");

    let mut content = Vec::new();
    let mut chunk = [0; 7];
    loop {
        let count = read(&file, &mut chunk).expect("read");
        if count == 0 {
            break;
        }
        content.extend_from_slice(&chunk[..count]);
    }
    assert_eq!(content, expected, "the reads in chunks to the end");

    let mut buffer = vec![0; expected.len()];
    let count = pread(&file, &mut buffer, 3).expect("pread");
    assert_eq!(buffer[..count], expected[3..], "pread from offset 3");

    assert_eq!(lseek(&file, 2, Whence::SeekSet).expect("lseek"), 2);
    assert_eq!(lseek(&file, 1, Whence::SeekCur).expect("lseek"), 3);
    let count = read(&file, &mut buffer[..2]).expect("read");
    assert_eq!(buffer[..count], expected[3..5], "read after lseek");

    let end = expected.len() as i64;
    assert_eq!(lseek(&file, -4, Whence::SeekEnd).expect("lseek"), end - 4);
    let count = read(&file, &mut buffer).expect("read");
    assert_eq!(
        buffer[..count],
        expected[expected.len() - 4..],
        "read after lseek from the end"
    );

    lseek(&file, 0, Whence::SeekSet).expect("lseek");
    let (mut first, mut second) = ([0; 4], vec![0; expected.len()]);
    let count = readv(
        &file,
        &mut [IoSliceMut::new(&mut first), IoSliceMut::new(&mut second)],
    )
    .expect("readv");
    let read_back = [first.as_slice(), second.as_slice()].concat();
    assert_eq!(read_back[..count], expected, "readv from the start");

    let (mut first, mut second) = ([0; 2], vec![0; expected.len()]);
    let count = preadv(
        &file,
        &mut [IoSliceMut::new(&mut first), IoSliceMut::new(&mut second)],
        1,
    )
    .expect("preadv");
    let read_back = [first.as_slice(), second.as_slice()].concat();
    assert_eq!(read_back[..count], expected[1..], "preadv from offset 1");
}
