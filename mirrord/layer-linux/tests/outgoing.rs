#![cfg(target_os = "linux")]
//! Tests of the seccomp layer's outgoing traffic through the remote, which only the seccomp layer
//! does this way, with the programs of `apps/outgoing`. The tests of the outgoing traffic that
//! both layers share are in `mirrord/layer-tests/tests/outgoing_traffic.rs`. These cover:
//!
//! - the receives that the supervisor executes: how signals interrupt them, as they interrupt the
//!   calls without the layer (`EINTR`, `SA_RESTART`, `SO_RCVTIMEO`, the default action), their
//!   non-blocking variants, and the details of `sendmmsg` and `recvmmsg`;
//! - a `connect` or a `sendto` that a signal interrupts while the intproxy is slow, whose restarted
//!   call waits for the request that the intproxy hasn't answered yet, and a `connect` whose
//!   request is never answered;
//!
//! Each test plays the agent through a [`TestIntProxy`], with the real intproxy between it and the
//! supervisor: it answers the connect requests to 192.0.2.1, serves HTTP on port 80, and echoes
//! datagrams. The programs check what they observe, and a failed check fails the program.

mod common;

use std::{
    ffi::OsStr,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    process::Command,
    time::Duration,
};

use common::{fake_intproxy::LocalIntProxy, *};
use mirrord_config::{
    LayerConfig, feature::network::outgoing::OutgoingFilterConfig, util::VecOrSingle,
};
use mirrord_layer_tests::{Layer, TestIntProxy, intproxy::outgoing::Protocol};
use nix::sys::signal::Signal;
use rstest::rstest;
use tokio::{net::TcpListener, time};

/// The address of the remote peers that the tests play.
const REMOTE_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

/// The remote's HTTP server.
const REMOTE_HTTP: SocketAddr = SocketAddr::new(REMOTE_IP, 80);

/// The remote's UDP echo server.
const REMOTE_UDP: SocketAddr = SocketAddr::new(REMOTE_IP, 9191);

/// The remote's other UDP echo server, for a socket that talks to two remote addresses.
const REMOTE_OTHER_UDP: SocketAddr = SocketAddr::new(REMOTE_IP, 9192);

/// How long the tests delay the answer to a connect request, for the tests of an intproxy that is
/// slow.
const SLOW_ANSWER: Duration = Duration::from_millis(1500);

/// Starts the program `name` of `apps/outgoing`, in its `flavor` build, with `args`, under the
/// wrapper in `dir`, with the [default configuration](config), against a new [`TestIntProxy`].
async fn start(dir: &RunDir, flavor: Flavor, name: &str, args: &[&str]) -> (Running, TestIntProxy) {
    start_with(dir, flavor, name, args, &config(), |_| {}).await
}

/// Like [`start`], with `config`, and with `customize` to change the command before it starts.
async fn start_with(
    dir: &RunDir,
    flavor: Flavor,
    name: &str,
    args: &[&str],
    config: &LayerConfig,
    customize: impl FnOnce(&mut Command),
) -> (Running, TestIntProxy) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let program = app("outgoing", name, flavor);
    let mut command = dir.command_for(
        listener.local_addr().unwrap(),
        config,
        [program.as_os_str()]
            .into_iter()
            .chain(args.iter().map(OsStr::new)),
    );
    customize(&mut command);
    let running = dir.start(command);
    let intproxy = TestIntProxy::for_layer(listener, None, Layer::Seccomp).await;
    (running, intproxy)
}

/// Runs `script` against `intproxy` while the program runs, and returns the outcome of the run
/// once both have ended.
///
/// When the program ends first, the test fails with the program's outcome, which tells more than
/// the script that waits for a message that won't come. A program that succeeded leaves the script
/// a few seconds to receive what the program's exit makes the intproxy send, like the closes of
/// its connections.
async fn run(
    running: Running,
    intproxy: &mut TestIntProxy,
    script: impl AsyncFnOnce(&mut TestIntProxy),
) -> Outcome {
    /// How long the script may run after the program has succeeded.
    const SCRIPT_GRACE: Duration = Duration::from_secs(5);

    let mut outcome = tokio::task::spawn_blocking(move || running.wait());
    let script = script(intproxy);
    tokio::pin!(script);
    tokio::select! {
        () = &mut script => (&mut outcome).await.expect("the wait doesn't panic"),
        outcome = &mut outcome => {
            let outcome = outcome.expect("the wait doesn't panic");
            let script_finished = outcome.status.success()
                && time::timeout(SCRIPT_GRACE, script).await.is_ok();
            assert!(script_finished, "the program ended before the script\n{outcome}");
            outcome
        }
    }
}

/// Accepts a UDP connection to the remote's echo server, and echoes `count` datagrams on it.
async fn echo_on_one_connection(intproxy: &mut TestIntProxy, count: usize) {
    let connection = intproxy.expect_connect(Protocol::Udp, REMOTE_UDP).await;
    for _ in 0..count {
        intproxy.echo(Protocol::Udp, connection).await;
    }
}

/// Connects a TCP socket to the remote, whose addresses the supervisor fakes, and checks that
/// `getpeername` and `getsockname` fail as without the layer for invalid lengths.
#[rstest]
#[tokio::test]
async fn faked_addresses_with_invalid_lengths(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "faked-address-lengths", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        intproxy.expect_connect(Protocol::Tcp, REMOTE_HTTP).await;
    })
    .await
    .expect_code(0);
}

/// A `sendmmsg` or a `recvmmsg` whose second entry is read-only returns 1, as it does without the
/// layer, because the second message is transferred but its result can't be written.
#[rstest]
#[tokio::test]
async fn mmsg_with_a_read_only_entry(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "mmsg-read-only-entry", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        intproxy.echo_datagrams(REMOTE_UDP, 2).await;
    })
    .await
    .expect_code(0);
}

/// Without `MSG_WAITFORONE`, a blocking `recvmmsg` waits for all its entries, checks its timeout
/// only after each message, and writes the time left back, as it does without the layer.
#[rstest]
#[tokio::test]
async fn recvmmsg_waits_as_without_the_layer(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "recvmmsg-wait", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        echo_on_one_connection(intproxy, 6).await;
    })
    .await
    .expect_code(0);
}

/// A `sendmmsg` sends a datagram to a local socket and then a datagram to the remote, under a
/// hostname filter that tells the two apart only once it has resolved the hostname. Each datagram
/// reaches its own destination.
#[rstest]
#[tokio::test]
async fn sendmmsg_to_local_and_remote(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let mut config = config();
    config.feature.network.outgoing.ignore_localhost = false;
    config.feature.network.outgoing.filter = Some(OutgoingFilterConfig::Remote(
        VecOrSingle::Single("remote.test".to_owned()),
    ));
    let dir = RunDir::new();
    let (running, mut intproxy) = start_with(
        &dir,
        flavor,
        "sendmmsg-local-and-remote",
        &[],
        &config,
        |_| {},
    )
    .await;
    intproxy.answer_names([("remote.test", REMOTE_IP)]);
    run(running, &mut intproxy, async |intproxy| {
        intproxy.echo_datagrams(REMOTE_UDP, 1).await;
    })
    .await
    .expect_code(0);
}

// ------------------------------------------------------------------------------------------------
// Signals
// ------------------------------------------------------------------------------------------------

/// `SIGUSR1` interrupts a receive that the supervisor executes on a UDP socket connected to the
/// remote the way it interrupts a receive without the layer, in each mode of the program.
#[rstest]
#[tokio::test]
async fn interrupted_receive(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("recvfrom", "recvmsg", "recvmmsg")] call: &str,
    #[values("eintr", "eintr-again", "restart", "restart-early", "timeo-restart")] mode: &str,
) {
    // The test echoes the warm-up's datagram, and the datagrams that the program sends for the
    // call.
    let echoes = match mode {
        "eintr" | "timeo-restart" => 1,
        "restart" | "restart-early" => 2,
        _ => 3,
    };
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "interrupted-receive", &[call, mode]).await;
    run(running, &mut intproxy, async |intproxy| {
        echo_on_one_connection(intproxy, echoes).await;
    })
    .await
    .expect_code(0);
}

/// `SIGTERM`, with its default action, kills the program while it's blocked in a receive.
#[rstest]
#[tokio::test]
async fn sigterm_kills_a_blocked_receive(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("recvfrom", "recvmsg", "recvmmsg")] call: &str,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "interrupted-receive", &[call, "term"]).await;
    run(running, &mut intproxy, async |intproxy| {
        echo_on_one_connection(intproxy, 1).await;
    })
    .await
    .expect_signal(Signal::SIGTERM);
}

/// With an `SO_RCVTIMEO` of 500 ms, the receive fails with `EAGAIN` after about 500 ms.
#[rstest]
#[tokio::test]
async fn receive_timeout(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("recvfrom", "recvmsg", "recvmmsg")] call: &str,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "receive-timeout", &[call]).await;
    run(running, &mut intproxy, async |intproxy| {
        echo_on_one_connection(intproxy, 1).await;
    })
    .await
    .expect_code(0);
}

/// With `O_NONBLOCK` or `MSG_DONTWAIT`, a receive fails with `EAGAIN` immediately when nothing is
/// queued, and returns the datagram once `poll` reports the socket readable.
#[rstest]
#[tokio::test]
async fn non_blocking_receive(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("recvfrom", "recvmsg", "recvmmsg")] call: &str,
    #[values("o_nonblock", "dontwait")] how: &str,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "non-blocking-receive", &[call, how]).await;
    run(running, &mut intproxy, async |intproxy| {
        echo_on_one_connection(intproxy, 2).await;
    })
    .await
    .expect_code(0);
}

/// `epoll` reports a queued datagram, and the receive returns it with the remote source.
#[rstest]
#[tokio::test]
async fn epoll_receive(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("recvfrom", "recvmsg", "recvmmsg")] call: &str,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "epoll-receive", &[call]).await;
    run(running, &mut intproxy, async |intproxy| {
        echo_on_one_connection(intproxy, 2).await;
    })
    .await
    .expect_code(0);
}

/// A receive waits on an unconnected UDP socket while another thread's `sendto` creates a route,
/// either the socket's first route or another one. The receive returns the echo with the remote
/// source.
#[rstest]
#[tokio::test]
async fn receive_during_a_new_route(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("recvfrom", "recvmsg", "recvmmsg")] call: &str,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "receive-during-a-new-route", &[call]).await;
    run(running, &mut intproxy, async |intproxy| {
        intproxy.echo_datagrams(REMOTE_UDP, 1).await;
        intproxy.echo_datagrams(REMOTE_OTHER_UDP, 1).await;
    })
    .await
    .expect_code(0);
}

/// A handled signal interrupts a connect of a UDP socket to the remote, or a `sendto` of a datagram
/// to it, while the intproxy takes 1.5 s to answer the connect request. The restarted or repeated
/// call completes with the answer to the interrupted call's request, so the remote gets only one
/// request. The supervisor restarts the connect even without `SA_RESTART`, because a datagram
/// connect never waits in the kernel.
///
/// The intproxy answers a TCP connect itself, before the agent has connected, so only the
/// datagrams wait for the agent.
#[rstest]
#[tokio::test]
async fn outgoing_call_interrupted_while_the_intproxy_is_slow(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values("connect", "sendto")] call: &str,
    #[values("restart", "eintr")] mode: &str,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) =
        start(&dir, flavor, "interrupted-outgoing-call", &[call, mode]).await;
    run(running, &mut intproxy, async |intproxy| {
        let uid = intproxy
            .expect_connect_request(Protocol::Udp, REMOTE_UDP)
            .await;
        time::sleep(SLOW_ANSWER).await;
        let connection = intproxy
            .answer_connect(Protocol::Udp, uid, REMOTE_UDP)
            .await;
        intproxy.echo(Protocol::Udp, connection).await;
    })
    .await
    .expect_code(0);
}

/// A blocking connect to the remote whose local server never completes the connection waits until
/// `SO_SNDTIMEO` expires, as it does without the layer. Meanwhile the supervisor keeps answering
/// the other syscalls, rather than waiting in the kernel's connect itself.
///
/// The test runs against a [`LocalIntProxy`], because the real intproxy accepts each connection on
/// a listener of its own, whose backlog a test can't fill, so the kernel's connect never waits
/// there.
#[rstest]
fn connect_to_a_full_backlog(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let intproxy = LocalIntProxy::start();
    let dir = RunDir::new();
    let program = app("outgoing", "connect-to-a-full-backlog", flavor);
    let command = dir.command_for(intproxy.address(), &config(), [program]);
    dir.run(command).expect_code(0);
}

/// A connect of a UDP socket whose intproxy request is never answered fails with `ENETUNREACH`
/// after the remote timeout, like a connect to a destination without a route. The intproxy answers
/// a TCP connect itself, before the agent has connected, so only a datagram socket's connect waits
/// for the agent.
#[tokio::test]
async fn connect_fails_at_the_deadline() {
    const REMOTE_TIMEOUT_MS: &str = "1000";

    let dir = RunDir::new();
    let (running, mut intproxy) = start_with(
        &dir,
        Flavor::Glibc,
        "connect-deadline",
        &[REMOTE_TIMEOUT_MS],
        &config(),
        |command| {
            command.env(REMOTE_TIMEOUT_ENV, REMOTE_TIMEOUT_MS);
        },
    )
    .await;
    run(running, &mut intproxy, async |intproxy| {
        intproxy
            .expect_connect_request(Protocol::Udp, REMOTE_UDP)
            .await;
    })
    .await
    .expect_code(0);
}
