//! The check programs, which use remote files and check what they observe. A failed check panics,
//! which ends the program with the check's message, see [`layer_linux_apps_common`].
//!
//! The checks run under the seccomp layer, where the files under `/remote` are remote. Most of
//! them run against remote files that the test serves itself, with fixed contents and metadata,
//! so they take the paths, and the sizes of the files whose content is [`served_content`], as
//! arguments, or use the fixed paths that their docs name.
//!
//! The others, [`copy`], [`dirs`], [`local_mix`], [`moved_dir`], [`resolve`] and
//! [`write`](mod@write), make sequences of operations whose results depend on each other, like
//! writes, truncations and appends from several processes followed by reads, or moves and
//! symlinks followed by lookups. So they run against the fake intproxy's remote filesystem, which
//! has the semantics of a real one, and which keeps the files in a local directory, the backing
//! directory, which `REMOTE_BACKING` names. They change and read the backing files directly, at
//! paths that stay local, see [`Remote`]. `RF_WATCHDOG_SECS` sets the time after which the
//! watchdog fails one of them that hangs, 60 seconds by default.

mod checkpoints;
mod content;
mod listing;
mod mapping;

pub mod changes;
pub mod copy;
pub mod dirs;
pub mod local_mix;
pub mod many;
pub mod meta;
pub mod mmap;
pub mod moved_dir;
pub mod pread;
pub mod read_access;
pub mod read_chunks;
pub mod read_seek;
pub mod read_unmapped;
pub mod read_vectors;
pub mod release;
pub mod resolve;
pub mod share;
pub mod share_write;
pub mod special;
pub mod stat;
pub mod write;

use std::{
    env, fs,
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
    process,
};

use layer_linux_apps_common::arm_watchdog;
use nix::{
    fcntl::{OFlag, open},
    sys::{stat::Mode, uio::pread},
};

use self::content::expect_file;

/// The content of `/remote/hello.txt`, which the tests serve, and which the fake intproxy's remote
/// filesystem holds.
const HELLO_CONTENT: &[u8] = b"Hello from the remote filesystem!\n";

/// The first `len` bytes of the files that the tests serve with a formula rather than a fixed
/// content, because they're large: the byte at each offset is the offset modulo 251. The tests
/// make the same bytes. 251 is a prime, so the bytes repeat at no power of two, like the size of a
/// page, and a read at a wrong offset gets other bytes.
fn served_content(len: usize) -> Vec<u8> {
    (0..len).map(|offset| (offset % 251) as u8).collect()
}

/// Opens the remote file at `path` with `flags` and `O_CLOEXEC`. Panics if the open fails.
fn open_remote(path: &Path, flags: OFlag) -> OwnedFd {
    open(path, flags | OFlag::O_CLOEXEC, Mode::empty())
        .unwrap_or_else(|error| panic!("open({}, {flags:?}): {error}", path.display()))
}

/// The start of the link of a dummy descriptor in `/proc/self/fd`, a memfd named
/// `mirrord-remote-<id>`.
const DUMMY_LINK_PREFIX: &str = "/memfd:mirrord-remote-";

/// The remote files that the checks use, and the backing directory that holds them.
pub struct Remote {
    /// The directory of the remote files, `/remote`.
    root: PathBuf,

    /// The local directory that holds the remote files, which the checks change and read
    /// directly.
    backing: PathBuf,
}

impl Remote {
    /// Starts a check program: arms the watchdog, and returns the remote files, whose backing
    /// directory `REMOTE_BACKING` names.
    fn start() -> Self {
        let watchdog_secs = env::var("RF_WATCHDOG_SECS")
            .ok()
            .and_then(|secs| secs.parse().ok())
            .unwrap_or(60);
        arm_watchdog(watchdog_secs);

        let backing = env::var_os("REMOTE_BACKING")
            .filter(|backing| !backing.is_empty())
            .expect("REMOTE_BACKING should name the backing directory");

        Self {
            root: PathBuf::from("/remote"),
            backing: PathBuf::from(backing),
        }
    }

    /// The remote path of `relative`.
    fn path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.root.join(relative)
    }

    /// The local path of the backing file of `relative`.
    fn backing_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.backing.join(relative)
    }

    /// Opens the remote file at `relative` with `flags` and `O_CLOEXEC`, which creates it with the
    /// mode 0644 when `flags` have `O_CREAT`. Panics if the open fails.
    fn open(&self, relative: impl AsRef<Path>, flags: OFlag) -> OwnedFd {
        let path = self.path(relative);
        open(
            &path,
            flags | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o644),
        )
        .unwrap_or_else(|error| panic!("open({}, {flags:?}): {error}", path.display()))
    }

    /// Writes `content` to the backing file of `relative`. Panics if the write fails.
    fn write_backing(&self, relative: impl AsRef<Path>, content: &[u8]) {
        let backing = self.backing_path(relative);
        fs::write(&backing, content).unwrap_or_else(|error| {
            panic!("write the backing file {}: {error}", backing.display())
        });
    }

    /// Checks that the backing file of `relative` holds exactly `expected`.
    fn expect_backing(&self, what: &str, relative: impl AsRef<Path>, expected: &[u8]) {
        expect_file(what, &self.backing_path(relative), expected);
    }
}

/// A file name that no other run of a program uses: `rf-<pid>-<name>`.
fn unique_name(name: &str) -> String {
    format!("rf-{}-{name}", process::id())
}

/// A remote path that no other run of a program uses, relative to the root:
/// `data/rf-<pid>-<name>`.
fn fresh_path(name: &str) -> String {
    format!("data/{}", unique_name(name))
}

/// Checks that `file` reads `hello.txt`.
fn expect_hello(what: &str, file: impl AsFd) {
    let mut buffer = [0; 63];
    let len = pread(file, &mut buffer, 0).unwrap_or_else(|error| panic!("{what}: pread: {error}"));
    assert_eq!(
        &buffer[..len],
        HELLO_CONTENT,
        "{what}: should read hello.txt"
    );
}
