//! Checks that the copies of a remote descriptor that `dup`, `fcntl(F_DUPFD_CLOEXEC)` and `dup2`
//! make, and the ones of a forked or executed child, share the file's offset for reads and
//! `lseek`, and that separate opens, including opens of the descriptor's magic link, don't.
//!
//! The program takes the path of a remote file that holds `0123456789`. With `--child <fd>`, the
//! program is instead the child that the check executes, see [`child`].

use core::assert_matches;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::fd::{AsRawFd, FromRawFd, RawFd},
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::Parser;
use layer_linux_apps_common::process::{Child, exec_self};
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl, open},
    sys::{stat::Mode, wait::WaitStatus},
    unistd::{dup, dup2_raw},
};

use super::open_remote;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file, which holds `0123456789`.
    #[arg(required_unless_present = "child")]
    file: Option<PathBuf>,

    /// Runs as the child that the check executes, which reads this inherited descriptor.
    #[arg(long)]
    child: Option<RawFd>,
}

pub fn main() -> ExitCode {
    let args = Args::parse();
    match args.child {
        Some(fd) => child(fd),

        None => {
            run(&args.file.expect("clap requires the file without --child"));
            ExitCode::SUCCESS
        }
    }
}

/// Reads exactly `N` bytes from `file`, at its offset.
fn read_bytes<const N: usize>(mut file: &File) -> [u8; N] {
    let mut buffer = [0; N];
    file.read_exact(&mut buffer).expect("read");
    buffer
}

/// The offset of `file`, from `lseek(SEEK_CUR)`.
fn offset(mut file: &File) -> u64 {
    file.stream_position().expect("lseek(SEEK_CUR)")
}

/// `share --child <fd>`, which the check executes: reads 3 bytes of the inherited descriptor `fd`,
/// which must be `234`, the bytes at the parent's offset.
fn child(fd: RawFd) -> ExitCode {
    // SAFETY: the parent passed the descriptor to this process, which owns it now.
    let file = unsafe { File::from_raw_fd(fd) };
    assert_eq!(
        &read_bytes::<3>(&file),
        b"234",
        "the executed child should read at the parent's offset"
    );

    ExitCode::SUCCESS
}

fn run(path: &Path) {
    // `dup`, `fcntl(F_DUPFD_CLOEXEC)` and `dup2` share the offset. The check makes these calls
    // itself, rather than std's `try_clone`, because they are the calls under test.
    {
        let file = File::from(open_remote(path, OFlag::O_RDONLY));
        let copy = File::from(dup(&file).expect("dup"));
        assert_eq!(
            &read_bytes::<3>(&copy),
            b"012",
            "a read through a dup should start at 0"
        );
        assert_eq!(
            offset(&file),
            3,
            "the read through the dup should advance the original's offset"
        );
        assert_eq!(
            &read_bytes::<2>(&file),
            b"34",
            "a read through the original should continue at 3"
        );

        let high_copy =
            fcntl(&file, FcntlArg::F_DUPFD_CLOEXEC(50)).expect("fcntl(F_DUPFD_CLOEXEC, 50)");
        // SAFETY: `fcntl` made the descriptor, which nothing else owns.
        let high_copy = unsafe { File::from_raw_fd(high_copy) };
        assert!(
            high_copy.as_raw_fd() >= 50,
            "F_DUPFD_CLOEXEC(50) should give 50 or more"
        );
        assert_eq!(
            &read_bytes::<1>(&high_copy),
            b"5",
            "a read through fcntl(F_DUPFD_CLOEXEC) should continue at 5"
        );

        // SAFETY: nothing else in the program uses descriptor 77.
        let copy_77 = File::from(unsafe { dup2_raw(&file, 77) }.expect("dup2(fd, 77)"));
        assert_eq!(
            &read_bytes::<1>(&copy_77),
            b"6",
            "a read through dup2 should continue at 6"
        );
        assert_eq!(offset(&copy), 7, "all the copies should share the offset");
        (&copy_77)
            .seek(SeekFrom::Start(1))
            .expect("lseek(1, SEEK_SET)");
        assert_eq!(
            offset(&high_copy),
            1,
            "an lseek through one copy should move all of them"
        );
    }

    // Separate opens have separate offsets.
    {
        let a = File::from(open_remote(path, OFlag::O_RDONLY));
        let b = File::from(open_remote(path, OFlag::O_RDONLY));
        assert_eq!(
            &read_bytes::<3>(&a),
            b"012",
            "the first open should read from 0"
        );
        assert_eq!(
            &read_bytes::<3>(&b),
            b"012",
            "two separate opens should have separate offsets"
        );
    }

    // An open of `/proc/self/fd/<fd>` opens the file again, with its own offset and access mode.
    {
        let file = File::from(open_remote(path, OFlag::O_RDWR));
        read_bytes::<2>(&file);
        let magic_link = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut reopened =
            File::open(&magic_link).unwrap_or_else(|error| panic!("open({magic_link}): {error}"));
        assert_eq!(
            reopened.metadata().expect("fstat").len(),
            10,
            "the reopened file should have the file's size"
        );
        assert_eq!(
            &read_bytes::<3>(&reopened),
            b"012",
            "the reopened file should read from its own offset"
        );
        assert_eq!(offset(&file), 2, "the first open should keep its offset");
        let written = reopened.write(b"x").map_err(|error| error.raw_os_error());
        assert_eq!(
            written,
            Err(Some(libc::EBADF)),
            "a write to the reopened O_RDONLY file should fail with EBADF"
        );
    }

    // The read and the lseek of a forked child move the parent's offset.
    {
        let file = File::from(open_remote(path, OFlag::O_RDONLY));
        assert_eq!(
            &read_bytes::<1>(&file),
            b"0",
            "a read before the fork should start at 0"
        );
        // SAFETY: the checks don't spawn threads.
        let child = unsafe {
            Child::fork(|| {
                assert_eq!(
                    &read_bytes::<4>(&file),
                    b"1234",
                    "the forked child should continue at the parent's offset"
                );
                0
            })
        };
        assert_matches!(
            child.expect("fork").wait(),
            Ok(WaitStatus::Exited(_, 0)),
            "the forked child should read \"1234\" and exit with 0"
        );
        assert_eq!(
            &read_bytes::<2>(&file),
            b"56",
            "the parent should continue at the child's offset (5)"
        );
        // SAFETY: the checks don't spawn threads.
        let child = unsafe {
            Child::fork(|| {
                (&file)
                    .seek(SeekFrom::Start(9))
                    .expect("lseek(9, SEEK_SET)");
                0
            })
        };
        assert_matches!(
            child.expect("fork").wait(),
            Ok(WaitStatus::Exited(_, 0)),
            "the child that seeks should exit with 0"
        );
        assert_eq!(
            offset(&file),
            9,
            "an lseek in a child should move the parent's offset"
        );
    }

    // The descriptor survives an execution, with its offset. The check opens it with nix, because
    // std's open always sets `O_CLOEXEC`.
    let file = File::from(
        open(path, OFlag::O_RDONLY, Mode::empty())
            .unwrap_or_else(|error| panic!("open({}): {error}", path.display())),
    );
    assert_eq!(
        &read_bytes::<2>(&file),
        b"01",
        "a read before the execution should start at 0"
    );
    let fd = file.as_raw_fd().to_string();
    // SAFETY: the checks don't spawn threads.
    let child = unsafe {
        Child::fork(|| {
            panic!(
                "execute the program again: {}",
                exec_self("share", &["--child", &fd])
            )
        })
    };
    assert_matches!(
        child.expect("fork").wait(),
        Ok(WaitStatus::Exited(_, 0)),
        "the executed child should read \"234\" and exit with 0"
    );
    assert_eq!(
        &read_bytes::<1>(&file),
        b"5",
        "the parent should continue at the executed child's offset (5)"
    );
}
