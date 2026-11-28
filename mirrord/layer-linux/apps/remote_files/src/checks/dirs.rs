//! Checks listings of remote directories with `readdir`, from a path and from a descriptor
//! (`fdopendir`), and with `getdents64` and a small buffer, and the `*at` syscalls relative to a
//! remote directory's descriptor.

use core::assert_matches;
use std::{
    ffi::OsString,
    fs::File,
    io::Read,
    mem::MaybeUninit,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    path::Path,
};

use itertools::Itertools;
use nix::{
    dir::{Dir, Type},
    errno::Errno,
    fcntl::{AT_FDCWD, AtFlags, OFlag, openat, readlinkat},
    sys::{
        mman::ProtFlags,
        stat::{Mode, fstatat, mkdirat, stat},
    },
    unistd::{AccessFlags, UnlinkatFlags, faccessat, mkdir, read, symlinkat, unlinkat, write},
};
use rustix::fs::RawDir;

use super::{
    Remote, fresh_path,
    listing::{self, Entry, getdents64},
    mapping::Mapping,
};

/// The type of an entry of the test directory: `.`, `..`, `f-000` to `f-299`, `sub-a`, `sub-b`,
/// `empty` and `link`.
fn expected_kind(name: &str) -> Type {
    if name.starts_with("f-") {
        Type::File
    } else if name == "link" {
        Type::Symlink
    } else {
        Type::Directory
    }
}

/// Checks that `listing` has each of `expected` exactly once, with its type, and nothing else.
fn check_listing(what: &str, listing: &[Entry], expected: &[String]) {
    let names = listing
        .iter()
        .map(|entry| entry.name.as_str())
        .sorted()
        .collect_vec();
    let expected_names = expected.iter().map(String::as_str).sorted().collect_vec();
    assert_eq!(
        names, expected_names,
        "{what}: should list the expected entries"
    );
    for entry in listing {
        assert!(
            entry
                .kind
                .is_none_or(|kind| kind == expected_kind(&entry.name)),
            "{what}: {} should have the type {:?}, and has {:?}",
            entry.name,
            expected_kind(&entry.name),
            entry.kind
        );
    }
}

/// Reads the whole file `file`, which a check opened with a `*at` syscall, as a string.
fn read_opened(what: &str, file: nix::Result<OwnedFd>) -> String {
    let mut content = String::new();
    File::from(file.unwrap_or_else(|error| panic!("{what}: {error}")))
        .read_to_string(&mut content)
        .unwrap_or_else(|error| panic!("{what}: read: {error}"));

    content
}

/// Lists `directory` with the raw `getdents64`, through rustix's `RawDir`, and a buffer of
/// `buffer_len` bytes. Returns the entries and the number of calls that returned some.
fn list_getdents(
    directory: impl AsFd,
    buffer_len: usize,
) -> rustix::io::Result<(Vec<Entry>, usize)> {
    let mut buffer = vec![MaybeUninit::uninit(); buffer_len];
    let mut directory = RawDir::new(directory, &mut buffer);
    let mut entries = Vec::new();
    let mut calls = 0;
    loop {
        // `RawDir` makes a call when it has returned every entry of the previous one.
        let calls_again = directory.is_buffer_empty();
        let Some(entry) = directory.next() else {
            return Ok((entries, calls));
        };
        entries.push(Entry::from(entry?));
        calls += usize::from(calls_again);
    }
}

pub fn main() {
    /// The number of regular files in the test directory.
    const FILES: usize = 300;

    let remote = &Remote::start();

    let dir = fresh_path("dir");
    let mode = Mode::from_bits_truncate(0o755);
    let backing = remote.backing_path(&dir);
    mkdir(&backing, mode).unwrap_or_else(|error| panic!("mkdir({}): {error}", backing.display()));
    let mut expected = vec![".".to_owned(), "..".to_owned()];
    for index in 0..FILES {
        let name = format!("f-{index:03}");
        remote.write_backing(format!("{dir}/{name}"), format!("{name}\n").as_bytes());
        expected.push(name);
    }
    for name in ["sub-a", "sub-b", "empty"] {
        let _ = mkdir(&remote.backing_path(format!("{dir}/{name}")), mode);
        expected.push(name.to_owned());
    }
    let link = remote.backing_path(format!("{dir}/link"));
    symlinkat("f-000", AT_FDCWD, &link)
        .unwrap_or_else(|error| panic!("symlink({}): {error}", link.display()));
    expected.push("link".to_owned());

    let list = |path: &Path| {
        Dir::open(
            path,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .and_then(listing::list)
        .unwrap_or_else(|error| panic!("readdir({}): {error}", path.display()))
    };

    check_listing("readdir", &list(&remote.path(&dir)), &expected);

    let directory = remote.open(&dir, OFlag::O_RDONLY | OFlag::O_DIRECTORY);
    list_with_getdents64(&directory, &expected);

    check_listing(
        "readdir of an empty directory",
        &list(&remote.path(format!("{dir}/empty"))),
        &[".".to_owned(), "..".to_owned()],
    );

    let mut buffer = [0; 512];
    let listed = getdents64(
        remote.open(format!("{dir}/f-000"), OFlag::O_RDONLY),
        &mut buffer,
    );
    assert_eq!(
        listed,
        Err(Errno::ENOTDIR),
        "getdents64 of a regular file should fail with ENOTDIR"
    );

    syscalls_relative_to(remote, &directory, &dir);

    let listing = openat(
        &directory,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .and_then(Dir::from_fd)
    .and_then(listing::list)
    .unwrap_or_else(|error| panic!("fdopendir(openat(dirfd, \".\")): {error}"));
    check_listing("fdopendir/readdir", &listing, &expected);

    let root = remote.root.display();
    let listing = list(&remote.root);
    let count = |names: &[&str]| {
        listing
            .iter()
            .filter(|entry| names.contains(&entry.name.as_str()))
            .count()
    };
    assert_eq!(
        [
            count(&[".", ".."]),
            count(&["hello.txt"]),
            count(&["config"]),
            count(&["data"])
        ],
        [2, 1, 1, 1],
        "readdir({root}): should list ., .., hello.txt, config and data, and lists {listing:?}"
    );
}

/// Lists `directory` with `getdents64` and a small buffer, which takes many calls, after a
/// `getdents64` into an unmapped buffer that fails with `EFAULT` and keeps the entries in the
/// stream, as the kernel does.
fn list_with_getdents64(directory: impl AsFd, expected: &[String]) {
    let directory = directory.as_fd();
    let hole = Mapping::anonymous(rustix::param::page_size(), ProtFlags::PROT_NONE).expect("mmap");
    // SAFETY: the kernel checks the buffer, and fails with `EFAULT`, as nothing is readable or
    // writable in it.
    let listed = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_getdents64,
            directory.as_raw_fd(),
            hole.as_ptr(),
            512,
        )
    });
    assert_eq!(
        listed,
        Err(Errno::EFAULT),
        "getdents64 into an unmapped buffer should fail with EFAULT"
    );

    let (listing, calls) =
        list_getdents(directory, 512).expect("getdents64 with a 512 byte buffer");
    assert!(
        calls > 5,
        "the listing with a 512 byte buffer should take more than 5 getdents64 calls, and took \
         {calls}"
    );
    check_listing("getdents64", &listing, expected);
    let zero_inodes = listing.iter().filter(|entry| entry.inode == 0).count();
    assert_eq!(zero_inodes, 0, "getdents64: no entry should have d_ino 0");

    let mut buffer = [0; 512];
    assert_eq!(
        getdents64(directory, &mut buffer),
        Ok(0),
        "getdents64 at the end should return 0"
    );
    // ext4 fails with `EINVAL` once the listing has reached its end, at an htree position past the
    // end.
    let read = read(directory, &mut buffer);
    assert_matches!(
        read,
        Err(Errno::EISDIR | Errno::EINVAL),
        "a read of a directory should fail with EISDIR"
    );
}

/// The `*at` syscalls relative to `directory`, the descriptor of the remote directory `dir`.
fn syscalls_relative_to(remote: &Remote, directory: impl AsFd, dir: &str) {
    let directory = directory.as_fd();

    let content = read_opened(
        "openat(dirfd, \"f-007\")",
        openat(
            directory,
            "f-007",
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ),
    );
    assert_eq!(
        content, "f-007\n",
        "openat(dirfd, \"f-007\") should read the file"
    );

    let file = openat(
        directory,
        "sub-a/new.txt",
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o644),
    )
    .unwrap_or_else(|error| panic!("openat(dirfd, \"sub-a/new.txt\", O_CREAT): {error}"));
    assert_eq!(
        write(&file, b"via openat\n"),
        Ok(11),
        "a write to the created file should write 11 bytes"
    );
    remote.expect_backing(
        "openat(dirfd, ..., O_CREAT)",
        format!("{dir}/sub-a/new.txt"),
        b"via openat\n",
    );

    let kind_of = |path, flags| {
        fstatat(directory, path, flags).map(|stat| (stat.st_mode & libc::S_IFMT, stat.st_size))
    };
    assert_eq!(
        kind_of("f-001", AtFlags::empty()),
        Ok((libc::S_IFREG, 6)),
        "fstatat(dirfd, \"f-001\") should return a regular file of 6 bytes"
    );
    assert_matches!(
        kind_of("sub-b", AtFlags::empty()),
        Ok((libc::S_IFDIR, _)),
        "fstatat(dirfd, \"sub-b\") should return a directory"
    );
    assert_matches!(
        kind_of("link", AtFlags::AT_SYMLINK_NOFOLLOW),
        Ok((libc::S_IFLNK, _)),
        "fstatat(dirfd, \"link\", AT_SYMLINK_NOFOLLOW) should return a symlink"
    );
    assert_eq!(
        kind_of("missing", AtFlags::empty()),
        Err(Errno::ENOENT),
        "fstatat(dirfd, \"missing\") should fail with ENOENT"
    );

    faccessat(directory, "f-002", AccessFlags::R_OK, AtFlags::empty())
        .expect("faccessat(dirfd, \"f-002\", R_OK)");

    assert_eq!(
        readlinkat(directory, "link"),
        Ok(OsString::from("f-000")),
        "readlinkat(dirfd, \"link\") should return f-000"
    );

    mkdirat(directory, "made", Mode::from_bits_truncate(0o755)).expect("mkdirat(dirfd, \"made\")");
    let made = stat(&remote.backing_path(format!("{dir}/made")));
    assert_eq!(
        made.map(|stat| stat.st_mode & libc::S_IFMT),
        Ok(libc::S_IFDIR),
        "mkdirat should create the backing directory"
    );

    unlinkat(directory, "sub-a/new.txt", UnlinkatFlags::NoRemoveDir)
        .expect("unlinkat(dirfd, \"sub-a/new.txt\")");
    unlinkat(directory, "made", UnlinkatFlags::RemoveDir)
        .expect("unlinkat(dirfd, \"made\", AT_REMOVEDIR)");
    let removed = stat(&remote.backing_path(format!("{dir}/sub-a/new.txt")));
    assert_matches!(
        removed,
        Err(Errno::ENOENT),
        "unlinkat should remove the backing file"
    );

    let sub = openat(
        directory,
        "sub-b",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .expect("openat(dirfd, \"sub-b\")");
    let content = read_opened(
        "openat(<fd of sub-b>, \"../f-003\")",
        openat(
            &sub,
            "../f-003",
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ),
    );
    assert_eq!(
        content, "f-003\n",
        "openat(<fd of sub-b>, \"../f-003\") should read the file"
    );
}
