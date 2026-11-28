//! Checks that private mappings and read-only shared mappings of a remote file have its content
//! and outlive the descriptor, and that the shared mappings that could write to the file, and
//! mappings of a directory, fail with `ENODEV`.
//!
//! The program takes the path of a remote file of `<size>` bytes of [`served_content`], more than
//! two pages, and the path of a remote directory. The test fails any write to the file, so a write
//! to a private mapping must stay in the program's memory.

use core::assert_matches;
use std::path::PathBuf;

use clap::Parser;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    sys::mman::{MapFlags, ProtFlags},
};

use super::{mapping::Mapping, open_remote, served_content};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file, which holds `size` bytes of the served content.
    file: PathBuf,

    size: usize,

    /// The remote directory.
    dir: PathBuf,
}

pub fn main() {
    let Args { file, size, dir } = Args::parse();
    let data = served_content(size);
    let page = rustix::param::page_size();
    assert!(size > 2 * page, "the file should be larger than two pages");

    let private = {
        let file = open_remote(&file, OFlag::O_RDONLY);

        let private = Mapping::file(&file, size, ProtFlags::PROT_READ, MapFlags::MAP_PRIVATE, 0)
            .expect("mmap(PROT_READ, MAP_PRIVATE)");
        assert!(
            private.bytes() == data,
            "a MAP_PRIVATE PROT_READ mapping should have the file's content"
        );

        let at_page = Mapping::file(
            &file,
            page,
            ProtFlags::PROT_READ,
            MapFlags::MAP_PRIVATE,
            page as i64,
        )
        .unwrap_or_else(|error| panic!("mmap(PROT_READ, MAP_PRIVATE, offset {page}): {error}"));
        assert!(
            at_page.bytes() == &data[page..2 * page],
            "the mapping at the offset {page} should have the file's content there"
        );

        let shared = Mapping::file(&file, size, ProtFlags::PROT_READ, MapFlags::MAP_SHARED, 0)
            .expect("mmap(PROT_READ, MAP_SHARED)");
        assert!(
            shared.bytes() == data,
            "a MAP_SHARED PROT_READ mapping should have the file's content"
        );

        let mut copy = Mapping::file(
            &file,
            size,
            ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
            MapFlags::MAP_PRIVATE,
            0,
        )
        .expect("mmap(PROT_READ | PROT_WRITE, MAP_PRIVATE) of an O_RDONLY descriptor");
        copy.bytes_mut()[..5].copy_from_slice(b"XXXXX");
        assert!(
            copy.bytes()[..5] == *b"XXXXX" && copy.bytes()[5..] == data[5..],
            "the private copy should be writable"
        );

        private
    };

    assert!(
        private.bytes() == data,
        "the private mapping should stay intact after the close of the descriptor (copy on write)"
    );

    {
        let file = open_remote(&file, OFlag::O_RDWR);
        let shared_writable = Mapping::file(
            &file,
            size,
            ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
            MapFlags::MAP_SHARED,
            0,
        );
        assert_matches!(
            shared_writable.map(drop),
            Err(Errno::ENODEV),
            "mmap(PROT_READ | PROT_WRITE, MAP_SHARED) should fail with ENODEV"
        );

        // Neither does a shared read-only mapping of a writable descriptor, which `mprotect`
        // could make writable without the supervisor seeing it.
        let shared = Mapping::file(&file, size, ProtFlags::PROT_READ, MapFlags::MAP_SHARED, 0);
        assert_matches!(
            shared.map(drop),
            Err(Errno::ENODEV),
            "mmap(PROT_READ, MAP_SHARED) of an O_RDWR descriptor should fail with ENODEV"
        );
    }

    let mapping = Mapping::file(
        open_remote(&dir, OFlag::O_RDONLY | OFlag::O_DIRECTORY),
        page,
        ProtFlags::PROT_READ,
        MapFlags::MAP_PRIVATE,
        0,
    );
    assert_matches!(
        mapping.map(drop),
        Err(Errno::ENODEV),
        "an mmap of a directory should fail with ENODEV"
    );
}
