#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! Tests of what only the seccomp layer does with the incoming traffic:
//!
//! - the accepts that the supervisor emulates: how signals and stops interrupt them, as they
//!   interrupt the accepts without the layer (`EINTR`, `SA_RESTART`, `SO_RCVTIMEO`, the default
//!   action).
//!
//! The tests of what both layers do are in `tests/incoming_traffic.rs` of `mirrord-layer-tests`.
//!
//! The tests run the programs of `apps/incoming` under the wrapper against the real intproxy, and
//! play the agent through `TestIntProxy`: they confirm the subscriptions, and send the programs'
//! listeners remote connections.
//!
//! The programs check what they see themselves, and a failed check ends a program with the check's
//! message on stderr.

mod common;

use std::{
    ffi::OsStr,
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener as StdTcpListener, TcpStream},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use common::*;
use itertools::Itertools;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR,
    feature::fs::FsModeConfig,
    target::{Target, pod::PodTarget},
};
use mirrord_layer_tests::{
    Layer, TestIntProxy,
    intproxy::{POD_IP, incoming::REMOTE_PEER},
};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use procfs::process::Process;
use rstest::rstest;
use tokio::{net::TcpListener, task::block_in_place};

/// How soon a stop must reach a program that is blocked in an emulated accept.
const PROMPTLY: Duration = Duration::from_millis(500);

/// A port that is free on every local address at the time of the call.
fn free_port() -> u16 {
    StdTcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|listener| listener.local_addr())
        .expect("find a free port")
        .port()
}

/// The harness's [configuration](config) with a pod target, because the supervisor keeps the
/// listeners of a targetless run local. The file mode stays `localwithoverrides`, as in a
/// targetless run, so the files stay local except for the files under `/remote`.
fn incoming_config() -> LayerConfig {
    let mut config = config();
    config.target.path = Some(Target::Pod(PodTarget {
        pod: "test-pod".to_owned(),
        container: None,
    }));
    config.feature.fs.mode = FsModeConfig::LocalWithOverrides;

    config
}

/// The command that runs the build `flavor` of the program `name` of `apps/incoming` with `args`
/// under the wrapper in `dir`, with `config`.
fn command(
    dir: &RunDir,
    name: &str,
    flavor: Flavor,
    args: &[&str],
    config: &LayerConfig,
) -> Command {
    let program = app("incoming", name, flavor);
    let mut command = dir.command(
        [program.as_os_str()]
            .into_iter()
            .chain(args.iter().map(OsStr::new)),
    );
    set_config(&mut command, config);
    command
}

/// Starts `command` against the real intproxy, and returns the run and the intproxy, whose agent
/// the test plays.
async fn start(dir: &RunDir, mut command: Command) -> (Running, TestIntProxy) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    command.env(
        MIRRORD_LAYER_INTPROXY_ADDR,
        listener.local_addr().unwrap().to_string(),
    );
    let running = dir.start(command);
    let intproxy = TestIntProxy::for_layer(listener, None, Layer::Seccomp).await;

    (running, intproxy)
}

// ------------------------------------------------------------------------------------------------
// Signals
// ------------------------------------------------------------------------------------------------

/// `SIGUSR1` interrupts an emulated accept the way it interrupts an accept without the layer, in
/// each mode of `interrupted-accept`.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_accept(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("eintr", "eintr-again", "restart", "restart-early", "timeo-restart")] mode: &str,
) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "interrupted-accept",
        flavor,
        &[mode, &port],
        &incoming_config(),
    );
    let (mut running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.expect_subscription().await;
    if mode == "restart" {
        let line = block_in_place(|| running.wait_for_line("ACCEPTING AGAIN", RUN_TIMEOUT));
        if line.is_none() {
            panic!(
                "the accept didn't restart\n{}",
                block_in_place(|| running.kill())
            );
        }
        intproxy
            .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
            .await;
    }
    block_in_place(|| running.wait()).expect_code(0);
}

/// `SIGTERM`, with its default action, kills the program while it's blocked in an accept.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_kills_a_blocked_accept(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "interrupted-accept",
        flavor,
        &["term", &port],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    intproxy.expect_subscription().await;
    block_in_place(|| running.wait()).expect_signal(Signal::SIGTERM);
}

/// With an `SO_RCVTIMEO` of 500 ms, the accept fails with `EAGAIN` after about 500 ms.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn accept_timeout(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(&dir, "accept-timeout", flavor, &[&port], &incoming_config());
    let (running, mut intproxy) = start(&dir, command).await;

    intproxy.expect_subscription().await;
    block_in_place(|| running.wait()).expect_code(0);
}

/// Whether the thread `tid` of the process `pid` sleeps (state `S`) in `accept` or `accept4`.
fn blocked_in_accept(pid: Pid, tid: Pid) -> bool {
    let sleeping = Process::new(pid.as_raw())
        .and_then(|process| process.task_from_tid(tid.as_raw()))
        .and_then(|task| task.stat())
        .is_ok_and(|stat| stat.state == 'S');
    // The first field of the `syscall` file is the number of the syscall that the thread waits in.
    let syscall = fs::read_to_string(format!("/proc/{pid}/task/{tid}/syscall"))
        .ok()
        .and_then(|line| line.split_whitespace().next()?.parse::<libc::c_long>().ok());

    sleeping && matches!(syscall, Some(libc::SYS_accept | libc::SYS_accept4))
}

/// A stop signal stops a program that is blocked in an emulated accept immediately. After
/// `SIGCONT`, the accept continues and returns the test's connection.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn stop_while_blocked_in_accept(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values(Signal::SIGSTOP, Signal::SIGTSTP)] signal: Signal,
) {
    let port = free_port();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "stopped-accept",
        flavor,
        &[&port.to_string()],
        &incoming_config(),
    );
    let (mut running, mut intproxy) = start(&dir, command).await;
    intproxy.expect_subscription().await;

    block_in_place(|| {
        let Some(line) = running.wait_for_line("BLOCKING ", Duration::from_secs(10)) else {
            panic!("the program didn't start accepting\n{}", running.kill());
        };
        let (pid, tid) = line["BLOCKING ".len()..]
            .split_whitespace()
            .map(|id| Pid::from_raw(id.parse().unwrap()))
            .collect_tuple()
            .expect("the pid and the tid");
        if wait_until(Duration::from_secs(5), || {
            blocked_in_accept(pid, tid).then_some(())
        })
        .is_none()
        {
            panic!("the program didn't block in accept\n{}", running.kill());
        }
        // The test gives the supervisor time to start waiting for the program.
        thread::sleep(Duration::from_millis(300));

        let sent = Instant::now();
        kill(pid, signal).expect("stop the program");
        let stopped = wait_until(PROMPTLY, || {
            (state(pid) == Some('T')).then(|| sent.elapsed())
        });
        thread::sleep(Duration::from_millis(200));
        kill(pid, Signal::SIGCONT).expect("continue the program");
        let connected = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .and_then(|mut stream| stream.write_all(b"stop-token").map(|()| stream));
        let outcome = running.wait();
        assert!(
            stopped.is_some(),
            "the program didn't stop within {PROMPTLY:?}\n{outcome}"
        );
        if let Err(error) = connected {
            panic!("failed to connect to the program's listener: {error}\n{outcome}");
        }
        outcome.expect_code(0);
    });
}
