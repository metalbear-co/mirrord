#![cfg(target_os = "linux")]
//! Tests of the incoming traffic under both layers, with the programs of `apps/incoming-traffic`:
//! the subscriptions of the program's listeners and the remote connections that reach them, the
//! listeners that the configuration keeps local, and the program's connections to its own
//! listeners. The test plays the agent with the helpers of `TestIntProxy` in
//! `src/intproxy/incoming.rs`, and the programs check what they see.

use core::assert_matches;
use std::{
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
};

use mirrord_config::MIRRORD_LAYER_TARGET_CONTAINER_PORTS;
use mirrord_intproxy_protocol::PortSubscription;
use mirrord_layer_tests::{
    intproxy::{POD_IP, incoming::REMOTE_PEER},
    *,
};
use mirrord_protocol::tcp::{MirrorType, StealType};
use rstest::rstest;
use serde_json::{Value, json};
use tempfile::NamedTempFile;

/// A port that is free on every local address at the time of the call.
fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|listener| listener.local_addr())
        .expect("find a free port")
        .port()
}

/// The configuration of a test whose incoming configuration is `incoming`. The files stay local,
/// because the programs only use sockets.
fn config(incoming: Value) -> Value {
    json!({
        "feature": {
            "fs": "local",
            "network": {"incoming": incoming}
        }
    })
}

/// Starts the build `flavor` of the program `name` with `args` under `layer`, with `config` and
/// the environment variables `env`. Returns the configuration's file too, which must live as long
/// as the program.
async fn start(
    layer: Layer,
    name: &str,
    flavor: Flavor,
    args: &[&str],
    config: &Value,
    env: Vec<(&str, &str)>,
) -> (TestProcess, TestIntProxy, NamedTempFile) {
    let mut config_file = NamedTempFile::with_suffix(".json").unwrap();
    config_file
        .write_all(serde_json::to_string(config).unwrap().as_bytes())
        .unwrap();

    let program = program("layer-tests/apps/incoming-traffic", name, flavor);
    let application = Application::DynamicApp(
        program.to_string_lossy().into_owned(),
        args.iter().map(|arg| arg.to_string()).collect(),
    );
    let (process, intproxy) = application
        .start_process(layer, env, Some(config_file.path()))
        .await;

    (process, intproxy, config_file)
}

/// A remote connection, mirrored or stolen, reaches the program's listener. The program sees the
/// connection's remote addresses, which the layer fakes, and its listener's own address. Go's
/// listeners wait for connections with epoll, and use MPTCP when the kernel allows it.
#[rstest]
#[case::preload_glibc(Layer::Preload, Flavor::Glibc, &[])]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc, &[])]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl, &[])]
#[case::seccomp_go_ipv4(Layer::Seccomp, Flavor::Go, &["tcp4"])]
#[case::seccomp_go_dual_stack(Layer::Seccomp, Flavor::Go, &["tcp"])]
#[tokio::test]
async fn remote_connection(
    #[case] layer: Layer,
    #[case] flavor: Flavor,
    #[case] go_network: &[&str],
    #[values("mirror", "steal")] mode: &str,
) {
    let port = free_port();
    let port_arg = port.to_string();
    let args = [&[port_arg.as_str()], go_network].concat();
    let (mut process, mut intproxy, _config) = start(
        layer,
        "accept-remote-connection",
        flavor,
        &args,
        &config(json!({"mode": mode})),
        vec![],
    )
    .await;

    let subscription = intproxy.expect_subscription().await;
    let expected = if mode == "steal" {
        PortSubscription::Steal(StealType::All(port))
    } else {
        PortSubscription::Mirror(MirrorType::All(port))
    };
    assert_eq!(subscription, expected);
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
    process.wait_assert_success().await;
}

/// With an HTTP filter, the mirror mode subscribes the port with the filter.
#[rstest]
#[tokio::test]
async fn mirror_with_an_http_filter(#[values(Layer::Preload, Layer::Seccomp)] layer: Layer) {
    let port = free_port();
    let config = config(json!({
        "mode": "mirror",
        "http_filter": {"header_filter": "x-test: 1"}
    }));
    let (mut process, mut intproxy, _config) = start(
        layer,
        "accept-remote-connection",
        Flavor::Glibc,
        &[&port.to_string()],
        &config,
        vec![],
    )
    .await;

    let subscription = intproxy.expect_subscription().await;
    assert_matches!(
        subscription,
        PortSubscription::Mirror(MirrorType::FilteredHttp(subscribed, _)) if subscribed == port
    );
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
    process.wait_assert_success().await;
}

/// In an IPv6 cluster, the peer and the pod's address of a connection to an IPv4 listener become
/// `127.0.0.1`, because an IPv6 address doesn't fit in the `sockaddr_in` that the program expects.
///
/// The test runs only under the seccomp layer, because the `LD_PRELOAD` layer gives the program
/// the IPv6 addresses as they are, in a `sockaddr_in6`.
#[tokio::test]
async fn ipv6_remote_addresses_on_an_ipv4_listener() {
    const IPV6_PEER: SocketAddr = SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1)),
        41000,
    );
    const IPV6_POD: Ipv6Addr = Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0x42);

    let port = free_port();
    let (mut process, mut intproxy, _config) = start(
        Layer::Seccomp,
        "accept-remote-connection",
        Flavor::Glibc,
        &[&port.to_string(), "127.0.0.1", "127.0.0.1"],
        &config(json!({"mode": "mirror"})),
        vec![],
    )
    .await;

    let subscription = intproxy.expect_subscription().await;
    intproxy
        .send_remote_connection(&subscription, IPV6_PEER, IPV6_POD.into())
        .await;
    process.wait_assert_success().await;
}

/// When another process listens on the port that the program binds, the layer binds another port
/// without the program seeing it, and subscribes the requested port. The remote connections reach
/// the program's listener rather than the other process's.
#[rstest]
#[tokio::test]
async fn port_in_use(#[values(Layer::Preload, Layer::Seccomp)] layer: Layer) {
    let occupied = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    occupied.set_nonblocking(true).unwrap();
    let port = occupied.local_addr().unwrap().port();
    let (mut process, mut intproxy, _config) = start(
        layer,
        "accept-remote-connection",
        Flavor::Glibc,
        &[&port.to_string()],
        &config(json!({"mode": "mirror"})),
        vec![],
    )
    .await;

    let subscription = intproxy.expect_subscription().await;
    assert_eq!(
        subscription,
        PortSubscription::Mirror(MirrorType::All(port))
    );
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
    process.wait_assert_success().await;
    assert!(
        occupied.accept().is_err(),
        "the remote connection went to the other process's listener"
    );
}

/// When the target's container doesn't declare the subscribed port, the user gets a warning,
/// unless `port_mapping` maps the port to a declared one.
#[rstest]
#[tokio::test]
async fn port_not_in_target(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[values(false, true)] mapped: bool,
) {
    let port = free_port();
    let incoming = if mapped {
        json!({"mode": "mirror", "port_mapping": [[port, 8080]]})
    } else {
        json!({"mode": "mirror"})
    };
    let (mut process, mut intproxy, _config) = start(
        layer,
        "accept-remote-connection",
        Flavor::Glibc,
        &[&port.to_string()],
        &config(incoming),
        vec![(MIRRORD_LAYER_TARGET_CONTAINER_PORTS, "8080")],
    )
    .await;

    let subscription = intproxy.expect_subscription().await;
    intproxy
        .send_remote_connection(&subscription, REMOTE_PEER, POD_IP)
        .await;
    process.wait_assert_success().await;

    let warning = format!("mirrord: your application listens on port {port}");
    if mapped {
        process.assert_stderr_doesnt_contain(&warning).await;
    } else {
        process.assert_stderr_contains(&warning).await;
    }
}

/// A bind to the address of another listener of the program fails with `EADDRINUSE`, as it does
/// without the layer, and succeeds once the program has closed that listener. The layer subscribes
/// the new listener, so the program's connection to it doesn't go through the remote. The same
/// holds when another process listens on the requested port, so that the layer has bound the
/// program's listener to another port.
///
/// The test runs only under the seccomp layer. When the `LD_PRELOAD` layer fails a bind, it drops
/// its state of the socket, so the kernel binds the new listener without the layer, which gives it
/// no subscription, and the program's connection to it goes through the remote.
#[rstest]
#[tokio::test]
async fn bind_to_the_address_of_an_own_listener(#[values(false, true)] in_use: bool) {
    let occupied = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let port = if in_use {
        occupied.local_addr().unwrap().port()
    } else {
        free_port()
    };
    let config = config(json!({"mode": "mirror"}));
    let (mut process, mut intproxy, _config) = start(
        Layer::Seccomp,
        "bind-to-own-listener-address",
        Flavor::Glibc,
        &[&port.to_string()],
        &config,
        vec![],
    )
    .await;

    let status = intproxy.serve_subscriptions(process.wait()).await;
    assert!(status.success(), "the program failed: {status}");
}

/// The program's connection to its subscribed listener keeps its real peer, because the intproxy
/// knows the remote addresses only of the connections that it made.
#[rstest]
#[tokio::test]
async fn own_connection_keeps_its_peer(#[values(Layer::Preload, Layer::Seccomp)] layer: Layer) {
    let port = free_port();
    let (mut process, mut intproxy, _config) = start(
        layer,
        "accept-own-connection",
        Flavor::Glibc,
        &[&port.to_string()],
        &config(json!({"mode": "mirror"})),
        vec![],
    )
    .await;

    assert_eq!(
        intproxy.expect_subscription().await,
        PortSubscription::Mirror(MirrorType::All(port))
    );

    let status = intproxy.serve_subscriptions(process.wait()).await;
    assert!(status.success(), "the program failed: {status}");
}

/// The setting that keeps the listener local in [`stays_local`].
#[derive(Debug, Clone, Copy)]
enum Local {
    IgnoreLocalhost,
    DebuggerPort,
    SkippedProcess,
    ModeOff,
    Targetless,
}

/// A listener that the configuration keeps local gets no subscription, and the program's own
/// connection to it keeps its real peer. The tests `ignore_ports` and `filter_ports` cover the
/// listeners that `ignore_ports` keeps local, and those whose ports `ports` doesn't list.
///
/// The outgoing `ignore_localhost` is on. Without it, the layers would send the program's
/// connection to the local listener through the remote, as they do with any connection to loopback
/// that doesn't reach a subscribed listener.
#[rstest]
#[tokio::test]
async fn stays_local(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[values(
        Local::IgnoreLocalhost,
        Local::DebuggerPort,
        Local::SkippedProcess,
        Local::ModeOff,
        Local::Targetless
    )]
    local: Local,
) {
    /// The environment variable with the ports of a debugger, which `mirrord-layer-lib` reads.
    const IGNORE_DEBUGGER_PORTS_ENV: &str = "MIRRORD_IGNORE_DEBUGGER_PORTS";

    let port = free_port();
    let port_arg = port.to_string();
    let mut incoming = json!({"mode": "mirror"});
    let mut skip_processes = Value::Null;
    let mut env = Vec::new();
    // `ignore_localhost` and the ports of a debugger are only about loopback.
    let mut ip = "0.0.0.0";
    match local {
        Local::IgnoreLocalhost => {
            incoming = json!({"mode": "mirror", "ignore_localhost": true});
            ip = "127.0.0.1";
        }
        Local::DebuggerPort => {
            env.push((IGNORE_DEBUGGER_PORTS_ENV, port_arg.as_str()));
            ip = "127.0.0.1";
        }
        Local::SkippedProcess => skip_processes = json!("accept-own-connection-glibc"),
        Local::ModeOff => incoming = json!({"mode": "off"}),
        Local::Targetless => env.push(("MIRRORD_IMPERSONATED_TARGET", "targetless")),
    }
    let config = json!({
        "skip_processes": skip_processes,
        "feature": {
            "fs": "local",
            "network": {
                "incoming": incoming,
                "outgoing": {"ignore_localhost": true}
            }
        }
    });
    let (mut process, mut intproxy, _config) = start(
        layer,
        "accept-own-connection",
        Flavor::Glibc,
        &[&port_arg, "--ip", ip],
        &config,
        env,
    )
    .await;

    process.wait_assert_success().await;
    assert_eq!(intproxy.try_recv().await, None);
}

/// The other process's listener and the program's listeners of a case of
/// [`connection_to_an_own_listener`].
#[derive(Debug, Clone, Copy)]
enum OwnListener {
    /// A listener on 0.0.0.0, whose port is free.
    FreePort,

    /// A listener on 0.0.0.0, whose port another process listens on, so that the layer binds
    /// another port.
    PortInUse,

    /// A listener on `127.0.0.2`, whose port another process listens on at `127.0.0.1`. The
    /// connection to `127.0.0.1` goes to the program's listener.
    AnotherAddress,

    /// An IPv4 listener, whose port another process listens on, and an IPv6 listener with
    /// `IPV6_V6ONLY` on the same port. A connection to `127.0.0.1` goes to the IPv4 listener, and
    /// a connection to `::1` goes to the IPv6 listener.
    Families,
}

/// With the outgoing `ignore_localhost` off, a connection to loopback goes through the remote,
/// except for a connection to the port of a subscribed listener of the program, which goes to that
/// listener, and never to the other process that listens on the port.
#[rstest]
#[case::preload_free_port(Layer::Preload, OwnListener::FreePort)]
#[case::seccomp_free_port(Layer::Seccomp, OwnListener::FreePort)]
#[case::preload_port_in_use(Layer::Preload, OwnListener::PortInUse)]
#[case::seccomp_port_in_use(Layer::Seccomp, OwnListener::PortInUse)]
#[case::preload_another_address(Layer::Preload, OwnListener::AnotherAddress)]
#[case::seccomp_another_address(Layer::Seccomp, OwnListener::AnotherAddress)]
// The `LD_PRELOAD` layer picks a listener of the port without looking at its family, so it may
// connect `127.0.0.1` to the IPv6 listener, which doesn't take IPv4 connections.
#[case::seccomp_families(Layer::Seccomp, OwnListener::Families)]
#[tokio::test]
async fn connection_to_an_own_listener(#[case] layer: Layer, #[case] listeners: OwnListener) {
    let occupy = |ip: Ipv4Addr| {
        let occupied = TcpListener::bind((ip, 0)).unwrap();
        occupied.set_nonblocking(true).unwrap();
        let port = occupied.local_addr().unwrap().port();
        (Some(occupied), port)
    };
    let ((occupied, port), pairs) = match listeners {
        OwnListener::FreePort => ((None, free_port()), vec![]),
        OwnListener::PortInUse => (occupy(Ipv4Addr::UNSPECIFIED), vec![]),
        OwnListener::AnotherAddress => (occupy(Ipv4Addr::LOCALHOST), vec!["127.0.0.2,127.0.0.1"]),
        OwnListener::Families => {
            if TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_err() {
                println!("no IPv6 loopback, skipping the test");
                return;
            }
            (
                occupy(Ipv4Addr::UNSPECIFIED),
                vec!["0.0.0.0,127.0.0.1", "::,::1"],
            )
        }
    };
    let config = json!({
        "feature": {
            "fs": "local",
            "network": {
                "incoming": {"mode": "mirror"},
                "outgoing": {"ignore_localhost": false}
            }
        }
    });
    let port_arg = port.to_string();
    let args = [&[port_arg.as_str()], pairs.as_slice()].concat();
    let (mut process, mut intproxy, _config) = start(
        layer,
        "connect-to-own-listener",
        Flavor::Glibc,
        &args,
        &config,
        vec![],
    )
    .await;

    // A connection through the remote fails the test, see `serve_subscriptions`.
    let status = intproxy.serve_subscriptions(process.wait()).await;
    assert!(status.success(), "the program failed: {status}");
    if let Some(occupied) = occupied {
        assert!(
            occupied.accept().is_err(),
            "the connection went to the other process's listener"
        );
    }
}
