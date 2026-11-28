#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! Tests of what only the seccomp layer does with the incoming traffic:
//!
//! - the accepts that the supervisor emulates: how signals and stops interrupt them, as they
//!   interrupt the accepts without the layer (`EINTR`, `SA_RESTART`, `SO_RCVTIMEO`, the default
//!   action), many threads that accept on one listener, and non-blocking accepts;
//! - subscriptions that the remote never answers, answers late, or refuses, and metadata requests
//!   that the intproxy never answers or answers late;
//! - the teardown of the subscriptions once the program's listeners are destroyed, including
//!   listeners that share an address with `SO_REUSEPORT`, and when `sock_diag` is unavailable;
//! - the delivery of the accepted connections: invalid address lengths, the connections that wait
//!   for the next accept, a process without free descriptors, and processes that aren't dumpable.
//!
//! The tests of what both layers do are in `tests/incoming_traffic.rs` of `mirrord-layer-tests`.
//!
//! The tests run the programs of `apps/incoming` under the wrapper against the real intproxy, and
//! play the agent through `TestIntProxy`: they confirm or refuse the subscriptions, and send the
//! programs' listeners remote connections. A subscription that the remote never answers is one that
//! the test doesn't answer. Three tests run against the fake intproxy instead (see
//! `common/remote_net.rs`), because they delay or withhold the intproxy's answer to the metadata
//! request of an accepted connection, which the intproxy answers by itself, without the agent.
//!
//! The programs check what they see themselves, and a failed check ends a program with the check's
//! message on stderr.

mod common;

use std::{
    ffi::OsStr,
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener as StdTcpListener, TcpStream, UdpSocket},
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use common::{
    fake_intproxy::LocalIntProxy,
    remote_net::{NetHooks, NetRequest},
    *,
};
use core::assert_matches;
use itertools::Itertools;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR,
    feature::fs::FsModeConfig,
    target::{Target, pod::PodTarget},
    util::VecOrSingle,
};
use mirrord_intproxy_protocol::PortSubscription;
use mirrord_layer_tests::{
    Layer, TestIntProxy,
    intproxy::{POD_IP, incoming::REMOTE_PEER},
};
use mirrord_protocol::{
    ClientMessage, DaemonMessage, ResponseError,
    tcp::{DaemonTcp, LayerTcp, MirrorType},
};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use procfs::process::Process;
use rstest::rstest;
use tokio::{net::TcpListener, task::block_in_place, time::timeout};

/// How soon a stop must reach a program that is blocked in an emulated accept.
const PROMPTLY: Duration = Duration::from_millis(500);

/// The remote timeout in the tests of a remote that doesn't answer.
const REMOTE_TIMEOUT: Duration = Duration::from_millis(1000);

/// How long the supervisor may take to undo the subscription of a destroyed listener.
const UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);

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

/// The command that runs `accept-own-connection` of `mirrord-layer-tests` with `args` under the
/// wrapper in `dir`, with the [incoming configuration](incoming_config).
fn accept_own_connection(dir: &RunDir, args: &[&str]) -> Command {
    let program = program(
        "layer-tests/apps/incoming-traffic",
        "accept-own-connection",
        Flavor::Glibc,
    );
    let mut command = dir.command(
        [program.as_os_str()]
            .into_iter()
            .chain(args.iter().map(OsStr::new)),
    );
    set_config(&mut command, &incoming_config());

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

/// Makes the program that `command` runs, which prints `BLOCKED <what>` while its accepts or
/// connects are blocked, wait for [`check_supervisor`]. See `apps/incoming/src/supervisor.rs`.
fn wait_for_the_supervisor_check(dir: &RunDir, command: &mut Command) {
    command.env("SUPERVISOR_CHECKED", dir.path().join("supervisor-checked"));
}

/// Waits until the program prints `BLOCKED <what>`, and then checks that no thread of the
/// supervisor waits in an accept or a connect, because the supervisor should wait for the
/// program's sockets on its runtime. Then tells the program to go on, and waits for its end. See
/// [`wait_for_the_supervisor_check`].
fn check_supervisor(dir: &RunDir, mut running: Running) -> Outcome {
    const SOCKET_CALLS: [libc::c_long; 3] =
        [libc::SYS_accept, libc::SYS_accept4, libc::SYS_connect];

    let blocked = running.wait_for_line("BLOCKED ", Duration::from_secs(20));
    let supervisor = running.supervisor();

    // The first field of a thread's `syscall` file is the number of the syscall that it waits in.
    // A thread that has exited meanwhile has no file.
    let waiting = supervisor
        .into_iter()
        .flat_map(|supervisor| {
            fs::read_dir(format!("/proc/{supervisor}/task")).expect("list the supervisor's threads")
        })
        .map(|task| task.expect("list the supervisor's threads").path())
        .filter(|task| match fs::read_to_string(task.join("syscall")) {
            Ok(syscall) => syscall
                .split_whitespace()
                .next()
                .and_then(|number| number.parse().ok())
                .is_some_and(|number| SOCKET_CALLS.contains(&number)),
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => false,
            Err(error) => panic!("read {}: {error}", task.join("syscall").display()),
        })
        .collect_vec();
    fs::write(dir.path().join("supervisor-checked"), "").unwrap();

    let outcome = running.wait();
    let (Some(blocked), Some(_)) = (blocked, supervisor) else {
        panic!("the program should run under a supervisor, and block its calls\n{outcome}");
    };
    assert!(
        waiting.is_empty(),
        "while the program's calls were blocked ({blocked:?}), no thread of the supervisor should \
         wait in an accept or a connect, but the threads {waiting:?} did\n{outcome}"
    );

    outcome
}

/// Waits until the intproxy unsubscribes `subscription` while the program still runs, then kills
/// the program.
async fn expect_unsubscribed_while_running(
    intproxy: &mut TestIntProxy,
    subscription: &PortSubscription,
    mut running: Running,
) -> Outcome {
    let unsubscribed = timeout(
        UNSUBSCRIBE_TIMEOUT,
        intproxy.expect_unsubscription(subscription),
    )
    .await;
    let still_running = block_in_place(|| running.is_running());
    let outcome = block_in_place(|| running.kill());
    assert!(
        unsubscribed.is_ok() && still_running,
        "the intproxy should unsubscribe {subscription:?} while the program runs\n{outcome}"
    );

    outcome
}

/// The contents of all the log files in `dir`, concatenated.
fn read_logs(dir: &Path) -> String {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| {
                    String::from_utf8_lossy(&fs::read(entry.path()).unwrap_or_default())
                        .into_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------------------------------------------
// The program's own listeners
// ------------------------------------------------------------------------------------------------

/// A blocking connect to the program's listener, which the supervisor bound to another port, waits
/// for room in the full backlog and gets an `SA_RESTART` signal. The restarted connect then
/// completes in the kernel, no thread of the supervisor waits for it, and it returns 0. The connect
/// goes neither through the remote nor to the other process that listens on the port.
#[tokio::test(flavor = "multi_thread")]
async fn restarted_connection_to_an_own_listener() {
    let occupied = StdTcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    occupied.set_nonblocking(true).unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let mut config = incoming_config();
    config.feature.network.outgoing.ignore_localhost = false;
    let dir = RunDir::new();
    let mut command = command(
        &dir,
        "restarted-connect-to-own-listener",
        Flavor::Glibc,
        &[&port],
        &config,
    );
    wait_for_the_supervisor_check(&dir, &mut command);
    let (running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.expect_subscription().await;
    block_in_place(|| check_supervisor(&dir, running)).expect_code(0);
    // A connect through the remote would come before the unsubscription.
    intproxy.expect_unsubscription(&subscription).await;
    assert!(
        occupied.accept().is_err(),
        "the connection shouldn't go to the other process's listener"
    );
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

/// With `O_NONBLOCK`, the accept fails with `EAGAIN` immediately, and returns the remote connection
/// once `poll` reports the listener readable.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn non_blocking_accept(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "non-blocking-accept",
        flavor,
        &[&port],
        &incoming_config(),
    );
    let (mut running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.expect_subscription().await;
    if block_in_place(|| running.wait_for_line("POLLING", RUN_TIMEOUT)).is_none() {
        panic!(
            "the program didn't poll\n{}",
            block_in_place(|| running.kill())
        );
    }
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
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

/// 8 threads block in accept on one listener and get signals all the time while 200 clients
/// connect. Each connection is accepted exactly once, and the supervisor waits for the accepts
/// without threads of its own.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn many_threads_accept(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let mut command = command(
        &dir,
        "accept-threads",
        flavor,
        &["8", "200", &port],
        &incoming_config(),
    );
    wait_for_the_supervisor_check(&dir, &mut command);
    let (running, mut intproxy) = start(&dir, command).await;

    intproxy.expect_subscription().await;
    block_in_place(|| check_supervisor(&dir, running)).expect_code(0);
}

/// Like [`many_threads_accept`], but the fake intproxy answers the metadata request of each
/// connection after 30 ms. The signals then reach threads that have dequeued a connection, and the
/// supervisor queues that connection for the restarted accept. Each connection is still accepted
/// exactly once.
#[rstest]
fn many_threads_accept_with_slow_metadata(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let intproxy = LocalIntProxy::with_net_hooks(NetHooks {
        slow: vec![NetRequest::IncomingMetadata],
        slow_delay: Duration::from_millis(30),
        ..Default::default()
    });
    let dir = RunDir::new();
    let logs = dir.path().join("logs");
    let port = free_port().to_string();
    let mut command = command(
        &dir,
        "accept-threads",
        flavor,
        &["8", "200", &port],
        &incoming_config(),
    );
    command
        .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string())
        .env("MIRRORD_LOG", "mirrord_layer_linux=debug")
        .env("MIRRORD_LAYER_LOG_PATH", &logs);
    wait_for_the_supervisor_check(&dir, &mut command);
    let outcome = check_supervisor(&dir, dir.start(command));
    outcome.expect_code(0);

    let queued = read_logs(&logs)
        .matches("queued for the next accept")
        .count();
    assert_ne!(
        queued, 0,
        "no connection was queued for a restarted accept, so the test checked nothing\n{outcome}"
    );
}

// ------------------------------------------------------------------------------------------------
// A remote that doesn't answer
// ------------------------------------------------------------------------------------------------

/// For a subscription that the remote never answers or answers after the deadline, `listen`
/// returns immediately. Until the deadline, the listener counts as subscribed, and after it, the
/// listener is local and the user gets an error. Either way, the program's connections keep their
/// real peer. After the deadline, the supervisor undoes the subscription, because the intproxy may
/// still execute it. The intproxy sends the agent the unsubscription once the agent answers, so
/// only a late answer shows it, while the program still runs.
#[rstest]
#[case::never(false)]
#[case::late(true)]
#[tokio::test(flavor = "multi_thread")]
async fn subscription_past_the_deadline(#[case] late: bool) {
    let port = free_port();
    let dir = RunDir::new();
    let mut command = accept_own_connection(
        &dir,
        &[&port.to_string(), "--rounds", "2", "--pause", "1500"],
    );
    command.env(REMOTE_TIMEOUT_ENV, REMOTE_TIMEOUT.as_millis().to_string());
    let (mut running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.recv_subscription().await;
    if late {
        tokio::time::sleep(REMOTE_TIMEOUT * 2).await;
        intproxy.answer_subscription(&subscription, Ok(port)).await;
        let undone = timeout(
            UNSUBSCRIBE_TIMEOUT,
            intproxy.expect_unsubscription(&subscription),
        )
        .await;
        if undone.is_err() || !block_in_place(|| running.is_running()) {
            panic!(
                "the subscription should be undone while the program runs\n{}",
                block_in_place(|| running.kill())
            );
        }
    }
    let outcome = block_in_place(|| running.wait());
    outcome.expect_code(0);

    let listen_ms = outcome
        .lines_after("LISTEN OK ")
        .exactly_one()
        .ok()
        .and_then(|listen_ms| listen_ms.parse::<u64>().ok());
    assert_matches!(
        listen_ms,
        Some(0..=100),
        "listen should return immediately\n{outcome}"
    );
    assert!(
        outcome
            .stderr()
            .contains(&format!("mirrord: failed to subscribe to port {port}")),
        "the user should get an error about the failed subscription\n{outcome}"
    );
}

/// When the intproxy never answers a metadata request, the dequeued connection is delivered at the
/// deadline with its real peer.
#[test]
fn metadata_past_the_deadline() {
    let intproxy = LocalIntProxy::with_net_hooks(NetHooks {
        hang: vec![NetRequest::IncomingMetadata],
        ..Default::default()
    });
    let dir = RunDir::new();
    let mut command = accept_own_connection(&dir, &[&free_port().to_string()]);
    command
        .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string())
        .env(REMOTE_TIMEOUT_ENV, REMOTE_TIMEOUT.as_millis().to_string());
    let outcome = dir.run(command);
    outcome.expect_code(0);

    let Ok(accepted_ms) = outcome.lines_after("ACCEPT OK ").exactly_one() else {
        panic!("the program should accept once\n{outcome}");
    };
    let elapsed = Duration::from_millis(accepted_ms.parse().unwrap());
    assert!(
        (REMOTE_TIMEOUT..=REMOTE_TIMEOUT + Duration::from_secs(2)).contains(&elapsed),
        "the accept should return after the remote timeout of {REMOTE_TIMEOUT:?}, but returned \
         after {elapsed:?}\n{outcome}"
    );
}

/// When the remote refuses a subscription, the listener is local, and the user gets an error,
/// because `listen` already succeeded. The program's connection keeps its real peer.
#[tokio::test(flavor = "multi_thread")]
async fn refused_subscription() {
    let port = free_port();
    let dir = RunDir::new();
    let command = accept_own_connection(&dir, &[&port.to_string(), "--pause", "500"]);
    let (running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.recv_subscription().await;
    intproxy
        .answer_subscription(&subscription, Err(ResponseError::PortAlreadyStolen(port)))
        .await;
    let outcome = block_in_place(|| running.wait());
    outcome.expect_code(0);

    let expected = format!("mirrord: failed to subscribe to port {port} (the intproxy refused it");
    assert!(
        outcome.stderr().contains(&expected),
        "the user should get the error {expected:?}\n{outcome}"
    );
}

// ------------------------------------------------------------------------------------------------
// Teardown
// ------------------------------------------------------------------------------------------------

/// A listener that the program closes is unsubscribed while the program keeps running. This
/// includes Go's listeners, which fall back to TCP because the seccomp filter makes the creation
/// of an MPTCP socket fail, and the supervisor sees the destruction of a TCP socket.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn closed_listeners_are_unsubscribed(
    #[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor,
) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "close-listener",
        flavor,
        &[&port, "10000"],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.expect_subscription().await;
    expect_unsubscribed_while_running(&mut intproxy, &subscription, running).await;
}

/// Threads make listeners on their ports again and again and connect to each, while the supervisor
/// learns of the closed listeners in the background. Every connection has its real peer, and every
/// subscription is undone once the listeners are closed, while the program still runs.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn listeners_again_and_again(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let ports = (0..4).map(|_| free_port().to_string()).collect_vec();
    let args = ["25", "10000"]
        .into_iter()
        .chain(ports.iter().map(String::as_str))
        .collect_vec();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "listeners-again-and-again",
        flavor,
        &args,
        &incoming_config(),
    );
    let (mut running, mut intproxy) = start(&dir, command).await;

    // After `DONE`, the program makes no listeners, so once each subscription has its
    // unsubscription, every subscription is undone.
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut subscriptions, mut unsubscriptions) = (0, 0);
    while subscriptions == 0
        || subscriptions != unsubscriptions
        || !running.stdout().lines().contains(&"DONE")
    {
        if Instant::now() > deadline {
            panic!(
                "every subscription should be undone while the program runs, but the intproxy \
                 made {subscriptions} subscriptions and {unsubscriptions} unsubscriptions\n{}",
                block_in_place(|| running.kill())
            );
        }
        let Ok(message) = timeout(Duration::from_millis(100), intproxy.recv()).await else {
            continue;
        };
        match message {
            ClientMessage::Tcp(LayerTcp::PortSubscribe(port)) => {
                subscriptions += 1;
                intproxy
                    .send(DaemonMessage::Tcp(DaemonTcp::SubscribeResult(Ok(port))))
                    .await;
            }
            ClientMessage::Tcp(LayerTcp::PortUnsubscribe(..)) => unsubscriptions += 1,
            other => {
                panic!("the program should only subscribe and unsubscribe, and sent {other:?}")
            }
        }
    }
    if !block_in_place(|| running.is_running()) {
        panic!(
            "the program should still run after its subscriptions are undone\n{}",
            block_in_place(|| running.wait())
        );
    }
    block_in_place(|| running.kill());
}

/// Two listeners of the program on one address with `SO_REUSEPORT` share the subscription. Once the
/// program closes one, the other one still gets the remote connections, and the subscription is
/// undone only once both are closed. This holds even when the supervisor has bound the listeners
/// to another port, because another process listens on the requested one.
#[rstest]
#[case::free_port(false)]
#[case::port_in_use(true)]
#[tokio::test(flavor = "multi_thread")]
async fn reuseport_listeners_share_the_subscription(#[case] in_use: bool) {
    let occupied = StdTcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let port = if in_use {
        occupied.local_addr().unwrap().port()
    } else {
        free_port()
    };
    let dir = RunDir::new();
    let command = command(
        &dir,
        "reuseport-listeners",
        Flavor::Glibc,
        &[&port.to_string(), "10000"],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    // A second subscription of the address fails `expect_unsubscription`.
    let subscription = intproxy.expect_subscription().await;
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
    let outcome = expect_unsubscribed_while_running(&mut intproxy, &subscription, running).await;
    assert!(
        outcome.stdout.contains("CLOSED"),
        "the subscription was undone before both listeners were closed\n{outcome}"
    );
}

/// Two listeners of the program on one address with `SO_REUSEPORT` share the connections that
/// weren't delivered, see `apps/incoming/src/reuseport_undelivered_connections.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn reuseport_listeners_share_undelivered_connections() {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "reuseport-undelivered-connections",
        Flavor::Glibc,
        &[&port, "10"],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    intproxy.expect_subscription().await;
    block_in_place(|| running.wait()).expect_code(0);
}

/// When the supervisor can't watch for destroyed sockets with `sock_diag`, it reads the live
/// sockets from `/proc/net` every few seconds instead. It then undoes the subscription of a closed
/// listener without showing the user an error.
#[tokio::test(flavor = "multi_thread")]
async fn sock_diag_unavailable() {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let mut command = command(
        &dir,
        "close-listener",
        Flavor::Glibc,
        &[&port, "15000"],
        &incoming_config(),
    );
    deny_sock_diag(&mut command);
    let (mut running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.expect_subscription().await;
    let undone = timeout(
        Duration::from_secs(10),
        intproxy.expect_unsubscription(&subscription),
    )
    .await;
    let still_running = block_in_place(|| running.is_running());
    let outcome = block_in_place(|| running.kill());
    assert!(
        undone.is_ok() && still_running,
        "the subscription should be undone while the program runs\n{outcome}"
    );
    assert!(
        !outcome.stderr().contains("can't learn which sockets"),
        "the user shouldn't get an error about the closed sockets\n{outcome}"
    );
}

/// Without `sock_diag`, a socket that calls `listen` a while after its bind still gets its
/// subscription, although a read of the live sockets from `/proc/net` comes in between, and
/// `/proc/net` doesn't list a TCP socket that is only bound. The pause between the bind and
/// `listen` is longer than the interval of the reads.
#[tokio::test(flavor = "multi_thread")]
async fn late_listen_without_sock_diag() {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let mut command = command(
        &dir,
        "late-listen",
        Flavor::Glibc,
        &[&port, "6000"],
        &incoming_config(),
    );
    deny_sock_diag(&mut command);
    let (running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.expect_subscription().await;
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
    block_in_place(|| running.wait()).expect_code(0);
}

/// A `listen` on a UDP socket that the supervisor bound to another port fails with `EOPNOTSUPP`,
/// as it does without the layer, and `getsockname` still returns the requested port afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn listen_on_a_udp_socket() {
    let occupied = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "udp-listen",
        Flavor::Glibc,
        &[&port],
        &incoming_config(),
    );
    let (running, _intproxy) = start(&dir, command).await;

    block_in_place(|| running.wait()).expect_code(0);
}

// ------------------------------------------------------------------------------------------------
// Delivery
// ------------------------------------------------------------------------------------------------

/// An accept with an address and a NULL length fails with `EFAULT`, and an accept with a negative
/// length fails with `EINVAL`, as they do without the layer.
#[tokio::test(flavor = "multi_thread")]
async fn accept_with_an_invalid_length() {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "invalid-address-length",
        Flavor::Glibc,
        &[&port],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    intproxy.expect_subscription().await;
    block_in_place(|| running.wait()).expect_code(0);
}

/// A remote connection whose delivery fails after its metadata request goes to the next accept,
/// which is in a skipped process. That process gets the connection's real peer, including from
/// `getpeername`.
#[tokio::test(flavor = "multi_thread")]
async fn undelivered_connection_in_a_skipped_process() {
    let mut config = incoming_config();
    config.skip_processes = Some(VecOrSingle::Single("skipped-acceptor".to_owned()));
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "undelivered-to-skipped-process",
        Flavor::Glibc,
        &[&port],
        &config,
    );
    let (running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.expect_subscription().await;
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
    block_in_place(|| running.wait()).expect_code(0);
}

/// While 3 threads are blocked in accept, a connection that wasn't delivered goes to one of them.
/// The supervisor waits for the accepts without threads of its own.
#[test]
fn undelivered_connection_wakes_one_accept() {
    let intproxy = LocalIntProxy::with_net_hooks(NetHooks {
        slow: vec![NetRequest::IncomingMetadata],
        slow_delay: Duration::from_millis(1000),
        ..Default::default()
    });
    let dir = RunDir::new();
    let mut command = command(
        &dir,
        "undelivered-wakes-one-accept",
        Flavor::Glibc,
        &[&free_port().to_string()],
        &incoming_config(),
    );
    command.env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string());
    wait_for_the_supervisor_check(&dir, &mut command);
    check_supervisor(&dir, dir.start(command)).expect_code(0);
}

/// An accept without a free descriptor fails with `EMFILE` right away, as it does without the
/// layer, even a blocking accept before a connection has come. The failed accept of a connection
/// leaves the listener readable for `epoll`, and the next accept returns the connection.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn listener_stays_readable_after_emfile(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "accept-without-descriptors",
        flavor,
        &[&port],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    intproxy.expect_subscription().await;
    block_in_place(|| running.wait()).expect_code(0);
}

/// The accept of a process that isn't dumpable, on a listener that it shares with a dumpable one,
/// fails rather than taking the connection in the kernel, which could block the supervisor's own
/// accept.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn accept_of_a_non_dumpable_process(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let port = free_port().to_string();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "non-dumpable-accept",
        flavor,
        &[&port],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    // The test sends one connection for each process, in case the supervisor can take the
    // non-dumpable process's socket, and that process takes a connection.
    let subscription = intproxy.expect_subscription().await;
    for _ in 0..2 {
        intproxy
            .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
            .await;
    }
    block_in_place(|| running.wait()).expect_code(0);
}

/// The supervisor keeps emulating the accepts on a listener whose subscription failed, so the
/// accept of a process that isn't dumpable on that listener still fails rather than taking a
/// connection in the kernel.
#[tokio::test(flavor = "multi_thread")]
async fn accept_of_a_non_dumpable_process_after_a_refused_subscription() {
    let port = free_port();
    let dir = RunDir::new();
    let command = command(
        &dir,
        "non-dumpable-accept-unsubscribed",
        Flavor::Glibc,
        &[&port.to_string()],
        &incoming_config(),
    );
    let (running, mut intproxy) = start(&dir, command).await;

    let subscription = intproxy.recv_subscription().await;
    assert_eq!(
        subscription,
        PortSubscription::Mirror(MirrorType::All(port))
    );
    intproxy
        .answer_subscription(&subscription, Err(ResponseError::PortAlreadyStolen(port)))
        .await;
    let outcome = block_in_place(|| running.wait());
    outcome.expect_code(0);

    let expected = format!("mirrord: failed to subscribe to port {port}");
    assert!(
        outcome.stderr().contains(&expected),
        "the user should get the error {expected:?}\n{outcome}"
    );
}
