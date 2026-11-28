#![cfg(target_os = "linux")]
//! Tests of the outgoing traffic through the remote, under both layers, with the programs of
//! `apps/outgoing-traffic`. Each test plays the remote peers through the intproxy: it answers the
//! connect requests to 192.0.2.1, serves HTTP on port 80, and echoes datagrams and other data.
//! The programs check what they receive, and fail otherwise.
//!
//! The tests of where the configuration sends a connection run an echo server of their own on
//! loopback: a connection that stays local reaches it, and one that goes to the remote reaches the
//! test's remote peer.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use mirrord_layer_tests::{intproxy::outgoing::Protocol, *};
use mirrord_protocol::outgoing::{SocketAddress, UnixAddr};
use rstest::rstest;
use tokio::{io, net::TcpListener};

/// The address of the remote peers that the tests play.
const REMOTE_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

/// The remote's HTTP server.
const REMOTE_HTTP: SocketAddr = SocketAddr::new(REMOTE_IP, 80);

/// The remote's UDP echo server.
const REMOTE_UDP: SocketAddr = SocketAddr::new(REMOTE_IP, 9191);

/// Starts the program `name` of `apps/outgoing-traffic`, in its `flavor` build, under `layer`,
/// with `args`, the environment variables `env`, and the file `config` of `configs`.
async fn start(
    layer: Layer,
    flavor: Flavor,
    name: &str,
    args: &[&str],
    env: Vec<(&str, &str)>,
    config: Option<&str>,
) -> (TestProcess, TestIntProxy) {
    let program = program("layer-tests/apps/outgoing-traffic", name, flavor);
    let args = args.iter().map(|arg| (*arg).to_owned()).collect();
    let config = config.map(|config| package_file(&format!("configs/{config}")));

    Application::DynamicApp(program.to_string_lossy().into_owned(), args)
        .start_process(layer, env, config.as_deref())
        .await
}

/// A TCP echo server on loopback, which counts the connections that it accepts.
struct LocalServer {
    address: SocketAddr,

    /// How many connections the server accepted.
    connections: Arc<AtomicUsize>,
}

impl LocalServer {
    /// Starts a server on `127.0.0.1:port`, or on a port that the kernel picks for 0.
    async fn start(port: u16) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::<AtomicUsize>::default();
        let counter = connections.clone();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let (mut reader, mut writer) = stream.split();
                    let _ = io::copy(&mut reader, &mut writer).await;
                });
            }
        });

        Self {
            address,
            connections,
        }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }
}

/// Waits for the program to succeed, while the intproxy answers the name resolutions that come
/// meanwhile, see [`TestIntProxy::answer_names`], and expects no other requests than the closes
/// of the connections. The `LD_PRELOAD` layer resolves the hostname of a filter again for each
/// connection that the filter checks.
async fn wait_answering_names(process: &mut TestProcess, intproxy: &mut TestIntProxy) {
    tokio::select! {
        () = process.wait_assert_success() => {}
        message = intproxy.recv_outgoing_skipping_closes() => {
            panic!("expected no more requests, got {message:?}")
        }
    }
}

/// Plays the remote's echo server at `remote` for one TCP connection of the program `connect`, and
/// sends its ping back.
async fn echo_one_connection(intproxy: &mut TestIntProxy, remote: SocketAddr) {
    let connection = intproxy.expect_connect(Protocol::Tcp, remote).await;
    intproxy.echo(Protocol::Tcp, connection).await;
}

/// The program makes two HTTP requests on a connection to the remote, and sees the connection's
/// remote addresses, which the layer fakes.
#[rstest]
#[case::preload(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn http(#[case] layer: Layer, #[case] flavor: Flavor) {
    let (mut process, mut intproxy) = start(layer, flavor, "http", &[], vec![], None).await;

    let connection = intproxy.expect_connect(Protocol::Tcp, REMOTE_HTTP).await;
    assert_eq!(intproxy.answer_http_request(connection).await, "/hello");
    assert_eq!(intproxy.answer_http_request(connection).await, "/again");

    process.wait_assert_success().await;
}

/// The program exchanges datagrams with the remote's echo server on a UDP socket connected to the
/// remote, and sees the remote's address as their source, which the layer fakes.
#[rstest]
#[case::preload(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn udp_connected(#[case] layer: Layer, #[case] flavor: Flavor) {
    let (mut process, mut intproxy) =
        start(layer, flavor, "udp-connected", &[], vec![], None).await;

    let connection = intproxy.expect_connect(Protocol::Udp, REMOTE_UDP).await;
    for _ in 0..3 {
        intproxy.echo(Protocol::Udp, connection).await;
    }

    process.wait_assert_success().await;
}

/// The program exchanges datagrams with the remote's echo server on an unconnected UDP socket, and
/// sees the server's address as their source, which the layer fakes.
///
/// The `LD_PRELOAD` layer sends only the unconnected datagrams to port 53 through the remote, for
/// the program's own DNS queries, and the others to their real destination. The seccomp layer
/// executes the sends itself and sends every unconnected datagram through the remote, so only the
/// seccomp layer runs the cases of another port.
#[rstest]
#[case::preload_dns_port(Layer::Preload, Flavor::Glibc, 53)]
#[case::seccomp_dns_port(Layer::Seccomp, Flavor::Glibc, 53)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc, 9191)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl, 9191)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go, 9191)]
#[tokio::test]
async fn udp_unconnected(#[case] layer: Layer, #[case] flavor: Flavor, #[case] port: u16) {
    let server = SocketAddr::new(REMOTE_IP, port);
    let (mut process, mut intproxy) = start(
        layer,
        flavor,
        "udp-unconnected",
        &[&server.to_string()],
        vec![],
        None,
    )
    .await;

    intproxy.echo_datagrams(server, 4).await;

    process.wait_assert_success().await;
}

/// A connection that the configuration keeps local reaches the test's local server: a connection
/// to loopback with `ignore_localhost`, and the connections of a process that `skip_processes`
/// names.
#[rstest]
#[case::ignore_localhost(vec![], Some("outgoing_ignore_localhost.json"))]
#[case::skipped_process(vec![("MIRRORD_SKIP_PROCESSES", "connect-glibc")], None)]
#[tokio::test]
async fn stays_local(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[case] env: Vec<(&str, &str)>,
    #[case] config: Option<&str>,
) {
    let server = LocalServer::start(0).await;
    let (mut process, _intproxy) = start(
        layer,
        Flavor::Glibc,
        "connect",
        &[&server.address.to_string()],
        env,
        config,
    )
    .await;

    process.wait_assert_success().await;
    assert_eq!(server.connections(), 1);
}

/// A `remote` filter sends what it matches to the remote, and keeps the rest local. A hostname in
/// it is resolved with the remote DNS.
///
/// The seccomp layer matches an IPv4 address with an IPv6 filter of its IPv4-mapped form, like
/// `[::ffff:c000:200]/120`, which is how the `LD_PRELOAD` layer matches the address of an IPv6
/// socket. The `LD_PRELOAD` layer matches an address only in the form that the program gives, so
/// only the seccomp layer runs that case.
#[rstest]
#[case::hostname_preload(Layer::Preload, "outgoing_filter_remote_hostname.json")]
#[case::hostname_seccomp(Layer::Seccomp, "outgoing_filter_remote_hostname.json")]
#[case::ipv4_mapped_subnet_seccomp(Layer::Seccomp, "outgoing_filter_remote_ipv4_mapped.json")]
#[tokio::test]
async fn remote_filter(#[case] layer: Layer, #[case] config: &str) {
    let server = LocalServer::start(0).await;
    let (mut process, mut intproxy) = start(
        layer,
        Flavor::Glibc,
        "connect",
        &[&REMOTE_HTTP.to_string(), &server.address.to_string()],
        vec![("MIRRORD_REMOTE_DNS", "true")],
        Some(config),
    )
    .await;
    intproxy.answer_names([("remote.test", REMOTE_IP)]);

    echo_one_connection(&mut intproxy, REMOTE_HTTP).await;

    wait_answering_names(&mut process, &mut intproxy).await;
    assert_eq!(server.connections(), 1);
}

/// A `local` filter keeps what it matches local, and sends the rest to the remote. A hostname in
/// it is resolved with the local resolver.
#[rstest]
#[case::port_preload(Layer::Preload, "outgoing_filter_local.json")]
#[case::port_seccomp(Layer::Seccomp, "outgoing_filter_local.json")]
#[case::hostname_preload(Layer::Preload, "outgoing_filter_local_hostname.json")]
#[case::hostname_seccomp(Layer::Seccomp, "outgoing_filter_local_hostname.json")]
#[tokio::test]
async fn local_filter(#[case] layer: Layer, #[case] config: &str) {
    /// The port of the filters.
    const LOCAL_PORT: u16 = 1111;

    let server = LocalServer::start(LOCAL_PORT).await;
    let (mut process, mut intproxy) = start(
        layer,
        Flavor::Glibc,
        "connect",
        &[&server.address.to_string(), &REMOTE_HTTP.to_string()],
        vec![],
        Some(config),
    )
    .await;

    echo_one_connection(&mut intproxy, REMOTE_HTTP).await;

    process.wait_assert_success().await;
    assert_eq!(server.connections(), 1);
}

/// With `tcp` off, the streams stay local, and the datagrams still go to the remote.
#[rstest]
#[case::preload(Layer::Preload)]
#[case::seccomp(Layer::Seccomp)]
#[tokio::test]
async fn tcp_off(#[case] layer: Layer) {
    let env = || vec![("MIRRORD_TCP_OUTGOING", "false")];
    let server = LocalServer::start(0).await;
    let (mut process, _intproxy) = start(
        layer,
        Flavor::Glibc,
        "connect",
        &[&server.address.to_string()],
        env(),
        None,
    )
    .await;
    process.wait_assert_success().await;
    assert_eq!(server.connections(), 1);

    let (mut process, mut intproxy) =
        start(layer, Flavor::Glibc, "udp-connected", &[], env(), None).await;
    let connection = intproxy.expect_connect(Protocol::Udp, REMOTE_UDP).await;
    for _ in 0..3 {
        intproxy.echo(Protocol::Udp, connection).await;
    }
    process.wait_assert_success().await;
}

/// The port of a debugger that the program's command line names stays local. The test uses the
/// JDWP agent of a program that runs as `java`.
#[rstest]
#[case::preload(Layer::Preload)]
#[case::seccomp(Layer::Seccomp)]
#[tokio::test]
async fn debugger_port_of_the_program(#[case] layer: Layer) {
    let server = LocalServer::start(0).await;
    let dir = tempfile::tempdir().unwrap();
    let java = dir.path().join("java");
    std::os::unix::fs::symlink(
        program(
            "layer-tests/apps/outgoing-traffic",
            "connect",
            Flavor::Glibc,
        ),
        &java,
    )
    .unwrap();
    let agent = format!(
        "-agentlib:jdwp=transport=dt_socket,server=y,address={}",
        server.address
    );
    let args = vec![server.address.to_string(), "--".to_owned(), agent];
    let (mut process, _intproxy) =
        Application::DynamicApp(java.to_string_lossy().into_owned(), args)
            .start_process(
                layer,
                vec![("MIRRORD_DETECT_DEBUGGER_PORT", "javaagent")],
                None,
            )
            .await;

    process.wait_assert_success().await;
    assert_eq!(server.connections(), 1);
}

/// With `feature.network.ipv6` off, the program's IPv6 sockets fail with `EAFNOSUPPORT`. A process
/// that `skip_processes` names is the exception. The program checks the outcome that its argument
/// names.
#[rstest]
#[case::preload(Layer::Preload, None, "refused")]
#[case::seccomp(Layer::Seccomp, None, "refused")]
#[case::skipped_process_preload(Layer::Preload, Some("ipv6-socket-glibc"), "allowed")]
#[case::skipped_process_seccomp(Layer::Seccomp, Some("ipv6-socket-glibc"), "allowed")]
#[tokio::test]
async fn ipv6_off(#[case] layer: Layer, #[case] skipped: Option<&str>, #[case] outcome: &str) {
    let mut env = vec![("MIRRORD_ENABLE_IPV6", "false")];
    env.extend(skipped.map(|name| ("MIRRORD_SKIP_PROCESSES", name)));
    let (mut process, _intproxy) =
        start(layer, Flavor::Glibc, "ipv6-socket", &[outcome], env, None).await;

    process.wait_assert_success().await;
}

/// A Unix stream to a path that `unix_streams` selects goes to the remote's socket at that path,
/// although nothing exists at the path on the machine.
#[rstest]
#[case::preload(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[tokio::test]
async fn unix_stream(#[case] layer: Layer, #[case] flavor: Flavor) {
    let path = PathBuf::from("/tmp/mirrord_test_uds_remote.sock");
    let (mut process, mut intproxy) = start(
        layer,
        flavor,
        "unix-stream",
        &[&path.to_string_lossy()],
        vec![],
        Some("unix_streams.json"),
    )
    .await;

    let remote = SocketAddress::Unix(UnixAddr::Pathname(path));
    let connection = intproxy.expect_connect(Protocol::Tcp, remote).await;
    intproxy.echo(Protocol::Tcp, connection).await;

    process.wait_assert_success().await;
}
