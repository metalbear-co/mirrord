#![cfg(target_os = "linux")]
#![warn(clippy::indexing_slicing)]
//! The remote name resolution, with the programs of `apps/dns` in each build that a layer runs:
//! glibc's `getaddrinfo`, which the `LD_PRELOAD` layer answers itself, and under the seccomp layer,
//! the resolvers of glibc, musl and Go, which query the DNS server of the supervisor through the
//! mocked `/etc/resolv.conf`.
//!
//! The tests answer the resolutions with [`TestIntProxy::answer_names`]. A name that stays local
//! goes to the machine's nameservers, which answer that the names of the reserved domain `.test`
//! don't exist.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use itertools::Itertools;
use rstest::rstest;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use mirrord_layer_tests::*;

/// A name that the tests' remote resolves to [`REMOTE_IP`].
const REMOTE_NAME: &str = "remote.test";

/// The address of [`REMOTE_NAME`], from TEST-NET-1.
const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// Starts the program `name` of `apps/dns` in `flavor` under `layer`, with `args`, the remote DNS
/// on, `env` and the configuration file `config` of `configs`.
async fn start(
    layer: Layer,
    flavor: Flavor,
    name: &str,
    args: &[&str],
    env: &[(&str, &str)],
    config: Option<&str>,
) -> (TestProcess, TestIntProxy) {
    let program = program("layer-tests/apps/dns", name, flavor);
    let application = Application::DynamicApp(
        program.to_string_lossy().into_owned(),
        args.iter().map(|arg| (*arg).to_owned()).collect(),
    );
    let config = config.map(|config| package_file(&format!("configs/{config}")));

    let env = [("MIRRORD_REMOTE_DNS", "true")]
        .into_iter()
        .chain(env.iter().copied())
        .collect();

    application
        .start_process(layer, env, config.as_deref())
        .await
}

/// The remote resolves the program's names, even with the outgoing traffic off, and the program
/// gets the remote's failure to resolve a name rather than a local answer. Under the seccomp layer,
/// the replies of the supervisor's DNS server come from the address of a nameserver of the mocked
/// `/etc/resolv.conf` even then, and musl checks that they do.
#[rstest]
#[case::preload_glibc(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn remote_names(
    #[case] layer: Layer,
    #[case] flavor: Flavor,
    #[values(true, false)] outgoing: bool,
) {
    let env: &[(&str, &str)] = if outgoing {
        &[]
    } else {
        &[
            ("MIRRORD_TCP_OUTGOING", "false"),
            ("MIRRORD_UDP_OUTGOING", "false"),
        ]
    };
    let remote = format!("{REMOTE_NAME}={REMOTE_IP}");
    let (mut test_process, mut intproxy) = start(
        layer,
        flavor,
        "resolve",
        &[&remote, "unknown.test=none"],
        env,
        None,
    )
    .await;

    intproxy.answer_names([(REMOTE_NAME, REMOTE_IP.into())]);
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    for name in [REMOTE_NAME, "unknown.test"] {
        assert!(
            intproxy
                .resolved_names()
                .iter()
                .any(|resolved| resolved == name),
            "the remote should resolve {name}, but it resolved {:?}",
            intproxy.resolved_names(),
        );
    }
}

/// A `local` filter of `feature.network.dns` keeps the names that it matches local, and sends the
/// others to the remote. A `remote` filter sends the names that it matches to the remote, and keeps
/// the others local.
#[rstest]
#[case::preload_glibc(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn dns_filters(
    #[case] layer: Layer,
    #[case] flavor: Flavor,
    #[values("dns_filter_local.json", "dns_filter_remote.json")] config: &str,
) {
    let remote = format!("{REMOTE_NAME}={REMOTE_IP}");
    let (mut test_process, mut intproxy) = start(
        layer,
        flavor,
        "resolve",
        &[&remote, "local.test=none"],
        &[],
        Some(config),
    )
    .await;

    // The remote knows `local.test` too, so that the program doesn't fail if the layer sends the
    // name to the remote, and the check of the resolved names below reports the mistake.
    intproxy.answer_names([
        (REMOTE_NAME, REMOTE_IP.into()),
        ("local.test", Ipv4Addr::new(203, 0, 113, 7).into()),
    ]);
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    assert!(
        !intproxy
            .resolved_names()
            .iter()
            .any(|name| name.starts_with("local.test")),
        "local.test should stay local, but the remote resolved {:?}",
        intproxy.resolved_names(),
    );
}

/// The program gets an IPv6 address that the remote resolved. Under the seccomp layer, the address
/// comes in an AAAA answer of the supervisor's DNS server.
///
/// The test keeps `/etc/hosts` local, because under the seccomp layer,
/// [`TestIntProxy::answer_names`] answers that the remote file is missing, and when the file is
/// missing, glibc's lookup of an IPv6 address fails with `ENOENT` instead of going on to the DNS.
#[rstest]
#[case::preload_glibc(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn ipv6_address(#[case] layer: Layer, #[case] flavor: Flavor) {
    let ip = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 5));
    let (mut test_process, mut intproxy) = start(
        layer,
        flavor,
        "addresses",
        &["inet6", "v6.test", &ip.to_string()],
        &[("MIRRORD_FILE_LOCAL_PATTERN", "^/etc/hosts$")],
        None,
    )
    .await;

    intproxy.answer_names([("v6.test", ip)]);
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
}

/// The program gets all the addresses of a name with more addresses than a UDP answer holds. Under
/// the seccomp layer, the resolvers get a truncated answer over UDP, and all the addresses when
/// they ask again over TCP. Go advertises a payload size of 1232 bytes with EDNS. glibc advertises
/// none, so its answers hold at most 512 bytes. musl before 1.2.4 ignores truncation, so the test
/// has no musl case.
///
/// The outgoing UDP traffic stays local, because Go sorts the addresses as RFC 6724 says: it
/// connects a UDP socket to each address, and these connects would otherwise go to the remote.
#[rstest]
#[case::preload_glibc(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn many_addresses(#[case] layer: Layer, #[case] flavor: Flavor) {
    let ips = (1..=100)
        .map(|index| IpAddr::V4(Ipv4Addr::new(10, 0, 0, index)))
        .collect_vec();
    let ip_args = ips.iter().map(IpAddr::to_string).collect_vec();
    let args = ["inet", "many.test"]
        .into_iter()
        .chain(ip_args.iter().map(String::as_str))
        .collect_vec();
    let (mut test_process, mut intproxy) = start(
        layer,
        flavor,
        "addresses",
        &args,
        &[("MIRRORD_UDP_OUTGOING", "false")],
        None,
    )
    .await;

    intproxy.answer_names(ips.iter().map(|ip| ("many.test", *ip)));
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
}

/// A connection to a name that the remote resolved goes through the remote. With an outgoing filter
/// on the name, the layer resolves the filter's name remotely too, so the filter matches.
#[rstest]
#[case::preload_glibc(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn connection_to_a_remote_name(
    #[case] layer: Layer,
    #[case] flavor: Flavor,
    #[values(None, Some("outgoing_filter_remote_name.json"))] config: Option<&str>,
) {
    let (mut test_process, mut intproxy) =
        start(layer, flavor, "connect", &[REMOTE_NAME, "80"], &[], config).await;

    intproxy.answer_names([(REMOTE_NAME, REMOTE_IP.into())]);
    assert_eq!(
        intproxy.echo_tcp_connection(0).await,
        SocketAddr::from((REMOTE_IP, 80))
    );
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
}

/// When the outgoing filter keeps local a connection to an address that the remote resolved from a
/// name, the connection goes to the address that the local resolver gives for the name. The remote
/// resolves `localhost` to an address from TEST-NET-2, which the filter keeps local, and the local
/// resolver resolves it to loopback, where the test's echo server listens.
///
/// The case runs only under the seccomp layer, because the `LD_PRELOAD` layer connects to the first
/// address that the local resolver gives, whatever its family, so the IPv4 socket of the program
/// fails to connect with `EAFNOSUPPORT` on a machine where `localhost` resolves to `::1` first.
#[rstest]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn local_connection_to_a_remote_name(#[case] layer: Layer, #[case] flavor: Flavor) {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = server.local_addr().unwrap().port().to_string();
    let (mut test_process, mut intproxy) = start(
        layer,
        flavor,
        "connect",
        &["localhost", &port],
        &[],
        Some("outgoing_filter_remote_subnet.json"),
    )
    .await;

    let echo = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.unwrap();
        let mut ping = [0; 4];
        stream.read_exact(&mut ping).await.unwrap();
        stream.write_all(&ping).await.unwrap();
    });
    let remote_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20));
    intproxy.answer_names([("localhost", remote_ip), ("localhost.", remote_ip)]);
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    echo.await.unwrap();
    assert!(
        intproxy
            .resolved_names()
            .iter()
            .any(|name| name.starts_with("localhost")),
        "the remote should resolve localhost, but it resolved {:?}",
        intproxy.resolved_names(),
    );
}
