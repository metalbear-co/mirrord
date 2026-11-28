#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! The tests of remote files that only the seccomp layer has. They cover:
//!
//! - the data syscalls that the supervisor emulates on the dummy descriptors of remote files:
//!   reads, writes, offsets that dup and fork share, stat, directories, copies, mmap, metadata and
//!   unsupported opens;
//! - changes made on the remote side;
//! - the release of remote files in the intproxy once the program has closed them;
//! - requests that the remote doesn't answer or answers late. The signal handlers, stops and
//!   debuggers that arrive meanwhile wait for the request to end, as they would on a hard NFS
//!   mount;
//! - the operations that the supervisor executes itself on the local paths that
//!   `feature.fs.mapping` gives.
//!
//! The behavior that both layers share, like what a program reads from a remote file, is tested in
//! layer-tests' `files`.
//!
//! Most tests play the agent themselves, with [`TestIntProxy`]: they serve fixed files with
//! [`TestIntProxy::serve`], or answer the requests that they expect. The tests of the dummy
//! descriptors run the programs of `apps/remote_files`, each of which checks what it sees itself.
//! The tests of the release count the remote descriptors that are open while they serve the
//! files, see [`run_with_checks`].
//!
//! The tests `write`, `copy`, `dirs`, `moved_dir`, `resolve` and `local_files_next_to_remote_ones`,
//! and the tests of the stock tools, run against the remote filesystem of a [`LocalIntProxy`]
//! instead. Its files are in a local backing directory, so it has the semantics of a real
//! filesystem. The programs and scripts of these tests make sequences of operations whose results
//! depend on each other, like writes, truncations and appends from two processes followed by
//! reads, or moves and symlinks followed by lookups, so a script with fixed answers can't serve
//! them. The tests read and write the backing files locally to check the results.

mod common;

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs, io,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use common::{fake_intproxy::LocalIntProxy, remote_fs::HELLO_CONTENT, *};
use core::assert_matches;
use itertools::Itertools;
use mirrord_config::{MIRRORD_FS_PREFETCH_DIR, MIRRORD_LAYER_INTPROXY_ADDR, util::VecOrSingle};
use mirrord_layer_tests::{Layer, Served, TestIntProxy};
use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse, RemoteResult, ResponseError,
    file::{
        CloseFileRequest, FchmodRequest, FchownRequest, FdOpenDirRequest, FsMetadataInternalV2,
        FtruncateRequest, FutimensRequest, MetadataInternal, OpenDirResponse, OpenFileRequest,
        OpenFileResponse, OpenOptionsInternal, OpenRelativeFileRequest, ReadFileRequest,
        ReadFileResponse, ReadLimitedFileRequest, SeekFileRequest, SeekFileResponse,
        SeekFromInternal, Timespec, UnlinkRequest, WriteFileRequest, WriteFileResponse,
        XstatFsResponseV2, XstatRequest, XstatResponse,
    },
};
use nix::{
    errno::Errno,
    fcntl::OFlag,
    pty::{grantpt, posix_openpt, ptsname_r, unlockpt},
    sys::{
        ptrace,
        signal::{Signal, kill, killpg},
        stat::Mode,
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{Gid, Pid, Uid, getpgid, mkfifo},
};
use procfs::process::Process;
use rstest::rstest;
use rustix::fs::XattrFlags;
use tokio::{net::TcpListener, sync::watch};

/// The remote file that the tests read when the remote should work.
const HELLO: &str = "/remote/hello.txt";

/// A remote file whose requests the test doesn't answer.
const HANG: &str = "/remote/hang.txt";

/// How long the supervisor may take to close a remote file after the program has released it.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);

/// A run under the layer against a [`LocalIntProxy`] of its own, so that the run's program may
/// change the remote filesystem.
struct Remote {
    intproxy: LocalIntProxy,
    dir: RunDir,
}

impl Remote {
    fn new() -> Self {
        Self {
            intproxy: LocalIntProxy::start(),
            dir: RunDir::new(),
        }
    }

    /// Runs the wrapper with `command`, connected to the fake intproxy, to its end. The program
    /// gets the backing directory of `/remote` in `REMOTE_BACKING`.
    fn run<I, S>(&self, command: I) -> Outcome
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut wrapper = self.dir.command(command);
        wrapper
            .env(
                MIRRORD_LAYER_INTPROXY_ADDR,
                self.intproxy.address().to_string(),
            )
            .env("REMOTE_BACKING", self.intproxy.backing());
        self.dir.run(wrapper)
    }
}

/// Runs the program `name` of `apps/remote_files` under the layer, see [`Remote::program_ok`].
fn program_ok(flavor: Flavor, name: &str) -> Outcome {
    Remote::new().program_ok(flavor, name)
}

impl Remote {
    /// Runs the program `name` of `apps/remote_files` under the layer, and expects it to succeed.
    /// Also checks that the supervisor never closed a remote descriptor that wasn't open, and
    /// never opened a remote FIFO, socket or device.
    fn program_ok(&self, flavor: Flavor, name: &str) -> Outcome {
        let outcome = self.run([app("remote_files", name, flavor)]);
        outcome.expect_code(0);
        let remote_fs = self.intproxy.remote_fs();
        assert_eq!(
            remote_fs.unknown_closes(),
            0,
            "the supervisor closed a remote descriptor that wasn't open\n{outcome}"
        );
        assert_eq!(
            remote_fs.special_opens(),
            0,
            "the supervisor opened a remote FIFO, socket or device\n{outcome}"
        );

        outcome
    }
}

// ------------------------------------------------------------------------------------------------
// The release of remote files
// ------------------------------------------------------------------------------------------------

/// Runs the program `program` of `apps/remote_files` with `<args> <syncdir>` under the layer, and
/// checks the number of open remote descriptors at each `CHECK <name> <n>` line of the program.
///
/// The test serves `/remote/hello.txt` and the empty directories `/remote` and `/remote/config`,
/// and counts the remote descriptors that are open, see [`Served::open_descriptors`]. At each
/// such line, the test waits up to [`RELEASE_TIMEOUT`] until `<n>` remote descriptors are open,
/// and records a problem when they never are. The test then acknowledges the line by creating
/// `<syncdir>/<name>`, so that the program continues. The program keeps running between the
/// checks, so that the remote files are closed because the program released them, not because it
/// exited. A request on a remote descriptor that isn't open, a close included, fails the test.
///
/// At the `final_check`, the supervisor must have no more descriptors than at the `baseline`
/// check, which shows that it leaked none.
async fn run_with_checks(program: &str, args: &[&str], baseline: &str, final_check: &str) {
    let dir = RunDir::new();
    let sync = dir.path().join("sync");
    fs::create_dir(&sync).unwrap();
    let command = dir.command(
        [app("remote_files", program, Flavor::Glibc).as_os_str()]
            .into_iter()
            .chain(args.iter().map(OsStr::new))
            .chain([sync.as_os_str()]),
    );
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::start(dir, command, RUN_TIMEOUT).await;
    let timeout = Duration::from_secs(90);
    let mut running = running.timeout(timeout);

    let open_descriptors = watch::Sender::new(0);
    let mut open_descriptors_rx = open_descriptors.subscribe();
    let checks = async {
        let start = Instant::now();
        let mut handled = 0;
        let mut problems = Vec::new();
        let mut supervisor_baseline = None;
        loop {
            let alive = running.is_running();
            let supervisor_fds = || {
                let supervisor = Process::new(running.supervisor()?.as_raw()).ok()?;
                supervisor.fd_count().ok()
            };
            let stdout = running.stdout();
            let complete_lines = stdout
                .split_inclusive('\n')
                .filter(|line| line.ends_with('\n'))
                .map(str::trim_end)
                .skip(handled);
            for line in complete_lines {
                handled += 1;
                let Some(check) = line.strip_prefix("CHECK ") else {
                    continue;
                };
                let Some((name, Ok(expected))) = check
                    .split_once(' ')
                    .map(|(name, expected)| (name, expected.parse::<usize>()))
                else {
                    problems.push(format!("malformed line {line:?}"));
                    continue;
                };

                let counted = tokio::time::timeout(
                    RELEASE_TIMEOUT,
                    open_descriptors_rx.wait_for(|&open| open == expected),
                )
                .await
                .is_ok_and(|counted| counted.is_ok());
                if !counted {
                    problems.push(format!(
                        "at CHECK {name}: expected {expected} open remote descriptors \
                         {RELEASE_TIMEOUT:?} after the program got there, found {}",
                        *open_descriptors_rx.borrow()
                    ));
                }

                if name == baseline {
                    // The test waits until the supervisor's descriptors stay the same for 200 ms,
                    // for example until the supervisor has created the descriptors that it
                    // creates lazily.
                    let mut fds = supervisor_fds();
                    let mut since = Instant::now();
                    let deadline = Instant::now() + RELEASE_TIMEOUT;
                    while since.elapsed() < Duration::from_millis(200) && Instant::now() < deadline
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        let now = supervisor_fds();
                        if now != fds {
                            fds = now;
                            since = Instant::now();
                        }
                    }
                    supervisor_baseline = Some(fds);
                }

                if name == final_check {
                    let Some(baseline_fds) = supervisor_baseline else {
                        problems.push(format!("CHECK {final_check} before CHECK {baseline}"));
                        continue;
                    };
                    let deadline = Instant::now() + RELEASE_TIMEOUT;
                    let settled = loop {
                        let fds = supervisor_fds();
                        if fds
                            .zip(baseline_fds)
                            .is_none_or(|(fds, baseline)| fds <= baseline)
                        {
                            break true;
                        }
                        if Instant::now() >= deadline {
                            break false;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    };
                    if !settled {
                        let fds = running
                            .supervisor()
                            .and_then(|pid| Process::new(pid.as_raw()).ok()?.fd().ok())
                            .map(|fds| {
                                fds.flatten()
                                    .map(|fd| (fd.fd, fd.target))
                                    .collect::<BTreeMap<_, _>>()
                            });
                        problems.push(format!(
                            "at CHECK {final_check}, the supervisor has the descriptors {fds:?}, \
                             more than the {baseline_fds:?} descriptors that it had at CHECK \
                             {baseline}"
                        ));
                    }
                }

                fs::write(sync.join(name), "").unwrap();
            }

            if !alive || start.elapsed() > timeout {
                break problems;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let served = Served {
        files: &[(HELLO, HELLO_CONTENT.as_bytes())],
        dirs: &["/remote", "/remote/config"],
        open_descriptors: Some(&open_descriptors),
    };
    let problems = intproxy.serve(served, checks).await;

    let outcome = running.wait();
    assert!(
        problems.is_empty(),
        "remote files weren't released:\n{}\n{outcome}",
        problems.join("\n")
    );
    outcome.expect_code(0);
}

/// The program opens and releases remote files in many ways, and each is closed in the intproxy
/// once the program has released it. The ways include dup, dup2, fork, exec, `O_CLOEXEC`, mmap,
/// directories, and a child that exits with a file open.
#[tokio::test(flavor = "multi_thread")]
async fn release() {
    run_with_checks("release", &[], "start", "child-exited").await;
}

/// The program opens, reads and closes a remote file 2000 times in a row, and then holds 200
/// remote files open together. All are released, and the open remote descriptors and the
/// supervisor's descriptors go back to their baseline.
#[tokio::test(flavor = "multi_thread")]
async fn many() {
    run_with_checks("many", &["2000", "200"], "warm", "together-closed").await;
}

// ------------------------------------------------------------------------------------------------
// The path and data syscalls
// ------------------------------------------------------------------------------------------------

/// The remote file that the tests of the data syscalls serve.
const DATA: &str = "/remote/data.bin";

/// The remote directory that the tests of the data syscalls serve.
const DIR: &str = "/remote/config";

/// The first `len` bytes of the files that the tests serve with a formula rather than a fixed
/// content, because they're large: the byte at each offset is the offset modulo 251. The programs
/// check what they read against the same bytes.
fn served_content(len: usize) -> Vec<u8> {
    (0..len).map(|offset| (offset % 251) as u8).collect()
}

/// Reads of a remote file get its content: reads in chunks of a byte to a MiB to the end, reads
/// after each kind of lseek, and preads of up to several MiB, which don't move the offset.
#[rstest]
#[case::chunks("read-chunks", 100_003)]
#[case::seek("read-seek", 100_003)]
#[case::pread("pread", 3 * (1 << 20) + 12_345)]
#[tokio::test(flavor = "multi_thread")]
async fn read(
    #[case] program: &str,
    #[case] size: usize,
    #[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor,
) {
    let content = served_content(size);
    let size = size.to_string();
    Scripted::program(program, flavor, &[DATA, &size])
        .await
        .serve(Served {
            files: &[(DATA, &content)],
            ..Served::default()
        })
        .await
        .expect_code(0);
}

/// `readv`, `preadv` and `preadv2` of a remote file get its content, and so does a read into a
/// buffer that ends at an unmapped page, up to the page.
#[rstest]
#[case::vectors("read-vectors")]
#[case::unmapped_buffer("read-unmapped")]
#[tokio::test(flavor = "multi_thread")]
async fn read_syscalls(
    #[case] program: &str,
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
) {
    const SIZE: usize = 100_003;
    let content = served_content(SIZE);
    Scripted::program(program, flavor, &[DATA, &SIZE.to_string()])
        .await
        .serve(Served {
            files: &[(DATA, &content)],
            ..Served::default()
        })
        .await
        .expect_code(0);
}

/// The reads and writes of a remote file that the access mode of its open doesn't allow fail with
/// `EBADF`, and never reach the remote.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn access_mode(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    Scripted::program("read-access", flavor, &[DATA])
        .await
        .serve(Served {
            files: &[(DATA, HELLO_CONTENT.as_bytes())],
            ..Served::default()
        })
        .await
        .expect_code(0);
}

/// The writes to remote files change the backing files as they would change local files: write,
/// pwrite, writev, pwritev, pwritev2, holes, `O_TRUNC`, `O_APPEND` (including from two processes),
/// and an ftruncate that grows the file or shrinks it.
#[rstest]
fn write(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    program_ok(flavor, "write");
}

/// fstat, and fstatat and statx with `AT_EMPTY_PATH`, of a remote file or directory give what a
/// stat of its path gives, and so does fstatfs. `F_GETFL` and `F_GETFD` give the flags of the
/// open. The test answers the stats with metadata in which no field is that of the dummy.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn stat(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    const FILE: &str = "/remote/stat.bin";
    let file = MetadataInternal {
        device_id: 0x803,
        inode: 0x1234_5678,
        mode: libc::S_IFREG | 0o640,
        hard_links: 3,
        user_id: 1001,
        group_id: 1002,
        rdevice_id: 0,
        size: 1234,
        access_time: 1_000_000_000_123_456_789,
        modification_time: 1_100_000_000_987_654_321,
        creation_time: 1_200_000_000_000_000_001,
        block_size: 4096,
        blocks: 8,
    };
    let directory = MetadataInternal {
        inode: 0x1234_5679,
        mode: libc::S_IFDIR | 0o755,
        hard_links: 2,
        size: 4096,
        ..file
    };
    let statfs = FsMetadataInternalV2 {
        // `EXT4_SUPER_MAGIC`, which the memfd of a dummy doesn't have.
        filesystem_type: 0xef53,
        block_size: 4096,
        blocks: 1000,
        ..Default::default()
    };
    let metadata_of = |path: &Path| match path.to_str() {
        Some(FILE) => file,
        Some(DIR) => directory,
        _ => panic!("expected a request about {FILE} or {DIR}, got one about {path:?}"),
    };

    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::program("stat", flavor, &[FILE, DIR]).await;
    let mut done = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));
    // The metadata of each remote descriptor that the test gave the program.
    let mut opened: HashMap<u64, MetadataInternal> = HashMap::new();
    let mut next_fd = 0x70;
    let outcome = loop {
        let message = tokio::select! {
            outcome = &mut done => break outcome.unwrap(),
            message = intproxy.recv() => message,
        };
        let ClientMessage::FileRequest(request) = message else {
            panic!("expected a file request, got {message:?}");
        };
        let response = match request {
            FileRequest::Xstat(XstatRequest {
                path: Some(path), ..
            }) => FileResponse::Xstat(Ok(XstatResponse {
                metadata: metadata_of(&path),
            })),
            FileRequest::Xstat(XstatRequest {
                path: None,
                fd: Some(fd),
                ..
            }) => FileResponse::Xstat(Ok(XstatResponse {
                metadata: opened[&fd],
            })),
            FileRequest::Open(OpenFileRequest { path, .. }) => {
                next_fd += 1;
                opened.insert(next_fd, metadata_of(&path));
                FileResponse::Open(Ok(OpenFileResponse { fd: next_fd }))
            }
            FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd }) => {
                FileResponse::OpenDir(Ok(OpenDirResponse {
                    fd: remote_fd | 0x100,
                }))
            }
            FileRequest::XstatFsV2(..) | FileRequest::StatFsV2(..) => {
                FileResponse::XstatFsV2(Ok(XstatFsResponseV2 { metadata: statfs }))
            }
            FileRequest::Close(..) | FileRequest::CloseDir(..) => continue,
            other => panic!("expected a stat or an open, got {other:?}"),
        };
        intproxy.send(DaemonMessage::File(response)).await;
    };
    outcome.expect_code(0);
}

/// readdir, getdents64 and fdopendir work on remote directories, and so do the `*at` syscalls
/// relative to a remote directory.
#[rstest]
fn dirs(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    program_ok(flavor, "dirs");
}

/// The `*at` syscalls relative to a remote directory's descriptor reach the directory after it
/// has moved, even when another directory has taken its old path. So does the descriptor's magic
/// link.
#[rstest]
fn moved_dir(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    program_ok(flavor, "moved-dir");
}

/// The resolve flags of `openat2` work on remote paths. `RESOLVE_NO_SYMLINKS` checks every
/// component, and `RESOLVE_NO_MAGICLINKS` fails an open through a magic link. `RESOLVE_NO_XDEV`,
/// and `RESOLVE_BENEATH` from a remote directory, fail with `EINVAL`.
#[rstest]
fn resolve(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    program_ok(flavor, "resolve");
}

/// sendfile, copy_file_range and splice copy data between remote and local files.
///
/// A copy from a remote file into a pipe reads from the remote only what fits into the pipe, so
/// the supervisor never seeks the remote file back over data that the pipe didn't take. The Go
/// program's `sendfile` into a non-blocking socket can write less than the supervisor read, and
/// the supervisor then seeks the remote file back over the rest, so the check skips the Go
/// program.
#[rstest]
fn copy(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let remote = Remote::new();
    remote.program_ok(flavor, "copy");
    if flavor != Flavor::Go {
        assert_eq!(
            remote.intproxy.remote_fs().rewinds(),
            0,
            "the supervisor should read from a remote file only what the pipe takes"
        );
    }
}

/// Private mappings and read-only shared mappings of remote files have their content, and a
/// writable shared mapping, or a mapping of a directory, fails with `ENODEV`. The test fails any
/// write, so a write to a private mapping must stay in the program's memory.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn mmap(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    // More than two pages of 64 KiB, the largest pages of Linux on AArch64.
    const SIZE: usize = 3 * (1 << 16) + 100;
    let content = served_content(SIZE);
    Scripted::program("mmap", flavor, &[DATA, &SIZE.to_string(), DIR])
        .await
        .serve(Served {
            files: &[(DATA, &content)],
            dirs: &[DIR],
            ..Served::default()
        })
        .await
        .expect_code(0);
}

/// fchmod, fchown, futimens and `futimesat` with a NULL path change the metadata of a remote file,
/// with the values that the program passes, `UTIME_NOW` and `UTIME_OMIT` included, and fstat then
/// returns the new metadata. fallocate and the `f*xattr` syscalls fail without reaching the remote.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn metadata(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    const FILE: &str = "/remote/meta.txt";
    const FD: u64 = 0x62;
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::program("meta", flavor, &[FILE]).await;
    let mut done = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));

    let mut metadata = MetadataInternal {
        mode: libc::S_IFREG | 0o644,
        size: 5,
        ..Default::default()
    };
    // The changes that reach the remote.
    let mut changes = Vec::new();
    let time = |time: &Timespec| match time.tv_nsec {
        libc::UTIME_NOW => "now".to_owned(),
        libc::UTIME_OMIT => "omit".to_owned(),
        nanos => format!("{}.{nanos:09}", time.tv_sec),
    };
    let outcome = loop {
        let message = tokio::select! {
            outcome = &mut done => break outcome.unwrap(),
            message = intproxy.recv() => message,
        };
        let ClientMessage::FileRequest(request) = message else {
            panic!("expected a request about the file, got {message:?}");
        };
        let response = match request {
            FileRequest::Xstat(XstatRequest { path, fd, .. })
                if path.as_deref() == Some(Path::new(FILE)) || fd == Some(FD) =>
            {
                FileResponse::Xstat(Ok(XstatResponse { metadata }))
            }
            FileRequest::Open(OpenFileRequest { path, .. }) if path == Path::new(FILE) => {
                FileResponse::Open(Ok(OpenFileResponse { fd: FD }))
            }
            FileRequest::Fchmod(FchmodRequest { fd: FD, mode }) => {
                changes.push(format!("mode {mode:o}"));
                metadata.mode = libc::S_IFREG | mode;
                FileResponse::Fchmod(Ok(()))
            }
            FileRequest::Fchown(FchownRequest {
                fd: FD,
                owner,
                group,
            }) => {
                changes.push(format!("owner {} {}", owner as i32, group as i32));
                FileResponse::Fchown(Ok(()))
            }
            FileRequest::Futimens(FutimensRequest { fd: FD, times }) => {
                match &times {
                    Some([atime, mtime]) => {
                        changes.push(format!("times {} {}", time(atime), time(mtime)));
                        if mtime.tv_nsec != libc::UTIME_NOW && mtime.tv_nsec != libc::UTIME_OMIT {
                            metadata.modification_time =
                                mtime.tv_sec * 1_000_000_000 + mtime.tv_nsec;
                        }
                    }
                    None => changes.push("times now".to_owned()),
                }
                FileResponse::Futimens(Ok(()))
            }
            FileRequest::Close(CloseFileRequest { fd: FD }) => continue,
            other => panic!("expected a request about the file, got {other:?}"),
        };
        intproxy.send(DaemonMessage::File(response)).await;
    };
    outcome.expect_code(0);

    let owner = format!("owner {} {}", Uid::current(), Gid::current());
    let explicit = "times 1000000000.500000000 1100000000.250000000";
    let expected = if flavor == Flavor::Go {
        vec!["mode 600", &owner, explicit]
    } else {
        let mut expected = vec![
            "mode 600",
            "mode 644",
            &owner,
            "owner -1 -1",
            explicit,
            "times omit now",
            "times omit 1200000000.250000000",
            "times now",
        ];
        if cfg!(target_arch = "x86_64") {
            expected.push("times 1300000000.000000000 1300000001.500000000");
        }
        expected
    };
    assert_eq!(changes, expected, "the changes of the file's metadata");
}

/// The descriptors that dup, fork and exec give share the offset of a remote file, for reads and
/// lseek, and separate opens don't.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn shared_offset(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    Scripted::program("share", flavor, &[DATA])
        .await
        .serve(Served {
            files: &[(DATA, b"0123456789")],
            ..Served::default()
        })
        .await
        .expect_code(0);
}

/// The writes of a forked child to a remote descriptor that it shares with its parent go to the
/// file's offset, between the parent's writes, rather than to an offset of each process.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn shared_offset_writes(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    const FD: u64 = 0x63;
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::program("share-write", flavor, &[DATA]).await;
    intproxy
        .expect_file_open_with_whatever_options(DATA, FD)
        .await;

    let mut done = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));
    let mut writes = Vec::new();
    let outcome = loop {
        let message = tokio::select! {
            outcome = &mut done => break outcome.unwrap(),
            message = intproxy.consume_xstats() => message,
        };
        match message {
            ClientMessage::FileRequest(FileRequest::Write(WriteFileRequest {
                fd: FD,
                write_bytes,
            })) => {
                writes.push(String::from_utf8_lossy(&write_bytes).into_owned());
                let written_amount = write_bytes.len() as u64;
                intproxy
                    .send(DaemonMessage::File(FileResponse::Write(Ok(
                        WriteFileResponse { written_amount },
                    ))))
                    .await;
            }
            ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd: FD })) => {}
            other => panic!("expected a write at the file's offset, got {other:?}"),
        }
    };
    outcome.expect_code(0);
    assert_eq!(
        writes,
        ["AA", "BB", "CC"],
        "the writes at the file's offset"
    );
}

/// Local files, pipes, sockets and the program's own memfds work normally next to the dummy
/// descriptors of remote files.
#[rstest]
fn local_files_next_to_remote_ones(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    program_ok(flavor, "local-mix");
}

/// The program sees the changes that the remote makes right away, even through a descriptor that
/// was open before them: the supervisor asks the remote for each `pread`, `fstat` and
/// `lseek(SEEK_END)` rather than keeping the file's content or size. The test answers each `pread`
/// with the next version of the content.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn remote_changes(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    const PATH: &str = "/remote/changes.txt";
    const FD: u64 = 0x61;
    const VERSIONS: [&str; 3] = ["version 1", "version 2, longer", "v3"];
    let dir = RunDir::new();
    let command = dir.command(
        [
            app("remote_files", "changes", flavor).as_os_str(),
            OsStr::new(PATH),
        ]
        .into_iter()
        .chain(VERSIONS.map(OsStr::new)),
    );
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::start(dir, command, RUN_TIMEOUT).await;
    intproxy.expect_file_open_for_reading(PATH, FD).await;

    let mut done = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));
    let mut versions = VERSIONS.iter();
    let mut current = "";
    let outcome = loop {
        let message = tokio::select! {
            outcome = &mut done => break outcome.unwrap(),
            message = intproxy.recv() => message,
        };
        let response = match message {
            ClientMessage::FileRequest(FileRequest::ReadLimited(ReadLimitedFileRequest {
                remote_fd: FD,
                start_from: 0,
                ..
            })) => {
                current = versions.next().expect("one pread for each version");
                FileResponse::ReadLimited(Ok(ReadFileResponse {
                    bytes: current.as_bytes().to_vec().into(),
                    read_amount: current.len() as u64,
                }))
            }
            ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                path: None,
                fd: Some(FD),
                ..
            })) => {
                let metadata = MetadataInternal {
                    mode: libc::S_IFREG | 0o644,
                    size: current.len() as u64,
                    ..Default::default()
                };
                FileResponse::Xstat(Ok(XstatResponse { metadata }))
            }
            ClientMessage::FileRequest(FileRequest::Seek(SeekFileRequest {
                fd: FD,
                seek_from: SeekFromInternal::End(0),
            })) => FileResponse::Seek(Ok(SeekFileResponse {
                result_offset: current.len() as u64,
            })),
            ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd: FD })) => continue,
            other => panic!("expected a request about the file, got {other:?}"),
        };
        intproxy.send(DaemonMessage::File(response)).await;
    };
    outcome.expect_code(0);
    assert_eq!(
        versions.next(),
        None,
        "the program should read every version"
    );
}

/// Opens with `O_TMPFILE` and `O_PATH` fail with `EOPNOTSUPP`, and the open of a remote FIFO or
/// socket fails with `ENXIO`. The supervisor doesn't open the FIFO in the remote, because that
/// open would block the agent, so the test answers only the stats that tell the file types.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn unsupported_opens(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let dir = RunDir::new();
    let command = dir.command([app("remote_files", "special", flavor)]);
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::start(dir, command, RUN_TIMEOUT).await;

    let mut done = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));
    let outcome = loop {
        let message = tokio::select! {
            outcome = &mut done => break outcome.unwrap(),
            message = intproxy.recv() => message,
        };
        let kind = match &message {
            ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                path: Some(path),
                ..
            })) if path == Path::new("/remote/fifo") => libc::S_IFIFO,
            ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                path: Some(path),
                ..
            })) if path == Path::new("/remote/socket") => libc::S_IFSOCK,
            other => panic!("expected a stat of the FIFO or the socket, got {other:?}"),
        };
        let metadata = MetadataInternal {
            mode: kind | 0o644,
            ..Default::default()
        };
        intproxy
            .send(DaemonMessage::File(FileResponse::Xstat(Ok(
                XstatResponse { metadata },
            ))))
            .await;
    };
    outcome.expect_code(0);
}

/// A daemon that the program starts, and that the supervisor adopts, still reads remote files
/// after the program has exited.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn daemon_reads_remote_files(
    #[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor,
) {
    let dir = RunDir::new();
    let output = dir.path().join("daemon.out");
    let command = dir.command([
        app("lifecycle", "daemon", flavor).as_os_str(),
        OsStr::new(HELLO),
        output.as_os_str(),
    ]);
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::start(dir, command, RUN_TIMEOUT).await;

    // The daemon writes its output 2 seconds after the program has exited.
    let content = intproxy
        .serve_files(
            &[(HELLO, HELLO_CONTENT.as_bytes())],
            tokio::task::spawn_blocking(move || {
                running.wait().expect_code(0);
                wait_until(Duration::from_secs(10), || fs::read_to_string(&output).ok())
            }),
        )
        .await
        .unwrap()
        .expect("the daemon should write its output");
    let (_, content) = content
        .split_once('\n')
        .expect("the daemon should write its parent's command line, a newline, and the content");
    assert_eq!(content, HELLO_CONTENT);
}

// ------------------------------------------------------------------------------------------------
// Stock tools
// ------------------------------------------------------------------------------------------------

/// `ls -l` of a remote directory shows what `ls -l` of the backing directory shows: 600 files
/// with various modes and sizes, a symlink, and times with nanoseconds.
#[test]
fn ls_long_matches_backing() {
    let remote = Remote::new();
    let script = r#"
set -e
B=$REMOTE_BACKING
mkdir $B/big $B/big/sub
i=0
while [ $i -lt 600 ]; do
    printf "%${i}s" > $B/big/file-$i
    chmod $((600 + i % 178)) $B/big/file-$i 2>/dev/null || true
    i=$((i + 1))
done
ln -s file-1 $B/big/link
touch -d @1000000000 $B/big/file-7
ls -l --time-style=+%s.%N $B/big > backing.txt
ls -l --time-style=+%s.%N /remote/big > remote.txt
cmp backing.txt remote.txt
ls -la --time-style=+%s.%N /remote/big > remote-all.txt
echo OK ls $(wc -l < remote.txt) $(wc -l < remote-all.txt)
"#;
    remote
        .run(["sh", "-c", script])
        .expect_code(0)
        .expect_stdout_contains("OK ls 603 605");
}

/// `cat` copies a remote file into a local one and back, with `copy_file_range` or `sendfile`
/// where it can, and `cp` copies a remote directory tree, as they do without the layer.
#[test]
fn cat_and_cp() {
    let remote = Remote::new();
    let script = r#"
set -e
B=$REMOTE_BACKING
head -c 1000000 /dev/urandom > local.bin
cat local.bin > /remote/data/cat.bin
cmp local.bin $B/data/cat.bin
cat /remote/data/cat.bin > back.bin
cmp local.bin back.bin
cp -r /remote/config copied
cmp copied/app.json $B/config/app.json
cp -r copied /remote/data/copied
cmp $B/data/copied/app.json $B/config/app.json
echo OK cat
"#;
    remote
        .run(["sh", "-c", script])
        .expect_code(0)
        .expect_stdout_contains("OK cat");
}

/// The supervisor executes the operations on a local path that `feature.fs.mapping` changed, and
/// a `getxattr` or `listxattr` that only asks for the size gets it, as it would without the layer.
#[test]
fn mapped_local_xattr_sizes() {
    let dir = RunDir::new();
    let local = dir.path().join("local");
    fs::create_dir(&local).unwrap();
    let file = local.join("file");
    fs::write(&file, "content\n").unwrap();
    rustix::fs::setxattr(&file, "user.rf", b"hello", XattrFlags::empty()).expect("setxattr");

    let mut config = config();
    config.feature.fs.mapping = Some(HashMap::from([(
        "^/mapped".to_owned(),
        local.to_str().unwrap().to_owned(),
    )]));
    let mut command = dir.command([
        app("remote_files", "xattr-sizes", Flavor::Glibc).as_os_str(),
        OsStr::new("/mapped/file"),
    ]);
    set_config(&mut command, &config);
    let outcome = dir.run(command);
    outcome.expect_code(0);
    // The sizes are those of the value `hello`, and of the name `user.rf` with its NUL.
    outcome.expect_stdout("XATTR 5 8\n");
}

/// The supervisor opens a terminal at a mapped local path without making it its controlling
/// terminal. The supervisor is a session leader without a controlling terminal, so a plain open
/// would make the terminal its controlling terminal.
#[test]
fn mapped_local_terminal() {
    let dir = RunDir::new();
    // The terminal exists as long as its master is open, and the master stays open until the end
    // of the test.
    let master =
        posix_openpt(OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC).expect("posix_openpt");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let terminal = ptsname_r(&master).expect("ptsname_r");

    let mut config = config();
    config.feature.fs.mapping = Some(HashMap::from([("^/mapped/terminal$".to_owned(), terminal)]));
    let mut command = dir.command([
        "sh",
        "-c",
        "exec 3<> /mapped/terminal && echo opened && sleep 30",
    ]);
    set_config(&mut command, &config);
    let mut running = dir.start(command);
    if running
        .wait_for_line("opened", Duration::from_secs(10))
        .is_none()
    {
        panic!("the program didn't open the terminal\n{}", running.kill());
    }
    let controlling_terminal = running.supervisor().and_then(|supervisor| {
        Process::new(supervisor.as_raw())
            .and_then(|supervisor| supervisor.stat())
            .ok()
            .map(|stat| stat.tty_nr)
    });
    let outcome = running.kill();
    assert_eq!(
        controlling_terminal,
        Some(0),
        "the supervisor should have no controlling terminal\n{outcome}"
    );
}

// ------------------------------------------------------------------------------------------------
// A remote that hangs
// ------------------------------------------------------------------------------------------------
//
// These tests play the agent themselves, with [`TestIntProxy`], and hold the answer to the
// request that hangs. The real intproxy matches the agent's answers to the requests in the order
// of the requests, so a request that hangs holds back the ones after it too. A test that needs the
// remote again afterwards answers the request late, once the program has given up on it, and the
// supervisor then drops the answer.

/// The remote descriptor that the tests give the file that hangs.
const HANG_FD: u64 = 0x4a;

/// A run of a program under the layer, connected to an intproxy whose agent the test plays.
struct Scripted {
    intproxy: TestIntProxy,

    running: Running,

    /// The directory of the run, which must outlive it.
    _dir: RunDir,
}

impl Scripted {
    /// Starts `command`, a [`RunDir::command`] of `dir`, with the remote timeout
    /// `remote_timeout`.
    async fn start(dir: RunDir, mut command: Command, remote_timeout: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        command
            .env(
                MIRRORD_LAYER_INTPROXY_ADDR,
                listener.local_addr().unwrap().to_string(),
            )
            .env(REMOTE_TIMEOUT_ENV, remote_timeout.as_millis().to_string());
        let running = dir.start(command);
        let intproxy = TestIntProxy::for_layer(listener, None, Layer::Seccomp).await;

        Self {
            intproxy,
            running,
            _dir: dir,
        }
    }

    /// Starts the program `name` of `apps/hang` with `args`, see [`Self::start`].
    async fn hang(name: &str, args: &[&str], remote_timeout: Duration) -> Self {
        let dir = RunDir::new();
        let program = app("hang", name, Flavor::Glibc);
        let command = dir.command(
            [program.as_os_str()]
                .into_iter()
                .chain(args.iter().map(OsStr::new)),
        );

        Self::start(dir, command, remote_timeout).await
    }

    /// Starts the program `name` of `apps/remote_files` in `flavor` with `args`, see
    /// [`Self::start`].
    async fn program(name: &str, flavor: Flavor, args: &[&str]) -> Self {
        let dir = RunDir::new();
        let program = app("remote_files", name, flavor);
        let command = dir.command(
            [program.as_os_str()]
                .into_iter()
                .chain(args.iter().map(OsStr::new)),
        );

        Self::start(dir, command, RUN_TIMEOUT).await
    }

    /// Starts `sh -c <script>`, see [`Self::start`].
    async fn shell(script: &str, remote_timeout: Duration) -> Self {
        let dir = RunDir::new();
        let command = dir.command(["sh", "-c", script]);

        Self::start(dir, command, remote_timeout).await
    }

    /// Waits up to 10 seconds for a line of the stdout that starts with `prefix`, and returns the
    /// line. Kills the run and fails the test when no such line comes.
    fn line(&mut self, prefix: &str) -> String {
        self.running
            .wait_for_line(prefix, Duration::from_secs(10))
            .unwrap_or_else(|| {
                kill_tree(self.running.pid);
                panic!(
                    "no line of the stdout starts with {prefix:?}, and the stdout is {:?}",
                    self.running.stdout()
                )
            })
    }

    /// Serves the remote files and directories of `served` until the run ends, and returns its
    /// outcome, see [`TestIntProxy::serve`].
    async fn serve(self, served: Served<'_>) -> Outcome {
        let Self {
            mut intproxy,
            running,
            _dir,
        } = self;
        intproxy
            .serve(served, tokio::task::spawn_blocking(move || running.wait()))
            .await
            .unwrap()
    }

    /// Serves `/remote/hello.txt` until the run ends, and returns its outcome.
    async fn serve_hello(self) -> Outcome {
        self.serve(Served {
            files: &[(HELLO, HELLO_CONTENT.as_bytes())],
            ..Served::default()
        })
        .await
    }

    /// Answers the stats of `path` with the file type `kind`, an `S_IF*` value, until the open of
    /// `path` comes, and leaves the open unanswered.
    async fn expect_open(&mut self, path: &str, kind: u32) {
        loop {
            match self.intproxy.recv().await {
                ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                    path: Some(stated),
                    ..
                })) if stated == Path::new(path) => {
                    let metadata = MetadataInternal {
                        mode: kind | 0o755,
                        ..Default::default()
                    };
                    self.intproxy
                        .send(DaemonMessage::File(FileResponse::Xstat(Ok(
                            XstatResponse { metadata },
                        ))))
                        .await;
                }
                ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest {
                    path: opened,
                    ..
                })) if opened == Path::new(path) => break,
                other => panic!("expected the open of {path}, got {other:?}"),
            }
        }
    }

    /// Answers an open with the remote descriptor `fd`.
    async fn answer_open(&mut self, fd: u64) {
        self.intproxy
            .send(DaemonMessage::File(FileResponse::Open(Ok(
                OpenFileResponse { fd },
            ))))
            .await;
    }

    /// Expects the close of the remote descriptor `fd` within [`RELEASE_TIMEOUT`].
    async fn expect_close(&mut self, fd: u64) {
        match tokio::time::timeout(RELEASE_TIMEOUT, self.intproxy.recv()).await {
            Ok(message) => assert_eq!(
                message,
                ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd })),
                "expected the close of the remote file"
            ),
            Err(_) => panic!("the supervisor didn't close the remote file {fd}"),
        }
    }
}

/// A run of `hang/read` of [`HANG`], whose read waits for an answer that the test holds.
struct HungRead {
    scripted: Scripted,

    /// The program's pid.
    pid: Pid,

    /// When the test saw the program's `READING` line, a little after the read has started.
    started: Instant,
}

impl HungRead {
    /// Starts `hang/read` of [`HANG`] with the alarm `alarm_ms` and the remote timeout `timeout`,
    /// and with `/remote/hello.txt` to read afterwards if `then_hello`, and waits until the read
    /// reaches the agent.
    async fn start(timeout: Duration, alarm_ms: &str, then_hello: bool) -> Self {
        let args = [HANG, alarm_ms]
            .into_iter()
            .chain(then_hello.then_some(HELLO))
            .collect_vec();
        let mut scripted = Scripted::hang("read", &args, timeout).await;
        scripted
            .intproxy
            .expect_file_open_for_reading(HANG, HANG_FD)
            .await;
        let line = scripted.line("READING ");
        let started = Instant::now();
        let pid = Pid::from_raw(line["READING ".len()..].trim().parse().unwrap());
        let message = scripted.intproxy.consume_xstats().await;
        assert_matches!(
            message,
            ClientMessage::FileRequest(FileRequest::Read(ReadFileRequest {
                remote_fd: HANG_FD,
                ..
            })),
            "expected the read of the file that hangs"
        );

        Self {
            scripted,
            pid,
            started,
        }
    }

    /// Waits until the read has failed, answers it late, and serves `/remote/hello.txt` until the
    /// run ends.
    async fn answer_late(mut self) -> Outcome {
        self.scripted.line("READ ");
        self.scripted.intproxy.answer_file_read(Vec::new()).await;

        self.scripted.serve_hello().await
    }
}

/// How soon a signal handler, or a stop, must reach a program once its emulated file syscall
/// has completed.
const PROMPTLY: Duration = Duration::from_millis(500);

/// The checks of the output of the programs of `apps/hang`.
impl Outcome {
    /// Parses the line `<prefix> ERR <errno> <ms> ...` of the program, and returns the errno's
    /// name, how long the syscall took, and the line.
    fn app_error(&self, prefix: &str) -> (String, Duration, String) {
        let Some(line) = self.stdout.lines().find(|line| line.starts_with(prefix)) else {
            panic!("the program should print a `{prefix}` line\n{self}");
        };
        let fields = line.split_whitespace().collect_vec();
        assert_eq!(
            fields.get(1),
            Some(&"ERR"),
            "the program should print an error\n{self}"
        );

        (
            fields[2].to_owned(),
            Duration::from_millis(fields[3].parse().unwrap()),
            line.to_owned(),
        )
    }

    /// Checks that `what` took between `min` and `max`.
    fn expect_between(&self, what: &str, elapsed: Duration, min: Duration, max: Duration) {
        assert!(
            (min..=max).contains(&elapsed),
            "{what} took {elapsed:?}, which should be between {min:?} and {max:?}\n{self}"
        );
    }

    /// Checks that the remote still works after a hung request: the program printed
    /// `THEN OK <bytes>` with the size of `/remote/hello.txt`.
    fn expect_remote_still_works(&self) {
        let expected = format!("THEN OK {}", HELLO_CONTENT.len());
        assert!(
            self.stdout.lines().contains(&expected.as_str()),
            "the program should print `{expected}`: the remote should still work after the hung \
             request\n{self}"
        );
    }

    /// Checks that the program's signal handler ran once, within [`PROMPTLY`] after `after`,
    /// counted from the start of the syscall. The handler prints the line `ALARM <ms>`.
    fn expect_alarm_after(&self, after: Duration) {
        let Ok(ran_ms) = self.lines_after("ALARM ").exactly_one() else {
            panic!("the handler should print one `ALARM` line\n{self}");
        };
        let ran = Duration::from_millis(ran_ms.trim().parse().unwrap());
        self.expect_between("the handler", ran, after, after + PROMPTLY);
    }

    /// Checks that the program of [`HungRead`] stopped right after its read failed at the timeout,
    /// and not before. `stopped` is when the program stopped, counted from the start of the read.
    fn expect_stop_after_timeout(&self, stopped: Duration, timeout: Duration) {
        // The test takes the start of the read when it sees the program's line, which is a little
        // after the read has started.
        let slack = Duration::from_millis(200);
        self.expect_between("the stop", stopped, timeout - slack, timeout + PROMPTLY);
    }

    /// Checks that the read of [`HungRead`] failed once, with `EIO` at the timeout, and that the
    /// program continued after the stop.
    fn expect_hung_read_continued(&self, timeout: Duration) {
        self.expect_code(1);
        let (errno, elapsed, line) = self.app_error("READ ");
        assert_eq!(
            (errno.as_str(), self.stdout.matches("READ ").count()),
            ("EIO", 1),
            "the read should fail once, with EIO, and the line is {line:?}\n{self}"
        );
        self.expect_between(
            "the read",
            elapsed,
            timeout,
            timeout + Duration::from_secs(2),
        );
    }
}

/// The program doesn't inherit the variable that shortens the remote timeout, because the
/// supervisor removes it from the environment before it runs the program.
#[tokio::test(flavor = "multi_thread")]
async fn remote_timeout_is_not_inherited() {
    let dir = RunDir::new();
    let script = format!("echo \"timeout=${{{REMOTE_TIMEOUT_ENV}-unset}}\"");
    let command = dir.command(["sh", "-c", &script]);
    let scripted = Scripted::start(dir, command, Duration::from_millis(2000)).await;
    let outcome = scripted.running.wait();
    outcome.expect_code(0);
    outcome.expect_stdout("timeout=unset\n");
}

/// A read of a file whose remote doesn't answer fails with `EIO` after the remote timeout, and
/// the other remote files work again once the remote answers.
#[tokio::test(flavor = "multi_thread")]
async fn hung_read_fails_with_eio() {
    const TIMEOUT: Duration = Duration::from_millis(2000);
    let outcome = HungRead::start(TIMEOUT, "0", true)
        .await
        .answer_late()
        .await;
    outcome.expect_code(1);
    let (errno, elapsed, _) = outcome.app_error("READ ");
    assert_eq!(errno, "EIO", "the read should fail with EIO\n{outcome}");
    outcome.expect_between(
        "the read",
        elapsed,
        TIMEOUT,
        TIMEOUT + Duration::from_secs(2),
    );
    outcome.expect_remote_still_works();
}

/// A `splice` from a pipe into a remote file whose write fails leaves the data in the pipe,
/// because the kernel takes the data out of a pipe only once the destination has taken it.
#[tokio::test(flavor = "multi_thread")]
async fn failed_splice_keeps_the_pipe_data() {
    let mut scripted = Scripted::hang("splice", &[HANG], Duration::from_millis(500)).await;
    scripted
        .intproxy
        .expect_file_open_with_whatever_options(HANG, HANG_FD)
        .await;
    let message = scripted.intproxy.consume_xstats().await;
    assert_matches!(
        message,
        ClientMessage::FileRequest(FileRequest::Write(WriteFileRequest { fd: HANG_FD, .. })),
        "expected the write of the file that hangs"
    );
    let outcome = scripted.running.wait();
    outcome.expect_code(0);
    outcome.expect_stdout("SPLICE ERR EIO\nPIPE data\n");
}

/// A `stat` whose remote doesn't answer fails with `EIO` after the remote timeout.
#[tokio::test(flavor = "multi_thread")]
async fn hung_stat_fails_with_eio() {
    const TIMEOUT: Duration = Duration::from_millis(2000);
    let mut scripted = Scripted::hang("stat", &[HANG], TIMEOUT).await;
    let message = scripted.intproxy.recv().await;
    assert_matches!(
        &message,
        ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest { path: Some(path), .. }))
            if path == Path::new(HANG),
        "expected the stat of the file that hangs"
    );
    let outcome = scripted.running.wait();
    outcome.expect_code(1);
    let (errno, elapsed, _) = outcome.app_error("STAT ");
    assert_eq!(errno, "EIO", "the stat should fail with EIO\n{outcome}");
    outcome.expect_between(
        "the stat",
        elapsed,
        TIMEOUT,
        TIMEOUT + Duration::from_secs(2),
    );
}

/// The signal handler of a program that is blocked in a read whose remote doesn't answer runs
/// only once the read has failed at the timeout. The read isn't interrupted with `EINTR`, although
/// the handler has no `SA_RESTART`, and fails once, with `EIO`.
#[tokio::test(flavor = "multi_thread")]
async fn hung_read_runs_the_handler_after_the_timeout() {
    const TIMEOUT: Duration = Duration::from_millis(2000);
    let outcome = HungRead::start(TIMEOUT, "300", true)
        .await
        .answer_late()
        .await;
    outcome.expect_code(1);
    outcome.expect_alarm_after(TIMEOUT);
    let (errno, elapsed, line) = outcome.app_error("READ ");
    assert_eq!(
        (
            errno.as_str(),
            line.ends_with("alarms=1"),
            outcome.stdout.matches("READ ").count()
        ),
        ("EIO", true, 1),
        "the read should fail once, with EIO, after one alarm, and the line is {line:?}\n{outcome}"
    );
    outcome.expect_between(
        "the read",
        elapsed,
        TIMEOUT,
        TIMEOUT + Duration::from_secs(2),
    );
    outcome.expect_remote_still_works();
}

/// The signal handler of a program that is blocked in an `open` that the remote answers late runs
/// only once the open has completed, and the program then reads the file's content.
#[tokio::test(flavor = "multi_thread")]
async fn slow_open_runs_the_handler_after_it() {
    const SLOW: Duration = Duration::from_millis(1200);
    let scripted = Scripted::hang("open", &[HELLO, "300"], Duration::from_secs(5)).await;
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = scripted;
    // The open starts with a stat of the path, whose answer the test delays.
    let message = intproxy.recv().await;
    assert_matches!(
        &message,
        ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest { path: Some(path), .. }))
            if path == Path::new(HELLO),
        "expected the stat of the file"
    );
    tokio::time::sleep(SLOW).await;
    let metadata = MetadataInternal {
        mode: libc::S_IFREG | 0o644,
        size: HELLO_CONTENT.len() as u64,
        ..Default::default()
    };
    intproxy
        .send(DaemonMessage::File(FileResponse::Xstat(Ok(
            XstatResponse { metadata },
        ))))
        .await;
    let outcome = intproxy
        .serve_files(
            &[(HELLO, HELLO_CONTENT.as_bytes())],
            tokio::task::spawn_blocking(move || running.wait()),
        )
        .await
        .unwrap();

    outcome.expect_code(0);
    outcome.expect_alarm_after(SLOW);
    let Some(line) = outcome.lines_after("OPEN OK ").next() else {
        panic!("the program should print `OPEN OK`\n{outcome}");
    };
    let fields = line.split_whitespace().collect_vec();
    assert_eq!(
        fields[1], "alarms=1",
        "one alarm should come during the open\n{outcome}"
    );
    let elapsed = Duration::from_millis(fields[0].parse().unwrap());
    outcome.expect_between("the open", elapsed, SLOW, SLOW + Duration::from_secs(2));
    outcome.expect_stdout_contains(&format!("READ OK {}", HELLO_CONTENT.len()));
}

/// A program that is blocked in a read whose remote doesn't answer can be killed right away, long
/// before the timeout.
#[tokio::test(flavor = "multi_thread")]
async fn hung_read_stays_killable() {
    let hung = HungRead::start(Duration::from_secs(20), "0", false).await;
    let killed = Instant::now();
    kill(hung.pid, Signal::SIGKILL).expect("kill the program");
    let outcome = hung.scripted.running.wait();
    outcome.expect_signal(Signal::SIGKILL);
    let died_after = killed.elapsed();
    assert!(
        died_after <= Duration::from_secs(5),
        "the program died {died_after:?} after SIGKILL\n{outcome}"
    );
}

/// A stop (`^Z`) of a program that is blocked in a read whose remote doesn't answer waits until
/// the read has failed at the timeout. The program then stops, and continues after a `SIGCONT` to
/// the job, as after `fg`.
#[tokio::test(flavor = "multi_thread")]
async fn hung_read_stops_after_the_timeout() {
    const TIMEOUT: Duration = Duration::from_millis(2000);
    let HungRead {
        scripted,
        pid,
        started,
    } = HungRead::start(TIMEOUT, "0", false).await;
    let job = getpgid(Some(pid)).expect("the program's process group");
    kill(pid, Signal::SIGTSTP).expect("stop the program");
    let stopped = wait_until(TIMEOUT + Duration::from_secs(2), || {
        (state(pid) == Some('T')).then(|| started.elapsed())
    });
    // The test continues the whole job, because the wrapper is stopped too, and the program may
    // exit before the supervisor sees it continue.
    let _ = killpg(job, Signal::SIGCONT);
    let outcome = scripted.running.wait();
    let Some(stopped) = stopped else {
        panic!("the program didn't stop\n{outcome}");
    };
    outcome.expect_stop_after_timeout(stopped, TIMEOUT);
    outcome.expect_hung_read_continued(TIMEOUT);
}

/// A debugger that attaches to a program that is blocked in a read whose remote doesn't answer,
/// like `gdb -p`, sees the program stop once the read has failed at the timeout. The program
/// continues after the debugger detaches. The test may trace the program, because
/// [Yama](https://www.kernel.org/doc/html/latest/admin-guide/LSM/Yama.html) lets a process trace
/// its descendants.
#[tokio::test(flavor = "multi_thread")]
async fn hung_read_stops_for_a_debugger_after_the_timeout() {
    const TIMEOUT: Duration = Duration::from_millis(2000);
    let HungRead {
        scripted,
        pid,
        started,
    } = HungRead::start(TIMEOUT, "0", false).await;
    if let Err(error) = ptrace::seize(pid, ptrace::Options::empty()) {
        panic!("PTRACE_SEIZE: {error}\n{}", scripted.running.kill());
    }
    ptrace::interrupt(pid).expect("PTRACE_INTERRUPT");
    // Only the tracer, this thread, learns about the stop.
    let stopped = wait_until(TIMEOUT + Duration::from_secs(2), || {
        let status = waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL))
            .ok()
            .filter(|status| *status != WaitStatus::StillAlive)?;
        Some((status, started.elapsed()))
    });
    let detached = stopped.is_some() && ptrace::detach(pid, None).is_ok();
    let outcome = scripted.running.wait();
    let Some((status, stopped)) = stopped else {
        panic!("the tracer saw no stop\n{outcome}");
    };
    assert_matches!(
        status,
        WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_STOP),
        "the tracer should see a PTRACE_EVENT_STOP\n{outcome}"
    );
    assert!(detached, "PTRACE_DETACH failed\n{outcome}");
    outcome.expect_stop_after_timeout(stopped, TIMEOUT);
    outcome.expect_hung_read_continued(TIMEOUT);
}

/// When the answer to an open arrives after the open has timed out, the supervisor closes the
/// remote file that the answer opened, both for a file and for a directory. The tools report the
/// failed opens with their exit codes: `cat` with 1, and `ls` with 2.
#[rstest]
#[case::file("cat", libc::S_IFREG, 1)]
#[case::directory("ls", libc::S_IFDIR, 2)]
#[tokio::test(flavor = "multi_thread")]
async fn late_open_is_closed(#[case] tool: &str, #[case] kind: u32, #[case] code: i32) {
    const FD: u64 = 0x51;
    let script = format!("{tool} /remote/slow; echo code=$?; sleep 6");
    let mut scripted = Scripted::shell(&script, Duration::from_millis(300)).await;
    scripted.expect_open("/remote/slow", kind).await;
    let line = scripted.line("code=");
    scripted.answer_open(FD).await;
    scripted.expect_close(FD).await;
    let outcome = scripted.running.kill();
    assert_eq!(
        line,
        format!("code={code}"),
        "`{tool}` should fail with {code}\n{outcome}"
    );
}

/// The supervisor closes the remote file that it opened for a thread when the thread is killed
/// while the open still waits for a later request. Here the later request is the `FdOpenDir` of a
/// directory, which the test doesn't answer, and the remote timeout doesn't pass during the test.
#[tokio::test(flavor = "multi_thread")]
async fn open_of_a_killed_thread_is_closed() {
    const FD: u64 = 0x52;
    let script = "ls /remote/hangdir & echo \"ls $!\"; wait; echo waited; sleep 30";
    let mut scripted = Scripted::shell(script, Duration::from_secs(60)).await;
    scripted.expect_open("/remote/hangdir", libc::S_IFDIR).await;
    scripted.answer_open(FD).await;
    let message = scripted.intproxy.consume_xstats().await;
    assert_matches!(
        message,
        ClientMessage::FileRequest(FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd: FD })),
        "expected the directory stream of the directory"
    );

    let line = scripted.line("ls ");
    let ls = Pid::from_raw(line["ls ".len()..].parse().unwrap());
    kill(ls, Signal::SIGKILL).expect("kill `ls`");
    scripted.line("waited");
    scripted.expect_close(FD).await;
    scripted.running.kill();
}

/// The supervisor closes the remote `/etc/hostname`, which it opens for the first `uname` under
/// `feature.hostname`, even when the thread is killed while the read of the file waits for the
/// remote, which the test doesn't answer.
#[tokio::test(flavor = "multi_thread")]
async fn hostname_of_a_killed_thread_is_closed() {
    const FD: u64 = 0x53;
    let dir = RunDir::new();
    let mut command = dir.command([app("remote_files", "uname-child", Flavor::Glibc)]);
    let mut config = config();
    config.feature.hostname = true;
    set_config(&mut command, &config);
    let mut scripted = Scripted::start(dir, command, Duration::from_secs(60)).await;
    scripted.intproxy.expect_hostname_open(FD).await;
    let message = scripted.intproxy.recv().await;
    assert_matches!(
        message,
        ClientMessage::FileRequest(FileRequest::Read(ReadFileRequest { remote_fd: FD, .. })),
        "expected the read of the remote hostname"
    );

    let line = scripted.line("CHILD ");
    let child = Pid::from_raw(line["CHILD ".len()..].parse().unwrap());
    kill(child, Signal::SIGKILL).expect("kill the child");
    scripted.line("WAITED");
    scripted.expect_close(FD).await;
    scripted.running.kill();
}

/// An open of a remote file at the program's `RLIMIT_NOFILE` fails with `EMFILE`, because the
/// kernel can't install the dummy descriptor, and the supervisor closes the remote file again.
/// As in the kernel, an open that would truncate or create the file fails before it does so, so
/// no such open reaches the remote. This also holds at a mapped local path, which the supervisor
/// opens itself. The limit applies to the subshells only, so that the shell can run `sleep`
/// afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn open_at_the_descriptor_limit_fails_with_emfile() {
    const FD: u64 = 0x57;
    let dir = RunDir::new();
    let local = dir.path().join("local");
    fs::create_dir(&local).unwrap();
    fs::write(local.join("file.txt"), HELLO_CONTENT).unwrap();

    let mut config = config();
    config.feature.fs.mapping = Some(HashMap::from([(
        "^/mapped".to_owned(),
        local.to_str().unwrap().to_owned(),
    )]));
    let script = r#"
(ulimit -n 3; read -r line < /remote/hello.txt; echo "read=$?")
(ulimit -n 3; true > /remote/hello.txt; echo "truncate=$?")
(ulimit -n 3; true > /remote/data/created.txt; echo "create=$?")
(ulimit -n 3; true > /mapped/file.txt; echo "mapped-truncate=$?")
(ulimit -n 3; true > /mapped/created.txt; echo "mapped-create=$?")
sleep 30
"#;
    let mut command = dir.command(["sh", "-c", script]);
    set_config(&mut command, &config);
    let mut scripted = Scripted::start(dir, command, RUN_TIMEOUT).await;
    scripted
        .intproxy
        .expect_file_open_for_reading(HELLO, FD)
        .await;
    scripted.expect_close(FD).await;

    // Any other request fails the test.
    let Scripted {
        mut intproxy,
        mut running,
        _dir,
    } = scripted;
    let running = intproxy
        .serve_files(
            &[],
            tokio::task::spawn_blocking(move || {
                running.wait_for_line("mapped-create=", Duration::from_secs(10));
                running
            }),
        )
        .await
        .unwrap();
    let outcome = running.kill();

    let succeeded = [
        "read=0",
        "truncate=0",
        "create=0",
        "mapped-truncate=0",
        "mapped-create=0",
    ];
    assert!(
        outcome.stdout.contains("mapped-create="),
        "the opens didn't end\n{outcome}"
    );
    for line in succeeded {
        assert!(
            !outcome.stdout.lines().contains(&line),
            "an open succeeded at the descriptor limit: {line}\n{outcome}"
        );
    }
    assert_eq!(
        outcome.stderr().matches("Too many open files").count(),
        5,
        "the shell should report EMFILE for each open\n{outcome}"
    );
    assert_eq!(
        fs::read_to_string(local.join("file.txt")).ok().as_deref(),
        Some(HELLO_CONTENT),
        "a failed open truncated the mapped local file\n{outcome}"
    );
    assert!(
        !local.join("created.txt").exists(),
        "a failed open created the mapped local file\n{outcome}"
    );
}

/// The script of the tests that create `/remote/data/created.txt` with the shell.
const CREATE: &str = r#"true > /remote/data/created.txt; echo "create=$?""#;

/// The file that [`CREATE`] creates.
const CREATED: &str = "/remote/data/created.txt";

impl Scripted {
    /// Expects the supervisor's open of [`CREATED`] with `create_new`, which tells the supervisor
    /// that the open created the file, and answers the open with `fd`.
    async fn expect_creation(&mut self, fd: u64) {
        self.expect_creation_request().await;
        self.answer_open(fd).await;
    }

    /// Expects the supervisor's creation of [`CREATED`], see [`Self::expect_creation`], and
    /// leaves it unanswered.
    async fn expect_creation_request(&mut self) {
        let message = self.intproxy.consume_xstats().await;
        assert_matches!(
            &message,
            ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest {
                path,
                open_options: OpenOptionsInternal {
                    create_new: true,
                    ..
                },
            })) if path == Path::new(CREATED),
            "expected the creation of {CREATED}"
        );
    }

    /// Expects the `Fchmod` of the remote descriptor `fd` that gives a created file the mode
    /// `mode`, and answers it with `response`.
    async fn expect_fchmod(&mut self, fd: u64, mode: u32, response: RemoteResult<()>) {
        assert_eq!(
            self.intproxy.recv().await,
            ClientMessage::FileRequest(FileRequest::Fchmod(FchmodRequest { fd, mode })),
            "expected the mode of the created file"
        );
        self.intproxy
            .send(DaemonMessage::File(FileResponse::Fchmod(response)))
            .await;
    }
}

/// An open that creates a remote file fails when the remote then can't set the file's mode, and
/// the supervisor removes the file. Otherwise the program would get a file whose mode may grant
/// more than the program asked for.
#[tokio::test(flavor = "multi_thread")]
async fn create_fails_when_the_mode_cant_be_set() {
    const FD: u64 = 0x58;
    let mut scripted = Scripted::shell(CREATE, RUN_TIMEOUT).await;
    scripted.expect_creation(FD).await;
    let refused = ResponseError::from(io::Error::from_raw_os_error(libc::EPERM));
    scripted.expect_fchmod(FD, 0o644, Err(refused)).await;
    assert_eq!(
        scripted.intproxy.recv().await,
        ClientMessage::FileRequest(FileRequest::Unlink(UnlinkRequest {
            pathname: CREATED.into()
        })),
        "expected the removal of the created file"
    );
    scripted
        .intproxy
        .send(DaemonMessage::File(FileResponse::Unlink(Ok(()))))
        .await;
    scripted.expect_close(FD).await;

    let outcome = scripted.running.wait();
    outcome.expect_code(0).expect_stdout("create=1\n");
    assert!(
        outcome.stderr().contains("Operation not permitted"),
        "the shell should report the EPERM of the `Fchmod`\n{outcome}"
    );
}

/// When an open creates a remote file, the supervisor sets the file's mode to the one that the
/// program asked for, even when the program's thread is killed while the open waits for the
/// remote. Otherwise the file would keep the mode that the remote's umask gave it. The supervisor
/// then closes the file.
#[tokio::test(flavor = "multi_thread")]
async fn create_of_a_killed_thread_gets_its_mode() {
    const FD: u64 = 0x59;
    let script =
        format!("umask 077; ({CREATE}) & echo \"subshell $!\"; wait; echo waited; sleep 30");
    let mut scripted = Scripted::shell(&script, Duration::from_secs(60)).await;
    scripted.expect_creation_request().await;
    let line = scripted.line("subshell ");
    let subshell = Pid::from_raw(line["subshell ".len()..].parse().unwrap());
    kill(subshell, Signal::SIGKILL).expect("kill the subshell");
    scripted.line("waited");

    scripted.answer_open(FD).await;
    scripted.expect_fchmod(FD, 0o600, Ok(())).await;
    scripted.expect_close(FD).await;
    scripted.running.kill();
}

/// Against an agent older than `COPYFILE_VERSION`, which has no `Fchmod` and no `Ftruncate`, a
/// created file keeps the mode that the remote gave it, as with the `LD_PRELOAD` layer. An open
/// with `O_TRUNC` and `O_APPEND`, which such a remote rejects, fails with `EINVAL`.
#[tokio::test(flavor = "multi_thread")]
async fn old_agent_creates_and_rejects_truncating_appends() {
    const CREATED_FD: u64 = 0x5a;
    const APPENDED_FD: u64 = 0x5b;
    let dir = RunDir::new();
    let program = app("remote_files", "open-trunc-append", Flavor::Glibc);
    let command = dir.command([
        OsStr::new("sh"),
        OsStr::new("-c"),
        OsStr::new(&format!(r#"{CREATE}; "$1" "$2""#)),
        OsStr::new("sh"),
        program.as_os_str(),
        OsStr::new(HELLO),
    ]);
    let mut scripted = Scripted::start(dir, command, RUN_TIMEOUT).await;
    scripted.expect_creation(CREATED_FD).await;
    scripted
        .expect_fchmod(CREATED_FD, 0o644, Err(ResponseError::NotImplemented))
        .await;
    scripted.expect_close(CREATED_FD).await;

    scripted
        .intproxy
        .expect_file_open_with_whatever_options(HELLO, APPENDED_FD)
        .await;
    assert_eq!(
        scripted.intproxy.recv().await,
        ClientMessage::FileRequest(FileRequest::Ftruncate(FtruncateRequest {
            fd: APPENDED_FD,
            length: 0
        })),
        "expected the truncation of the appending file"
    );
    scripted
        .intproxy
        .send(DaemonMessage::File(FileResponse::Ftruncate(Err(
            ResponseError::NotImplemented,
        ))))
        .await;
    scripted.expect_close(APPENDED_FD).await;

    let outcome = scripted.running.wait();
    outcome
        .expect_code(1)
        .expect_stdout("create=0\nOPEN ERR EINVAL\n");
}

/// `chmod`, `chown` and `touch` change the mode, the owner and the times of a remote directory,
/// which the supervisor opens to change them: by path, by a descriptor of the directory with
/// `fchmodat2(AT_EMPTY_PATH)`, and with `futimens`. An agent that can't change the metadata of a
/// directory refuses the changes with `NotFile`, and they then fail with `EPERM`, which the tools
/// report, rather than with an `EISDIR` that these syscalls never return.
///
/// The test serves `/remote/data` as a directory, which the tools and the shell open as often as
/// they like.
#[rstest]
#[case::agent(false)]
#[case::agent_without_directory_changes(true)]
#[tokio::test(flavor = "multi_thread")]
async fn metadata_changes_of_a_remote_directory(#[case] refused: bool) {
    // With `-c`, `touch` doesn't open the path first, so it reports the failure of the time
    // change rather than the failure of an open.
    let script = r#"
chmod 700 /remote/data; echo "chmod=$?"
chown "$(id -u):$(id -g)" /remote/data; echo "chown=$?"
touch -c -d @1000000000 /remote/data; echo "touch=$?"
touch -c -d @1100000000 - 1</remote/data; echo "futimens=$?"
"$1" 3 750 3</remote/data; echo "chmod-fd=$?"
"#;
    let dir = RunDir::new();
    let program = app("remote_files", "chmod-fd", Flavor::Glibc);
    let command = dir.command([
        OsStr::new("sh"),
        OsStr::new("-c"),
        OsStr::new(script),
        OsStr::new("sh"),
        program.as_os_str(),
    ]);
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::start(dir, command, RUN_TIMEOUT).await;
    let mut done = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));

    // The changes that reach the remote, without their descriptors.
    let mut changes = Vec::new();
    let mut next_fd = 0x60;
    let directory = MetadataInternal {
        mode: libc::S_IFDIR | 0o755,
        ..Default::default()
    };
    let change_response = || {
        if refused {
            Err(ResponseError::NotFile(0))
        } else {
            Ok(())
        }
    };
    let outcome = loop {
        let message = tokio::select! {
            outcome = &mut done => break outcome.unwrap(),
            message = intproxy.recv() => message,
        };
        let ClientMessage::FileRequest(request) = message else {
            panic!("expected a request about the directory, got {message:?}");
        };
        let response = match request {
            FileRequest::Xstat(XstatRequest { path, .. })
                if path
                    .as_deref()
                    .is_none_or(|path| path == Path::new("/remote/data")) =>
            {
                FileResponse::Xstat(Ok(XstatResponse {
                    metadata: directory,
                }))
            }
            FileRequest::Open(OpenFileRequest { path, .. })
                if path == Path::new("/remote/data") =>
            {
                next_fd += 1;
                FileResponse::Open(Ok(OpenFileResponse { fd: next_fd }))
            }
            FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd }) => {
                FileResponse::OpenDir(Ok(OpenDirResponse {
                    fd: remote_fd | 0x100,
                }))
            }
            FileRequest::Close(..) | FileRequest::CloseDir(..) => continue,
            FileRequest::Fchmod(FchmodRequest { mode, .. }) => {
                changes.push(format!("mode {mode:o}"));
                FileResponse::Fchmod(change_response())
            }
            FileRequest::Fchown(..) => {
                changes.push("owner".to_owned());
                FileResponse::Fchown(change_response())
            }
            FileRequest::Futimens(FutimensRequest { times, .. }) => {
                let modified = times.map(|[_, modified]| modified.tv_sec);
                changes.push(format!("times {modified:?}"));
                FileResponse::Futimens(change_response())
            }
            other => panic!("expected a request about the directory, got {other:?}"),
        };
        intproxy.send(DaemonMessage::File(response)).await;
    };

    outcome.expect_code(0);
    assert_eq!(
        changes,
        [
            "mode 700",
            "owner",
            "times Some(1000000000)",
            "times Some(1100000000)",
            "mode 750",
        ],
        "the changes of the directory's metadata"
    );
    if refused {
        outcome
            .expect_stdout("chmod=1\nchown=1\ntouch=1\nfutimens=1\nCHMOD ERR EPERM\nchmod-fd=1\n");
        let stderr = outcome.stderr();
        assert!(
            !stderr.contains("Is a directory") && stderr.contains("Operation not permitted"),
            "the tools should report EPERM rather than EISDIR\n{outcome}"
        );
    } else {
        outcome.expect_stdout("chmod=0\nchown=0\ntouch=0\nfutimens=0\nCHMOD OK\nchmod-fd=0\n");
    }
}

/// When the configuration keeps a write local, a write relative to a remote directory's descriptor
/// acts on the local path, so that it never reaches the remote. Here a `read_only` pattern keeps
/// the writes local, as the `read` mode would.
#[tokio::test(flavor = "multi_thread")]
async fn writes_relative_to_a_read_only_remote_directory_stay_local() {
    const FD: u64 = 0x54;
    const STREAM_FD: u64 = 0x56;
    let dir = RunDir::new();
    let mut config = config();
    config.feature.fs.read_write = None;
    config.feature.fs.read_only = Some(VecOrSingle::Single("^/remote(/|$)".to_owned()));
    let mut command = dir.command([
        app("remote_files", "dir-writes", Flavor::Glibc).as_os_str(),
        OsStr::new("/remote/data"),
    ]);
    set_config(&mut command, &config);
    let mut scripted = Scripted::start(dir, command, RUN_TIMEOUT).await;
    scripted.expect_open("/remote/data", libc::S_IFDIR).await;
    scripted.answer_open(FD).await;

    // The supervisor opens a stream of each remote directory that the program opens.
    let message = scripted.intproxy.consume_xstats().await;
    assert_matches!(
        message,
        ClientMessage::FileRequest(FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd: FD })),
        "expected the directory stream of the directory"
    );
    scripted
        .intproxy
        .send(DaemonMessage::File(FileResponse::OpenDir(Ok(
            OpenDirResponse { fd: STREAM_FD },
        ))))
        .await;

    // A write that reaches the remote fails the test.
    scripted.intproxy.answer_dir_end(FD, STREAM_FD).await;
    let outcome = scripted.running.wait();
    // There is no local `/remote/data`.
    outcome.expect_code(0).expect_stdout(
        "RENAME ERR ENOENT\nMKDIR ERR ENOENT\nUNLINK ERR ENOENT\nCREATE ERR ENOENT\n",
    );
}

/// An `openat` relative to a remote directory's descriptor still opens the file when another
/// thread closes the descriptor while the `openat` waits for the remote, because the remote
/// directory stays open until the `openat` is done. The test holds the first request about the
/// file for a second, while the program closes the descriptor after 300 ms, and fails when the
/// directory's close comes before the open of the file.
#[tokio::test(flavor = "multi_thread")]
async fn openat_outlives_the_close_of_its_directory() {
    const DIR_FD: u64 = 0x5c;
    const STREAM_FD: u64 = 0x5d;
    const FILE_FD: u64 = 0x5e;
    let dir = RunDir::new();
    let command = dir.command([
        app("remote_files", "openat-during-close", Flavor::Glibc).as_os_str(),
        OsStr::new("/remote/dir"),
        OsStr::new("file.txt"),
    ]);
    let mut scripted = Scripted::start(dir, command, RUN_TIMEOUT).await;
    scripted.expect_open("/remote/dir", libc::S_IFDIR).await;
    scripted.answer_open(DIR_FD).await;
    let message = scripted.intproxy.consume_xstats().await;
    assert_matches!(
        message,
        ClientMessage::FileRequest(FileRequest::FdOpenDir(FdOpenDirRequest {
            remote_fd: DIR_FD
        })),
        "expected the directory stream of the directory"
    );
    scripted
        .intproxy
        .send(DaemonMessage::File(FileResponse::OpenDir(Ok(
            OpenDirResponse { fd: STREAM_FD },
        ))))
        .await;

    let mut held = false;
    loop {
        let message = scripted.intproxy.recv().await;
        let ClientMessage::FileRequest(request) = message else {
            panic!("expected the open of the file, got {message:?}");
        };
        if !held {
            held = true;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let response = match request {
            FileRequest::Xstat(XstatRequest {
                path: Some(path), ..
            }) if path.ends_with("file.txt") => {
                let metadata = MetadataInternal {
                    mode: libc::S_IFREG | 0o644,
                    ..Default::default()
                };
                FileResponse::Xstat(Ok(XstatResponse { metadata }))
            }
            FileRequest::OpenRelative(OpenRelativeFileRequest {
                relative_fd: DIR_FD,
                path,
                ..
            }) if path == Path::new("file.txt") => {
                FileResponse::Open(Ok(OpenFileResponse { fd: FILE_FD }))
            }
            other => panic!("expected the open of the file, got {other:?}"),
        };
        let opened = matches!(response, FileResponse::Open(..));
        scripted.intproxy.send(DaemonMessage::File(response)).await;
        if opened {
            break;
        }
    }

    // The closes of the directory, its stream and the file come now.
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = scripted;
    let outcome = intproxy
        .serve_files(&[], tokio::task::spawn_blocking(move || running.wait()))
        .await
        .unwrap();
    outcome.expect_code(0).expect_stdout("OPENAT OK\n");
}

/// A write to a remote file opened with `O_APPEND` sends at most one request, and returns a short
/// count for the rest of the data. So the appends through other remote descriptors of the file
/// never land in the middle of the write's data.
#[tokio::test(flavor = "multi_thread")]
async fn appending_write_is_short_after_one_request() {
    const CHUNK: usize = 1024 * 1024;
    const FD: u64 = 0x55;

    let dir = RunDir::new();
    let command = dir.command([
        app("remote_files", "append-write", Flavor::Glibc).as_os_str(),
        OsStr::new(HELLO),
        OsStr::new(&(2 * CHUNK).to_string()),
    ]);
    let Scripted {
        mut intproxy,
        running,
        _dir,
    } = Scripted::start(dir, command, RUN_TIMEOUT).await;
    intproxy
        .expect_file_open_with_whatever_options(HELLO, FD)
        .await;
    let message = intproxy.consume_xstats().await;
    let ClientMessage::FileRequest(FileRequest::Write(WriteFileRequest {
        fd: FD,
        write_bytes,
    })) = message
    else {
        panic!("expected the write, got {message:?}");
    };
    assert_eq!(write_bytes.len(), CHUNK, "the size of the write's request");
    intproxy
        .send(DaemonMessage::File(FileResponse::Write(Ok(
            WriteFileResponse {
                written_amount: CHUNK as u64,
            },
        ))))
        .await;

    // A second write fails the test.
    let outcome = intproxy
        .serve_files(&[], tokio::task::spawn_blocking(move || running.wait()))
        .await
        .unwrap();
    outcome
        .expect_code(0)
        .expect_stdout(&format!("WROTE {CHUNK}\n"));
}

/// The operations on a remote file that `feature.fs.prefetch` copied go to the copy, so the reads
/// and writes never reach the remote, where the test serves only `/remote/hello.txt`.
#[tokio::test(flavor = "multi_thread")]
async fn prefetched_files_are_served_from_their_copy() {
    let dir = RunDir::new();
    let prefetched = dir.path().join("prefetched");
    let copy = prefetched.join("remote/config/app.json");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::write(&copy, "copy\n").unwrap();

    let mut config = config();
    config.feature.fs.prefetch = Some(vec!["/remote/config".to_owned()]);
    let script = "cat /remote/config/app.json; echo changed > /remote/config/app.json; \
                  cat /remote/config/app.json; cat /remote/hello.txt";
    let mut command = dir.command(["sh", "-c", script]);
    command.env(MIRRORD_FS_PREFETCH_DIR, &prefetched);
    set_config(&mut command, &config);
    let scripted = Scripted::start(dir, command, RUN_TIMEOUT).await;
    let outcome = scripted.serve_hello().await;
    outcome
        .expect_code(0)
        .expect_stdout(&format!("copy\nchanged\n{HELLO_CONTENT}"));
}

/// The opens of a FIFO at a mapped local path wait for their peer without taking the threads that
/// the other opens need. The test starts more readers than the blocking pool has threads, and the
/// writer's open still succeeds while they wait.
#[test]
fn mapped_local_fifo_opens_wait_for_their_peer() {
    let dir = RunDir::new();
    let local = dir.path().join("local");
    fs::create_dir(&local).unwrap();
    mkfifo(&local.join("fifo"), Mode::S_IRUSR | Mode::S_IWUSR).expect("mkfifo");

    let mut config = config();
    config.feature.fs.mapping = Some(HashMap::from([(
        "^/mapped".to_owned(),
        local.to_str().unwrap().to_owned(),
    )]));
    // More readers than the supervisor's blocking pool has threads (64). Each reader reads one
    // line, and the writer stays open until all have read theirs, so a reader that opens after
    // the writer gets a line too.
    const READERS: usize = 70;
    let script = format!(
        r#"
i=0; while [ $i -lt {READERS} ]; do {{ read -r line; echo "read $line"; }} < /mapped/fifo & i=$((i + 1)); done
sleep 2
exec 3> /mapped/fifo
i=0; while [ $i -lt {READERS} ]; do echo "$i" >&3; i=$((i + 1)); done
wait
echo done
"#
    );
    let mut command = dir.command(["sh", "-c", &script]);
    set_config(&mut command, &config);
    let outcome = dir.start(command).timeout(Duration::from_secs(20)).wait();
    outcome.expect_code(0).expect_stdout_contains("done");
    let reads = outcome
        .stdout
        .lines()
        .filter(|line| line.starts_with("read "))
        .count();
    assert_eq!(reads, READERS, "each reader should read a line\n{outcome}");
}

/// The supervisor ends its open of a FIFO at a mapped local path when the program's thread is
/// killed while the open waits for its peer. Otherwise the supervisor would stay a reader of the
/// FIFO, and a later writer's open would succeed with the supervisor as its only reader.
#[test]
fn mapped_local_fifo_open_of_a_killed_thread_ends() {
    let dir = RunDir::new();
    let local = dir.path().join("local");
    fs::create_dir(&local).unwrap();
    let fifo = local.join("fifo");
    mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).expect("mkfifo");

    let mut config = config();
    config.feature.fs.mapping = Some(HashMap::from([(
        "^/mapped".to_owned(),
        local.to_str().unwrap().to_owned(),
    )]));
    let script = "(exec 3< /mapped/fifo) & echo \"subshell $!\"; wait; echo waited; sleep 30";
    let mut command = dir.command(["sh", "-c", script]);
    set_config(&mut command, &config);
    let mut running = dir.start(command);
    let Some(line) = running.wait_for_line("subshell ", Duration::from_secs(10)) else {
        panic!("the subshell didn't start\n{}", running.kill());
    };
    let subshell = Pid::from_raw(line["subshell ".len()..].parse().unwrap());
    // Nothing shows that the supervisor's open waits, so the test gives it time to start.
    thread::sleep(Duration::from_millis(500));
    kill(subshell, Signal::SIGKILL).expect("kill the subshell");
    if running
        .wait_for_line("waited", Duration::from_secs(10))
        .is_none()
    {
        panic!("the subshell wasn't killed\n{}", running.kill());
    }

    // A non-blocking open for writing fails when the FIFO has no reader, and when it has one, it
    // completes the reader's open. So the test opens the FIFO only once, after the supervisor has
    // had time to end its open.
    thread::sleep(Duration::from_secs(1));
    let writer = nix::fcntl::open(&fifo, OFlag::O_WRONLY | OFlag::O_NONBLOCK, Mode::empty());
    let outcome = running.kill();
    assert_matches!(
        writer,
        Err(Errno::ENXIO),
        "the FIFO should have no reader, which fails the open of a writer\n{outcome}"
    );
}

/// `openat2` with `O_PATH` of a mapped local directory fails with `EOPNOTSUPP`, as the same open
/// of a remote path does, rather than with the error of a descriptor that the kernel can't inject.
#[test]
fn mapped_local_o_path_fails_like_a_remote_one() {
    let dir = RunDir::new();
    let local = dir.path().join("local");
    fs::create_dir(&local).unwrap();

    let mut config = config();
    config.feature.fs.mapping = Some(HashMap::from([(
        "^/mapped".to_owned(),
        local.to_str().unwrap().to_owned(),
    )]));
    let mut command = dir.command([
        app("remote_files", "open-path", Flavor::Glibc).as_os_str(),
        OsStr::new("/mapped"),
    ]);
    set_config(&mut command, &config);
    dir.run(command)
        .expect_code(1)
        .expect_stdout("OPEN ERR EOPNOTSUPP\n");
}
