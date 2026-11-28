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
//! - the reconnects and disconnects of a socket, and the routes that a connect takes over;
//! - the closes of the intproxy's connections once the program's sockets are destroyed, including
//!   when `sock_diag` is unavailable.
//!
//! Each test plays the agent through a [`TestIntProxy`], with the real intproxy between it and the
//! supervisor: it answers the connect requests to 192.0.2.1, serves HTTP on port 80, and echoes
//! datagrams. The programs check what they observe, and a failed check fails the program.

mod common;

use std::{
    collections::HashMap,
    ffi::OsStr,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    process::Command,
    time::Duration,
};

use common::{fake_intproxy::LocalIntProxy, *};
use mirrord_config::{
    LayerConfig, feature::network::outgoing::OutgoingFilterConfig, util::VecOrSingle,
};
use mirrord_layer_tests::{
    Layer, TestIntProxy,
    intproxy::outgoing::{Outgoing, Protocol},
};
use mirrord_protocol::ConnectionId;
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

/// Runs `script` against `intproxy` while the program runs, for at most `timeout`, and then kills
/// the program, which must still be running, and must have printed `CLOSED`, for the programs that
/// keep running after they have closed their sockets.
async fn run_then_kill(
    running: Running,
    intproxy: &mut TestIntProxy,
    timeout: Duration,
    script: impl AsyncFnOnce(&mut TestIntProxy),
) {
    let finished = time::timeout(timeout, script(intproxy)).await;
    let outcome = running.kill();
    assert!(
        finished.is_ok(),
        "the script didn't finish within {timeout:?}\n{outcome}"
    );
    assert!(
        outcome.timed_out,
        "the program ended before the script\n{outcome}"
    );
    outcome.expect_stdout_contains("CLOSED");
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

// ------------------------------------------------------------------------------------------------
// Reconnects
// ------------------------------------------------------------------------------------------------

/// A UDP socket that is connected to the remote: a `sendto` to its peer gets the echo, a connect
/// that the kernel rejects keeps the faked peer, and `AF_UNSPEC` disconnects the socket. Each
/// reconnect closes the intproxy's connection to the previous peer, so only the current peer's
/// connection stays open.
#[rstest]
#[tokio::test]
async fn udp_reconnect(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    /// Receives messages of the outgoing traffic until one isn't a close, removes from `open` each
    /// connection that a close names, and returns the message that isn't a close.
    async fn recv_tracking_closes(
        intproxy: &mut TestIntProxy,
        open: &mut Vec<ConnectionId>,
    ) -> Outgoing {
        loop {
            match intproxy.recv_outgoing().await {
                Outgoing::Close {
                    protocol: Protocol::Udp,
                    connection_id,
                } => open.retain(|open| *open != connection_id),
                other => break other,
            }
        }
    }

    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "udp-reconnect", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        let mut open = Vec::new();
        // The peers of the first connect and of the 6 reconnects, which alternate between the two
        // servers.
        let peers = [REMOTE_UDP]
            .into_iter()
            .chain([REMOTE_OTHER_UDP, REMOTE_UDP].into_iter().cycle().take(6));
        for (index, peer) in peers.enumerate() {
            let Outgoing::Connect {
                protocol: Protocol::Udp,
                uid,
                remote,
            } = recv_tracking_closes(intproxy, &mut open).await
            else {
                panic!("expected a UDP connect request to {peer}");
            };
            assert_eq!(remote, peer.into());
            let connection = intproxy.answer_connect(Protocol::Udp, uid, peer).await;
            open.push(connection);

            // The first peer gets the `sendto` to the peer, and the send after the rejected
            // connect.
            let echoes = if index == 0 { 2 } else { 1 };
            for _ in 0..echoes {
                let Outgoing::Write {
                    protocol: Protocol::Udp,
                    connection_id,
                    bytes,
                } = recv_tracking_closes(intproxy, &mut open).await
                else {
                    panic!("expected a datagram to {peer}");
                };
                assert_eq!(connection_id, connection);
                intproxy
                    .send_outgoing_read(Protocol::Udp, connection, bytes)
                    .await;
            }
        }

        // The program keeps the socket open for a while after the reconnects.
        let current = *open.last().expect("the last reconnect opened a connection");
        while open.len() > 1 {
            match intproxy.recv_outgoing().await {
                Outgoing::Close {
                    protocol: Protocol::Udp,
                    connection_id,
                } => open.retain(|open| *open != connection_id),
                other => panic!("expected the closes of the previous peers, got {other:?}"),
            }
        }
        assert_eq!(
            open,
            [current],
            "only the current peer's connection should stay open"
        );

        intproxy.expect_close(Protocol::Udp, current).await;
    })
    .await
    .expect_code(0);
}

/// A TCP socket connected to the remote has no peer once `AF_UNSPEC` disconnects it, and can
/// connect again.
#[rstest]
#[tokio::test]
async fn tcp_disconnect(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "tcp-disconnect", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        for path in ["/first", "/second"] {
            let connection = intproxy.expect_connect(Protocol::Tcp, REMOTE_HTTP).await;
            assert_eq!(intproxy.answer_http_request(connection).await, path);
        }
    })
    .await
    .expect_code(0);
}

/// While the intproxy request of a UDP connect to the remote is slow, the program connects the same
/// socket to a local address. The socket must end up connected to the local peer, as it would
/// without the layer, where the remote connect completes first and the local connect then
/// replaces its peer.
#[rstest]
#[tokio::test]
async fn local_connect_during_a_remote_one(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let dir = RunDir::new();
    let (running, mut intproxy) =
        start(&dir, flavor, "local-connect-during-a-remote-one", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        let uid = intproxy
            .expect_connect_request(Protocol::Udp, REMOTE_UDP)
            .await;
        time::sleep(SLOW_ANSWER).await;
        intproxy
            .answer_connect(Protocol::Udp, uid, REMOTE_UDP)
            .await;
    })
    .await
    .expect_code(0);
}

/// A connect of a connected TCP stream to another remote address fails with `EISCONN` in the
/// kernel, as without the layer, rather than asking the remote for a connection, which would come
/// before the HTTP request that the script expects. A connect of a stream that the kernel is still
/// connecting to a local listener fails the same way, with `EALREADY`.
#[rstest]
#[tokio::test]
async fn tcp_connect_again(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start(&dir, flavor, "tcp-connect-again", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        let connection = intproxy.expect_connect(Protocol::Tcp, REMOTE_HTTP).await;
        assert_eq!(intproxy.answer_http_request(connection).await, "/again");
    })
    .await
    .expect_code(0);
}

/// A connect of a UDP socket to the remote address that it sent a datagram to takes over the
/// route of the datagram, with its intproxy connection, rather than asking the intproxy for
/// another one, which the remote would see as another source.
#[rstest]
#[tokio::test]
async fn udp_connect_takes_the_route_over(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let dir = RunDir::new();
    let (running, mut intproxy) =
        start(&dir, flavor, "udp-connect-takes-the-route-over", &[]).await;
    run(running, &mut intproxy, async |intproxy| {
        echo_on_one_connection(intproxy, 2).await;
    })
    .await
    .expect_code(0);
}

/// A skipped process that disconnects a UDP socket that it inherited, which is connected to the
/// remote, disconnects it for the program too: the supervisor forgets the faked peer.
#[tokio::test]
async fn disconnect_in_a_skipped_process() {
    let mut config = config();
    config.skip_processes = Some(VecOrSingle::Single("skipped-disconnecter".to_owned()));
    let dir = RunDir::new();
    let (running, mut intproxy) = start_with(
        &dir,
        Flavor::Glibc,
        "disconnect-in-a-skipped-process",
        &[],
        &config,
        |_| {},
    )
    .await;
    run(running, &mut intproxy, async |intproxy| {
        intproxy.expect_connect(Protocol::Udp, REMOTE_UDP).await;
    })
    .await
    .expect_code(0);
}

// ------------------------------------------------------------------------------------------------
// Closes
// ------------------------------------------------------------------------------------------------

/// Many threads or goroutines connect to the remote and close their sockets. The intproxy's
/// connection of each socket closes while the program still runs: the supervisor closes the UDP
/// ones once the program's socket is destroyed, and the intproxy sees the end of each TCP stream.
#[rstest]
#[tokio::test]
async fn connections_are_closed_with_their_sockets(
    #[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor,
) {
    const THREADS: usize = 8;
    const ITERATIONS: usize = 20;

    // An HTTP connection and a connected UDP socket for each iteration, and, except in the Go
    // program, the route of an unconnected socket.
    let per_iteration = if flavor == Flavor::Go { 2 } else { 3 };
    let expected = THREADS * ITERATIONS * per_iteration;
    let dir = RunDir::new();
    let (running, mut intproxy) = start(
        &dir,
        flavor,
        "many-connections",
        &[&THREADS.to_string(), &ITERATIONS.to_string()],
    )
    .await;
    run_then_kill(
        running,
        &mut intproxy,
        Duration::from_secs(20),
        async |intproxy| {
            let mut opened = 0;
            // The connections that haven't ended yet, with the start of each HTTP request.
            let mut open: HashMap<(Protocol, ConnectionId), Vec<u8>> = HashMap::new();
            while opened < expected || !open.is_empty() {
                match intproxy.recv_outgoing().await {
                    Outgoing::Connect {
                        protocol,
                        uid,
                        remote,
                    } => {
                        let connection = intproxy.answer_connect(protocol, uid, remote).await;
                        open.insert((protocol, connection), Vec::new());
                        opened += 1;
                    }
                    Outgoing::Write {
                        protocol,
                        connection_id,
                        bytes,
                    } if bytes.is_empty() => {
                        open.remove(&(protocol, connection_id));
                    }
                    Outgoing::Write {
                        protocol: Protocol::Udp,
                        connection_id,
                        bytes,
                    } => {
                        intproxy
                            .send_outgoing_read(Protocol::Udp, connection_id, bytes)
                            .await;
                    }
                    Outgoing::Write {
                        protocol: Protocol::Tcp,
                        connection_id,
                        bytes,
                    } => {
                        let request = open
                            .get_mut(&(Protocol::Tcp, connection_id))
                            .expect("data comes on an open connection");
                        request.extend_from_slice(&bytes);
                        if request.ends_with(b"\r\n\r\n") {
                            let request = std::mem::take(request);
                            intproxy
                                .respond_to_http_request(connection_id, &request)
                                .await;
                        }
                    }
                    Outgoing::Close {
                        protocol,
                        connection_id,
                    } => {
                        open.remove(&(protocol, connection_id));
                    }
                }
            }
        },
    )
    .await;
}

/// Without `sock_diag`, the supervisor closes the intproxy's connection of a UDP socket whose
/// first send to the remote failed, once the program has closed the socket. The `too-big` send
/// fails after the kernel has bound the socket, and the kernel never executes the `timed-out`
/// send, whose route comes only after the send's timeout has expired.
#[rstest]
#[case::too_big("too-big", Duration::ZERO)]
#[case::timed_out("timed-out", Duration::from_secs(2))]
#[tokio::test]
async fn connection_of_a_failed_send_is_closed_without_sock_diag(
    #[case] failure: &str,
    #[case] answer_after: Duration,
) {
    let dir = RunDir::new();
    let (running, mut intproxy) = start_with(
        &dir,
        Flavor::Glibc,
        "failed-send",
        &[failure],
        &config(),
        deny_sock_diag,
    )
    .await;
    // The script may run longer than the late answer of `timed-out` and two reads of the live
    // sockets from `/proc/net` after it, see the supervisor's `sockdiag`.
    run_then_kill(
        running,
        &mut intproxy,
        Duration::from_secs(17),
        async |intproxy| {
            let uid = intproxy
                .expect_connect_request(Protocol::Udp, REMOTE_UDP)
                .await;
            time::sleep(answer_after).await;
            let connection = intproxy
                .answer_connect(Protocol::Udp, uid, REMOTE_UDP)
                .await;
            intproxy.expect_close(Protocol::Udp, connection).await;
        },
    )
    .await;
}

/// With only `unix_streams` sending traffic through the remote, a UDP socket's datagrams to port
/// 53 go through the remote too, and the supervisor closes the intproxy's connection of such a
/// socket once the program has closed the socket.
#[tokio::test]
async fn connection_to_port_53_is_closed_with_only_unix_streams() {
    let remote_dns = SocketAddr::new(REMOTE_IP, 53);
    let mut config = config();
    config.feature.network.outgoing.tcp = false;
    config.feature.network.outgoing.udp = false;
    config.feature.network.outgoing.unix_streams =
        Some(VecOrSingle::Single("^/run/mirrord-test/".to_owned()));
    config.feature.network.dns.enabled = false;
    let dir = RunDir::new();
    let (running, mut intproxy) = start_with(
        &dir,
        Flavor::Glibc,
        "failed-send",
        &["--port", "53", "too-big"],
        &config,
        |_| {},
    )
    .await;
    run_then_kill(
        running,
        &mut intproxy,
        Duration::from_secs(10),
        async |intproxy| {
            let connection = intproxy.expect_connect(Protocol::Udp, remote_dns).await;
            intproxy.expect_close(Protocol::Udp, connection).await;
        },
    )
    .await;
}

/// With only `unix_streams` sending traffic through the remote, a UDP socket's datagrams to port
/// 53 of a real nameserver stay local, because the real nameservers are the machine's own DNS. The
/// test's `resolv.conf` names the remote's address as the real nameserver, so the datagram would
/// otherwise go through the remote, as in `connection_to_port_53_is_closed_with_only_unix_streams`.
#[tokio::test]
async fn datagram_to_a_real_nameserver_stays_local_with_only_unix_streams() {
    const RESOLV_CONF_ENV: &str = "MIRRORD_LAYER_LINUX_RESOLV_CONF";

    let resolv_conf = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(resolv_conf.path(), format!("nameserver {REMOTE_IP}\n")).unwrap();
    let mut config = config();
    config.feature.network.outgoing.tcp = false;
    config.feature.network.outgoing.udp = false;
    config.feature.network.outgoing.unix_streams =
        Some(VecOrSingle::Single("^/run/mirrord-test/".to_owned()));
    config.feature.network.dns.enabled = false;
    let dir = RunDir::new();
    let (running, mut intproxy) = start_with(
        &dir,
        Flavor::Glibc,
        "failed-send",
        &["--port", "53", "too-big"],
        &config,
        |command| {
            command.env(RESOLV_CONF_ENV, resolv_conf.path());
        },
    )
    .await;
    // A datagram that went through the remote would reach the intproxy as a connect request at
    // once, and its send would wait for the answer, so the program wouldn't print `CLOSED`.
    run_then_kill(
        running,
        &mut intproxy,
        Duration::from_secs(10),
        async |intproxy| {
            if let Ok(message) = time::timeout(Duration::from_secs(3), intproxy.try_recv()).await {
                panic!("the datagram to the real nameserver reached the intproxy: {message:?}");
            }
        },
    )
    .await;
}

/// The connects of a Unix stream to a path that `unix_streams` selects, with a length that the
/// kernel rejects, fail with `EINVAL` without reaching the remote, as without the layer: a request
/// would block the program's connect, because the script answers none.
#[rstest]
#[tokio::test]
async fn unix_connect_with_invalid_lengths(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let mut config = config();
    config.feature.network.outgoing.unix_streams =
        Some(VecOrSingle::Single("^/run/mirrord-test/".to_owned()));
    let dir = RunDir::new();
    let (running, mut intproxy) = start_with(
        &dir,
        flavor,
        "unix-connect-invalid-lengths",
        &["/run/mirrord-test/remote.sock"],
        &config,
        |_| {},
    )
    .await;
    run(running, &mut intproxy, async |_| {})
        .await
        .expect_code(0);
}
