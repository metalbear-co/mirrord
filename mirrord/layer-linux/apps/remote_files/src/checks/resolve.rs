//! Checks the resolve flags of `openat2` on remote paths: `RESOLVE_NO_SYMLINKS` checks every
//! component of the path, `RESOLVE_NO_MAGICLINKS` fails an open through a magic link, and
//! `RESOLVE_NO_XDEV`, or `RESOLVE_BENEATH` from a remote directory, fail with `EINVAL`. Also checks
//! `openat2` with an unknown flag, and a `..` after a symlink, which leads to the parent of the
//! symlink's target.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

use nix::{
    NixPath,
    errno::Errno,
    fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, openat2},
    sys::stat::Mode,
    unistd::{mkdir, symlinkat},
};

use super::{Remote, content::expect_file, fresh_path};

/// Checks that `openat2(dir, path)` with the resolve flags `resolve` returns `expected`.
fn check_resolve(
    dir: BorrowedFd,
    path: &(impl NixPath + std::fmt::Debug + ?Sized),
    resolve: ResolveFlag,
    expected: nix::Result<()>,
) {
    let how = OpenHow::new()
        .flags(OFlag::O_RDONLY | OFlag::O_CLOEXEC)
        .resolve(resolve);
    let opened = openat2(dir, path, how).map(drop);
    assert_eq!(
        opened,
        expected,
        "openat2({}, {path:?}, {resolve:?}) should return {expected:?}",
        dir.as_raw_fd()
    );
}

pub fn main() {
    let remote = &Remote::start();

    let dir = fresh_path("resolve");
    let mode = Mode::from_bits_truncate(0o755);
    mkdir(&remote.backing_path(&dir), mode)
        .and_then(|()| mkdir(&remote.backing_path(format!("{dir}/sub")), mode))
        .and_then(|()| mkdir(&remote.backing_path(format!("{dir}/sub/inner")), mode))
        .unwrap_or_else(|error| panic!("mkdir({dir}/sub/inner): {error}"));
    remote.write_backing(format!("{dir}/sub/file"), b"file\n");
    remote.write_backing(format!("{dir}/file"), b"outer\n");
    // `link` leads to `sub`, `deep` to `sub/inner`, and `sub/flink` to `sub/file`.
    for (target, link) in [
        ("sub", "link"),
        ("sub/inner", "deep"),
        ("file", "sub/flink"),
    ] {
        let link = remote.backing_path(format!("{dir}/{link}"));
        symlinkat(target, AT_FDCWD, &link)
            .unwrap_or_else(|error| panic!("symlink({}): {error}", link.display()));
    }

    let file = remote.path(format!("{dir}/sub/file"));
    check_resolve(AT_FDCWD, &file, ResolveFlag::RESOLVE_NO_SYMLINKS, Ok(()));
    check_resolve(AT_FDCWD, &file, ResolveFlag::RESOLVE_NO_MAGICLINKS, Ok(()));
    let through_link = remote.path(format!("{dir}/link/file"));
    check_resolve(AT_FDCWD, &through_link, ResolveFlag::empty(), Ok(()));
    // The kernel resolves a `..` after a symlink from the symlink's target, so `deep/..` is `sub`
    // rather than the directory that holds `deep`.
    expect_file(
        "a read of deep/../file should read sub/file",
        &remote.path(format!("{dir}/deep/../file")),
        b"file\n",
    );
    for path in ["link/file", "link/../sub/file", "link/", "sub/flink"] {
        check_resolve(
            AT_FDCWD,
            &remote.path(format!("{dir}/{path}")),
            ResolveFlag::RESOLVE_NO_SYMLINKS,
            Err(Errno::ELOOP),
        );
    }

    // An unknown flag fails the open before it truncates the file, even one that the `int` flags
    // of `open` can't hold, and so `OFlag` can't either.
    // SAFETY: `open_how` holds integers, which are valid when zeroed.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_WRONLY | libc::O_TRUNC | libc::O_CLOEXEC) as u64 | (1 << 40);
    let opened = file
        .with_nix_path(|file| {
            // SAFETY: the kernel only reads the path and `how`, which outlive the call.
            let fd = Errno::result(unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    libc::AT_FDCWD,
                    file.as_ptr(),
                    &how,
                    size_of::<libc::open_how>(),
                )
            });
            fd.map(|fd| {
                // SAFETY: the open returned the descriptor, which nothing else owns.
                let _opened = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
            })
        })
        .and_then(|opened| opened);
    assert_eq!(
        opened,
        Err(Errno::EINVAL),
        "openat2 with an unknown flag should fail with EINVAL"
    );
    remote.expect_backing(
        "after a failed openat2 with an unknown flag",
        format!("{dir}/sub/file"),
        b"file\n",
    );

    let directory = remote.open(&dir, OFlag::O_RDONLY | OFlag::O_DIRECTORY);
    let directory = directory.as_fd();
    check_resolve(
        directory,
        "sub/file",
        ResolveFlag::RESOLVE_NO_SYMLINKS,
        Ok(()),
    );
    check_resolve(
        directory,
        "link/file",
        ResolveFlag::RESOLVE_NO_SYMLINKS,
        Err(Errno::ELOOP),
    );
    // An absolute path never resolves beneath a directory.
    check_resolve(
        directory,
        "/",
        ResolveFlag::RESOLVE_BENEATH,
        Err(Errno::EXDEV),
    );
    check_resolve(
        AT_FDCWD,
        &file,
        ResolveFlag::RESOLVE_NO_XDEV,
        Err(Errno::EINVAL),
    );
    check_resolve(
        directory,
        "sub/file",
        ResolveFlag::RESOLVE_BENEATH,
        Err(Errno::EINVAL),
    );
}
