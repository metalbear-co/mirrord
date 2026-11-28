#![cfg(target_os = "linux")]
//! Tests of the incoming traffic under both layers, with the programs of `apps/incoming-traffic`:
//! the subscriptions of the program's listeners and the remote connections that reach them, and
//! the listeners that the configuration keeps local. The test plays the agent with the helpers of
//! `TestIntProxy` in `src/intproxy/incoming.rs`, and the programs check what they see.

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
