//! Checks that every way to stat a remote descriptor, `fstat`, `fstatat` and `statx` with
//! `AT_EMPTY_PATH`, and their raw syscalls, returns what `stat` of its path returns, for files and
//! directories. Also checks `F_GETFL`, `F_GETFD`, `fstatfs`, `fsync` and `fdatasync` of a remote
//! descriptor, and that an open of a file with `O_DIRECTORY` fails. The check makes the stat calls
//! and `fcntl` with nix or raw syscalls, because they are the calls under test.
//!
//! The program takes the path of a remote regular file of 1234 bytes with the mode 0640, and the
//! path of a remote directory, which the test serves with the same metadata to the stats of their
//! paths and of their descriptors.
use core::assert_matches;
use std::{
    ffi::c_long,
    fs::{self, File},
    mem::MaybeUninit,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    path::{Path, PathBuf},
};

use clap::Parser;
use nix::{
    NixPath,
    errno::Errno,
    fcntl::{AT_FDCWD, AtFlags, FcntlArg, OFlag, fcntl, open},
    sys::{
        stat::{FileStat, Mode, fstat, fstatat, stat},
        statfs::{fstatfs, statfs},
    },
};

use super::{DUMMY_LINK_PREFIX, open_remote};

/// Makes the raw stat syscall `call` into a zeroed buffer, and returns the buffer.
fn syscall_into<T>(call: impl FnOnce(*mut T) -> c_long) -> nix::Result<T> {
    let mut buffer = MaybeUninit::<T>::zeroed();
    Errno::result(call(buffer.as_mut_ptr()))?;
    // SAFETY: the stat structs hold integers, which are valid when zeroed.
    Ok(unsafe { buffer.assume_init() })
}

/// Checks that `got`, the stat of a descriptor that `what` made, matches `want`, the stat of the
/// descriptor's path.
fn compare_stat(what: &str, got: nix::Result<FileStat>, want: &FileStat) {
    let got = got.unwrap_or_else(|error| panic!("{what}: {error}"));
    let fields = |stat: &FileStat| {
        (
            stat.st_size,
            stat.st_mode,
            stat.st_ino,
            stat.st_dev,
            stat.st_nlink,
            stat.st_uid,
            stat.st_gid,
            stat.st_mtime,
            stat.st_mtime_nsec,
        )
    };
    assert_eq!(
        fields(&got),
        fields(want),
        "{what} should return the size, mode, inode, device, links, owner, group and mtime that \
         stat of the path returns"
    );
}

/// Checks that `got`, the `statx` of a descriptor that `what` made, matches `want`, the stat of
/// the descriptor's path.
fn compare_statx(what: &str, got: nix::Result<libc::statx>, want: &FileStat) {
    const MASK: u32 = libc::STATX_TYPE | libc::STATX_MODE | libc::STATX_SIZE;

    let got = got.unwrap_or_else(|error| panic!("{what}: {error}"));
    assert_eq!(
        got.stx_mask & MASK,
        MASK,
        "{what} should return the type, the mode and the size"
    );
    #[allow(
        clippy::useless_conversion,
        reason = "`st_nlink` is a `u64` on x86-64, and a `u32` on AArch64"
    )]
    let want_nlink: u64 = want.st_nlink.into();
    assert_eq!(
        (
            got.stx_size as i64,
            u32::from(got.stx_mode),
            got.stx_ino,
            u64::from(got.stx_nlink),
            got.stx_uid,
            got.stx_gid,
            got.stx_mtime.tv_sec,
            i64::from(got.stx_mtime.tv_nsec),
        ),
        (
            want.st_size,
            want.st_mode,
            want.st_ino,
            want_nlink,
            want.st_uid,
            want.st_gid,
            want.st_mtime,
            want.st_mtime_nsec,
        ),
        "{what} should return the size, mode, inode, links, owner, group and mtime that stat of \
         the path returns"
    );
}

/// Checks every way to stat `file`, a `kind` of descriptor, against `stat` of its `path`.
fn stat_fd_every_way(kind: &str, file: BorrowedFd, path: &Path) {
    let want = stat(path).unwrap_or_else(|error| panic!("stat({}): {error}", path.display()));
    let fd = file.as_raw_fd();

    compare_stat(&format!("{kind}: fstat"), fstat(file), &want);

    compare_stat(
        &format!("{kind}: raw fstat(2)"),
        // SAFETY: the kernel writes a `stat` into the buffer.
        syscall_into(|buffer| unsafe { libc::syscall(libc::SYS_fstat, fd, buffer) }),
        &want,
    );

    compare_stat(
        &format!("{kind}: fstatat(fd, \"\", AT_EMPTY_PATH)"),
        fstatat(file, "", AtFlags::AT_EMPTY_PATH),
        &want,
    );

    compare_stat(
        &format!("{kind}: raw newfstatat(fd, \"\", AT_EMPTY_PATH)"),
        // SAFETY: as above, and the path is a string.
        syscall_into(|buffer| unsafe {
            libc::syscall(
                libc::SYS_newfstatat,
                fd,
                c"".as_ptr(),
                buffer,
                libc::AT_EMPTY_PATH,
            )
        }),
        &want,
    );

    compare_statx(
        &format!("{kind}: statx(fd, \"\", AT_EMPTY_PATH)"),
        // SAFETY: the kernel writes a `statx` into the buffer, and the path is a string.
        syscall_into(|buffer| unsafe {
            libc::syscall(
                libc::SYS_statx,
                fd,
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                libc::STATX_BASIC_STATS,
                buffer,
            )
        }),
        &want,
    );

    compare_statx(
        &format!("{kind}: statx(AT_FDCWD, path)"),
        path.with_nix_path(|path| {
            // SAFETY: as above.
            syscall_into(|buffer| unsafe {
                libc::syscall(
                    libc::SYS_statx,
                    AT_FDCWD.as_raw_fd(),
                    path.as_ptr(),
                    0,
                    libc::STATX_BASIC_STATS,
                    buffer,
                )
            })
        })
        .and_then(|statx| statx),
        &want,
    );
}

/// Checks that `file` is a dummy, a memfd named `mirrord-remote-<id>`.
fn expect_dummy(what: &str, file: impl AsFd) {
    let link = format!("/proc/self/fd/{}", file.as_fd().as_raw_fd());
    let target = fs::read_link(&link).unwrap_or_else(|error| panic!("readlink({link}): {error}"));
    assert!(
        target.to_string_lossy().starts_with(DUMMY_LINK_PREFIX),
        "{what}: the descriptor should link to a dummy, {DUMMY_LINK_PREFIX}..., and links to {}",
        target.display()
    );
}

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote regular file of 1234 bytes with the mode 0640.
    file: PathBuf,

    /// The remote directory.
    dir: PathBuf,
}

pub fn main() {
    let Args { file: path, dir } = Args::parse();

    let path_stat = stat(&path).unwrap_or_else(|error| panic!("stat({}): {error}", path.display()));
    assert_eq!(
        (path_stat.st_mode, path_stat.st_size),
        (libc::S_IFREG | 0o640, 1234),
        "stat({}) should return a regular file of 1234 bytes with the mode 0640",
        path.display()
    );

    {
        let file = File::from(open_remote(&path, OFlag::O_RDONLY));
        expect_dummy("a remote file", &file);
        stat_fd_every_way("file", file.as_fd(), &path);

        let fd_statfs = fstatfs(&file).expect("fstatfs");
        let path_statfs = statfs(&path).expect("statfs(path)");
        assert_eq!(
            (fd_statfs.filesystem_type(), fd_statfs.block_size()),
            (path_statfs.filesystem_type(), path_statfs.block_size()),
            "fstatfs should return the type and the block size that statfs of the path returns"
        );
        assert!(
            fd_statfs.block_size() > 0,
            "fstatfs should return a block size"
        );
        file.sync_all().expect("fsync");
        file.sync_data().expect("fdatasync");
        assert_eq!(
            fcntl(&file, FcntlArg::F_GETFD),
            Ok(libc::FD_CLOEXEC),
            "F_GETFD of an O_CLOEXEC descriptor should return FD_CLOEXEC"
        );
    }
    // `open_remote` always sets `O_CLOEXEC`, which this check leaves out.
    let flags = open(&path, OFlag::O_RDONLY, Mode::empty())
        .and_then(|file| fcntl(&file, FcntlArg::F_GETFD));
    assert_eq!(
        flags,
        Ok(0),
        "F_GETFD of a descriptor without O_CLOEXEC should return 0"
    );

    // `F_GETFL` returns the access mode and the status flags.
    let modes = [
        OFlag::O_RDONLY,
        OFlag::O_WRONLY,
        OFlag::O_RDWR,
        OFlag::O_WRONLY | OFlag::O_APPEND,
        OFlag::O_RDWR | OFlag::O_APPEND,
        OFlag::O_RDONLY | OFlag::O_NONBLOCK,
    ];
    for mode in modes {
        let file = open_remote(&path, mode);
        let flags = fcntl(&file, FcntlArg::F_GETFL).map(|flags| {
            OFlag::from_bits_truncate(flags)
                & (OFlag::O_ACCMODE | OFlag::O_APPEND | OFlag::O_NONBLOCK)
        });
        assert_eq!(
            flags,
            Ok(mode),
            "F_GETFL of {mode:?} should return the flags of the open"
        );
    }

    {
        let file = open_remote(&dir, OFlag::O_RDONLY | OFlag::O_DIRECTORY);
        expect_dummy("a remote directory", &file);
        let mode = fstat(&file).expect("fstat of a directory").st_mode;
        assert_eq!(
            mode & libc::S_IFMT,
            libc::S_IFDIR,
            "fstat of a directory should return a directory, and returns the mode {mode:o}"
        );
        stat_fd_every_way("directory", file.as_fd(), &dir);
    }
    let mode = fstat(open_remote(&dir, OFlag::O_RDONLY))
        .expect("fstat of a directory opened without O_DIRECTORY")
        .st_mode;
    assert_eq!(
        mode & libc::S_IFMT,
        libc::S_IFDIR,
        "fstat of a directory opened without O_DIRECTORY should return a directory, and returns the mode {mode:o}"
    );
    let opened = open(
        &path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    assert_matches!(
        opened,
        Err(Errno::ENOTDIR),
        "open(file, O_DIRECTORY) should fail with ENOTDIR"
    );
}
