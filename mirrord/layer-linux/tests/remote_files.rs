#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! The tests of remote files that only the seccomp layer has. They cover:
//!
//! - the data syscalls that the supervisor emulates on the dummy descriptors of remote files:
//!   reads, writes, offsets that dup and fork share, stat, directories, copies, mmap, metadata and
//!   unsupported opens;
//! - changes made on the remote side;
//! - the release of remote files in the intproxy once the program has closed them;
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
    fs,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use common::{fake_intproxy::LocalIntProxy, remote_fs::HELLO_CONTENT, *};
use mirrord_config::MIRRORD_LAYER_INTPROXY_ADDR;
use mirrord_layer_tests::{Layer, Served, TestIntProxy};
use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse,
    file::{
        CloseFileRequest, FchmodRequest, FchownRequest, FdOpenDirRequest, FsMetadataInternalV2,
        FutimensRequest, MetadataInternal, OpenDirResponse, OpenFileRequest, OpenFileResponse,
        ReadFileResponse, ReadLimitedFileRequest, SeekFileRequest, SeekFileResponse,
        SeekFromInternal, Timespec, WriteFileRequest, WriteFileResponse, XstatFsResponseV2,
        XstatRequest, XstatResponse,
    },
};
use nix::unistd::{Gid, Uid};
use procfs::process::Process;
use rstest::rstest;
use tokio::{net::TcpListener, sync::watch};

/// The remote file that the tests read when the remote should work.
const HELLO: &str = "/remote/hello.txt";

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
}
