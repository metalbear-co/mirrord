//! Checks that the `*at` syscalls relative to a remote directory's descriptor, and the
//! descriptor's magic link, reach the directory after it has moved, even when another directory
//! took its old path.

use core::assert_matches;
use std::{
    fs::{self, File},
    io::Read,
    os::fd::AsRawFd,
};

use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, open, openat},
    sys::stat::{Mode, fstatat, mkdirat, stat},
    unistd::{UnlinkatFlags, mkdir, unlinkat},
};

use super::{Remote, fresh_path};

pub fn main() {
    let remote = &Remote::start();

    let old = fresh_path("old");
    let new = fresh_path("new");
    let mode = Mode::from_bits_truncate(0o755);
    mkdir(&remote.backing_path(&old), mode)
        .unwrap_or_else(|error| panic!("mkdir({}): {error}", remote.backing_path(&old).display()));
    remote.write_backing(format!("{old}/file"), b"moved\n");
    let dir = remote.open(&old, OFlag::O_RDONLY | OFlag::O_DIRECTORY);

    // The directory moves in the backing directory, as if another process of the remote moved
    // it, and another directory takes its old path.
    fs::rename(remote.backing_path(&old), remote.backing_path(&new))
        .expect("move the directory in the backing directory");
    mkdir(&remote.backing_path(&old), mode).expect("mkdir at the old path again");
    remote.write_backing(format!("{old}/file"), b"replacement\n");

    let mut file = File::from(
        openat(
            &dir,
            "file",
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .expect("openat(dirfd, file)"),
    );
    let mut content = String::new();
    file.read_to_string(&mut content).expect("read");
    assert_eq!(
        content, "moved\n",
        "openat(dirfd, file) should open the file in the moved directory"
    );

    let size = fstatat(&dir, "file", AtFlags::empty()).map(|stat| stat.st_size);
    assert_eq!(
        size,
        Ok(6),
        "fstatat(dirfd, file) should stat the file in the moved directory"
    );

    let moved = remote.backing_path(format!("{new}/sub"));
    mkdirat(&dir, "sub", mode).expect("mkdirat(dirfd, sub)");
    assert_eq!(
        stat(&moved).map(|stat| stat.st_mode & libc::S_IFMT),
        Ok(libc::S_IFDIR),
        "mkdirat should create {}",
        moved.display()
    );
    unlinkat(&dir, "sub", UnlinkatFlags::RemoveDir).expect("unlinkat(dirfd, sub, AT_REMOVEDIR)");
    assert_matches!(
        stat(&moved),
        Err(Errno::ENOENT),
        "unlinkat should remove {}",
        moved.display()
    );

    let moved = remote.backing_path(format!("{new}/file"));
    unlinkat(&dir, "file", UnlinkatFlags::NoRemoveDir).expect("unlinkat(dirfd, file)");
    assert_matches!(
        stat(&moved),
        Err(Errno::ENOENT),
        "unlinkat should remove {}",
        moved.display()
    );
    assert_matches!(
        stat(&remote.backing_path(format!("{old}/file"))),
        Ok(_),
        "{old}/file, in the directory that took the old path, should stay"
    );

    let magic_link = format!("/proc/self/fd/{}/created", dir.as_raw_fd());
    open(
        magic_link.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o644),
    )
    .unwrap_or_else(|error| panic!("open({magic_link}, O_CREAT): {error}"));
    let created = remote.backing_path(format!("{new}/created"));
    assert_matches!(
        stat(&created),
        Ok(_),
        "the open of the magic link should create {}",
        created.display()
    );
}
