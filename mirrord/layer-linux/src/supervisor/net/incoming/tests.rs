use std::net::SocketAddrV6;

use rstest::rstest;

use super::*;

/// A link-local IPv6 address keeps its scope id, even when `listen_ports` maps the requested port
/// to another port, because the kernel doesn't bind a link-local address without a scope id.
#[rstest]
#[case::requested_port(None, 8080)]
#[case::listen_port(Some(9090), 9090)]
fn bind_candidates_keep_the_scope_id(#[case] listen_port: Option<u16>, #[case] port: u16) {
    let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    let requested = SocketAddr::V6(SocketAddrV6::new(ip, 8080, 0, 2));

    let first = bind_candidates(requested, listen_port).next();

    assert_eq!(
        first,
        Some(SocketAddr::V6(SocketAddrV6::new(ip, port, 0, 2)))
    );
}
