#![cfg(target_os = "linux")]
//! The processes that the configuration skips, and the supervisor's decision for each process.
//! The supervisor tells the kernel to execute the syscalls of a skipped process, so that the
//! process sees the local files rather than the remote ones, while the remote files that it
//! inherited keep working.
//! The behavior that both layers share, like a skipped process seeing the local files, is tested
//! in layer-tests' `files`.
//!
//! The test plays the agent, see [`TestIntProxy::serve_files`].

mod common;

use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::Duration,
};

use common::*;
use core::assert_matches;
use mirrord_config::{MIRRORD_LAYER_INTPROXY_ADDR, util::VecOrSingle};
use mirrord_layer_tests::{Layer, TestIntProxy};
use mirrord_protocol::{
    ClientMessage, DaemonMessage, FileRequest, FileResponse,
    file::{FchmodRequest, OpenFileRequest, OpenFileResponse},
};
use procfs::process::{FDTarget, Process};
use rstest::rstest;
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};

/// What the remote file at the path of [`SameFile`] holds.
const REMOTE: &[u8] = b"remote\n";

/// A file that exists locally, where it holds `local`, and that the test serves at the same path
/// as a remote file, which holds [`REMOTE`].
struct SameFile {
    /// The directory that holds the local file.
    dir: TempDir,
}

impl SameFile {
    fn new() -> Self {
        let same = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::write(same.path(), "local\n").unwrap();

        same
    }

    /// The path of the file, locally and remotely.
    fn path(&self) -> PathBuf {
        self.dir.path().join("same.txt")
    }

    /// Starts `command` under the layer, with `skip_processes` set to `skipped`, and with a
    /// configuration that sends the file's path to the remote. Returns the test's agent, and the
    /// output of the run once it ends.
    async fn start<'a>(
        &self,
        command: impl IntoIterator<Item = &'a OsStr>,
        skipped: &str,
    ) -> (TestIntProxy, JoinHandle<Output>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = config();
        config.skip_processes = Some(VecOrSingle::Single(skipped.to_owned()));
        config.feature.fs.read_write = Some(VecOrSingle::Single(format!(
            "^{}$",
            regex::escape(&self.path().to_string_lossy())
        )));
        let mut command: Command = wrapper(command);
        set_config(&mut command, &config);
        command
            .env(
                MIRRORD_LAYER_INTPROXY_ADDR,
                listener.local_addr().unwrap().to_string(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().expect("the wrapper starts");
        let output = tokio::task::spawn_blocking(move || {
            let output = child.wait_with_output().expect("the wrapper runs");
            println!("{output:?}");
            output
        });

        let intproxy = TestIntProxy::for_layer(listener, None, Layer::Seccomp).await;
        (intproxy, output)
    }

    /// Runs `program <path>` under the layer, like [`Self::start`], and serves the remote file
    /// until the run ends.
    async fn run(&self, program: &str, skipped: &str) -> Output {
        let program = app("remote_files", program, Flavor::Glibc);
        let path = self.path();
        let (mut intproxy, output) = self
            .start([program.as_os_str(), path.as_os_str()], skipped)
            .await;
        intproxy
            .serve_files(&[(path.to_str().unwrap(), REMOTE)], output)
            .await
            .unwrap()
    }
}

/// When a skipped process calls `fchmodat2(fd, "", mode, AT_EMPTY_PATH)`, as `fchmod(fd)` does, on
/// the dummy of a remote file that it inherited, the call changes the remote file rather than the
/// dummy's memfd.
#[tokio::test(flavor = "multi_thread")]
async fn skipped_processes_change_inherited_remote_files() {
    const FD: u64 = 0x5a;

    let same = SameFile::new();
    let local_mode = fs::metadata(same.path()).unwrap().permissions().mode() & 0o7777;
    let program = app("remote_files", "chmod-fd", Flavor::Glibc);
    let path = same.path();
    let (mut intproxy, output) = same
        .start(
            [
                OsStr::new("sh"),
                OsStr::new("-c"),
                OsStr::new(r#"exec 3< "$1" && exec "$2" 3 600"#),
                OsStr::new("sh"),
                path.as_os_str(),
                program.as_os_str(),
            ],
            &program.file_name().unwrap().to_string_lossy(),
        )
        .await;

    let message = intproxy.consume_xstats().await;
    assert_matches!(
        &message,
        ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest { path: opened, .. }))
            if *opened == path,
        "the shell should open the file"
    );
    intproxy
        .send(DaemonMessage::File(FileResponse::Open(Ok(
            OpenFileResponse { fd: FD },
        ))))
        .await;
    let message = intproxy.consume_xstats().await;
    assert_eq!(
        message,
        ClientMessage::FileRequest(FileRequest::Fchmod(FchmodRequest {
            fd: FD,
            mode: 0o600
        })),
        "the skipped program's fchmod should change the remote file"
    );
    intproxy
        .send(DaemonMessage::File(FileResponse::Fchmod(Ok(()))))
        .await;

    let output = intproxy.serve_files(&[], output).await.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "CHMOD OK\n");
    let mode = fs::metadata(same.path()).unwrap().permissions().mode() & 0o7777;
    assert_eq!(
        mode, local_mode,
        "the mode of the local file shouldn't change"
    );
}

/// A process that executes another program from a thread other than its main thread gets the
/// decision for the new program, even when the main thread keeps making syscalls until
/// the exec ends it, so that the supervisor sees these syscalls before the exec completes. The
/// test executes the program in many rounds, because the main thread's syscalls reach the
/// supervisor before the exec completes only in some rounds.
#[tokio::test(flavor = "multi_thread")]
async fn exec_from_another_thread() {
    const ROUNDS: usize = 30;
    let same = SameFile::new();
    let program = app("remote_files", "exec-from-thread", Flavor::Glibc);
    let path = same.path();
    let rounds = ROUNDS.to_string();
    let (mut intproxy, output) = same
        .start(
            [program.as_os_str(), path.as_os_str(), OsStr::new(&rounds)],
            "skipme",
        )
        .await;

    let output = intproxy
        .serve_files(&[(path.to_str().unwrap(), REMOTE)], output)
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "READ remote\n".repeat(ROUNDS + 1)
    );
}

/// Each process of a program gets the supervisor's decision for that program, which the program's
/// output shows.
#[rstest]
// The threads of a process, and the processes that it forks, share the decision for its program,
// even after the program has changed its `argv[0]`. The `LD_PRELOAD` layer behaves the same way,
// because it decides when it loads into the process, and the forked processes keep its decision.
#[case::threads_and_forks_share_the_decision(
    "retitle",
    "skipme",
    "MAIN local\nWORKER local\nCHILD local\n"
)]
// A process whose exec fails keeps the decision for its program, even when the program has changed
// its `argv[0]` since the decision, just as the `LD_PRELOAD` layer stays loaded in the process.
#[case::failed_exec_keeps_the_decision("failed-exec", "skipme", "MAIN local\nAFTER local\n")]
// A process keeps the decision for the program that its parent forked it with, even when the
// parent executes a skipped program before the process makes its first trapped syscall.
#[case::fork_keeps_its_decision_when_the_parent_executes(
    "fork-then-exec",
    "sh",
    "PARENT local\nCHILD remote\n"
)]
#[tokio::test(flavor = "multi_thread")]
async fn decisions(#[case] program: &str, #[case] skipped: &str, #[case] expected: &str) {
    let output = SameFile::new().run(program, skipped).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
}

/// The supervisor forgets a process that fails to execute a program and that its parent reaps
/// without another trapped syscall, rather than keeping a pidfd of the process until the program
/// exits.
#[test]
fn failed_execs_of_reaped_children_are_forgotten() {
    const EXECS: usize = 100;

    let dir = RunDir::new();
    let script = format!(
        "for i in $(seq {EXECS}); do env /nonexistent/mirrord-test 2> /dev/null; done; \
         echo done > done; sleep 10"
    );
    let running = dir.start(dir.command(["sh", "-c", &script]));
    let done = wait_until(Duration::from_secs(20), || {
        dir.path().join("done").exists().then_some(())
    });
    let pidfds = running
        .supervisor()
        .and_then(|supervisor| {
            Process::new(supervisor.as_raw())
                .and_then(|supervisor| supervisor.fd())
                .ok()
        })
        .into_iter()
        .flatten()
        .flatten()
        .filter(|fd| matches!(&fd.target, FDTarget::AnonInode(inode) if inode == "[pidfd]"))
        .count();
    let outcome = running.kill();

    assert!(
        done.is_some(),
        "the program didn't finish its execs\n{outcome}"
    );
    assert!(
        pidfds < EXECS / 2,
        "the supervisor should forget the failed execs, and holds {pidfds} pidfds"
    );
}
