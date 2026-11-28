//! Checks that the supervisor closes each remote file in the intproxy once the program has
//! released it, when the program opens many files, which the test sees in its count of open remote
//! descriptors, see [`Checkpoints`]. The program makes `<sequential>` opens, reads and closes of
//! the remote file `/remote/hello.txt`, which the test serves, one after the other, and then holds
//! `<together>` descriptors of the file open at the same time.

use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

use clap::Parser;
use itertools::Itertools;

use super::{DUMMY_LINK_PREFIX, HELLO_CONTENT, checkpoints::Checkpoints, expect_hello};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The number of files that the program opens, reads and closes one after the other.
    sequential: usize,

    /// The number of files that the program then keeps open at the same time.
    together: usize,

    /// The directory where the test acknowledges each step.
    syncdir: Option<PathBuf>,
}

pub fn main() {
    let Args {
        sequential,
        together,
        syncdir,
    } = Args::parse();
    let checkpoints = Checkpoints {
        syncdir: syncdir.as_deref(),
    };
    let hello = Path::new("/remote/hello.txt");

    expect_hello("warm-up", File::open(hello).expect("open hello.txt"));
    checkpoints.reach("warm", 0);

    for index in 0..sequential {
        let content =
            fs::read(hello).unwrap_or_else(|error| panic!("open and read #{index}: {error}"));
        assert_eq!(
            content, HELLO_CONTENT,
            "read #{index} should return hello.txt"
        );
    }
    checkpoints.reach("seq-done", 0);

    {
        let files = (0..together)
            .map(|index| {
                File::open(hello).unwrap_or_else(|error| {
                    panic!("open #{index} of {together} at the same time: {error}")
                })
            })
            .collect_vec();
        for (index, mut file) in files.iter().enumerate() {
            let mut start = [0; 5];
            file.read_exact(&mut start)
                .unwrap_or_else(|error| panic!("read of #{index}: {error}"));
            assert_eq!(&start, b"Hello", "#{index} should start with Hello");
        }
        if let [first, second, ..] = files.as_slice() {
            let (mut first, mut second): (&File, &File) = (first, second);
            first
                .seek(SeekFrom::Start(10))
                .expect("lseek the first file");
            let mut byte = [0];
            second.read_exact(&mut byte).expect("read the second file");
            assert_eq!(&byte, b" ", "each file should have its own offset");
        }

        let targets = files
            .iter()
            .map(|file| {
                fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
                    .map(|target| target.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect_vec();
        let dummies = targets
            .iter()
            .filter(|target| target.starts_with(DUMMY_LINK_PREFIX))
            .count();
        assert_eq!(dummies, together, "the descriptors should be dummies");
        assert!(
            targets.iter().all_unique(),
            "the dummies should be distinct"
        );
        checkpoints.reach("together", together);
    }
    checkpoints.reach("together-closed", 0);
}
