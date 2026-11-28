use itertools::Itertools;
use mirrord_config::{LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, config::ConfigContext};
use mirrord_layer_lib::debugger_ports::DebuggerPorts;

use super::*;

/// A resync tears down the states of the sockets that are missing from its dump, except the
/// ones that the dump may have missed while they are alive: the sockets that weren't bound
/// when it started, and the ones with work that is still running.
#[test]
fn resync_spares_the_sockets_that_a_dump_may_miss() {
    let (destroyed, never_bound, bound_late, routing, live) = (1, 2, 3, 4, 5);
    let mut sockets = Sockets::default();
    for cookie in [destroyed, never_bound, bound_late, routing, live] {
        sockets.entry(cookie, || None);
    }
    for cookie in [destroyed, routing, live] {
        sockets.mark_bound(cookie);
    }
    let remote = SocketAddr::from(([192, 0, 2, 1], 53));
    sockets
        .entry(routing, || None)
        .routing
        .insert(remote, watch::channel(None).1);

    sockets.dump_started();
    sockets.mark_bound(bound_late);
    let removed = sockets.resync(&HashSet::from([live])).count();

    assert_eq!(removed, 1);
    let kept = sockets.by_cookie.keys().copied().sorted().collect_vec();
    assert_eq!(kept, [never_bound, bound_late, routing, live]);
}

/// With the inodes from `/proc/net`, a resync tears down the states of the sockets whose
/// inodes it misses, and keeps the ones whose inodes the supervisor doesn't know.
#[test]
fn resync_by_inode() {
    let (destroyed, live, unknown) = (1, 2, 3);
    let mut sockets = Sockets::default();
    for (cookie, inode) in [(destroyed, Some(10)), (live, Some(20)), (unknown, None)] {
        sockets.entry(cookie, || inode);
        sockets.mark_bound(cookie);
    }

    sockets.dump_started();
    let removed = sockets
        .resync_inodes(&HashSet::from([20]))
        .map(|(cookie, _)| cookie)
        .collect_vec();

    assert_eq!(removed, [destroyed]);
    let kept = sockets.by_cookie.keys().copied().sorted().collect_vec();
    assert_eq!(kept, [live, unknown]);
}

/// A socket's state records the socket's inode when it's created, even while the supervisor
/// watches the sockets with `sock_diag`, so that a resync from `/proc/net`, which starts only
/// once that watch fails, tears the state down after the socket is closed.
#[test]
fn states_record_their_inodes() {
    let config = LayerConfig::resolve(&mut ConfigContext::default())
        .expect("the default configuration resolves");
    // SAFETY: nextest runs each test in a process of its own, and the test sets the variable
    // before it starts any thread.
    unsafe { std::env::set_var(MIRRORD_LAYER_INTPROXY_ADDR, "127.0.0.1:1") };
    let setup = LayerSetup::new(config, DebuggerPorts::from_env(), false)
        .expect("the configuration is valid");
    // A client of an intproxy that never answers, which the test doesn't use.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let intproxy = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (proxy, _connection) = ProxyClient::new(intproxy, Duration::from_secs(1));
    let (_wrapper, status) = crate::status::pair().unwrap();
    let net = Net::new(
        Box::leak(Box::new(setup)),
        proxy,
        Rc::new(status),
        None,
        None,
    );
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let socket = Socket {
        cookie: SockRef::from(&udp).cookie().unwrap(),
        fd: OwnedFd::from(udp),
        ty: Type::DGRAM,
        family: libc::AF_INET,
    };
    net.update(&socket, |_| ());
    net.mark_bound(socket.cookie);

    let mut sockets = net.sockets();
    sockets.dump_started();
    let removed = sockets.resync_inodes(&HashSet::new()).count();

    assert_eq!(
        removed, 1,
        "the state of a socket that /proc/net doesn't list stayed"
    );
}

/// A socket keeps at most [`MAX_ROUTES`] routes. A new route beyond that removes the oldest route
/// with its source, and returns the oldest route's intproxy connection for the caller to close.
#[test]
fn routes_are_bounded() {
    let fake = |index: usize| SocketAddr::from(([192, 0, 2, 1], 1000 + index as u16));
    let real = |index: usize| SocketAddr::from(([127, 0, 0, 1], 20000 + index as u16));
    let mut state = SocketState::default();
    for index in 0..MAX_ROUTES {
        let dropped = state.add_route(fake(index), real(index), Some(index as u128));
        assert_eq!(dropped, None);
    }

    let newest = MAX_ROUTES;
    let dropped = state.add_route(fake(newest), real(newest), Some(newest as u128));

    assert_eq!(dropped, Some(0));
    assert_eq!(state.routes.len(), MAX_ROUTES);
    assert_eq!(state.route_to(fake(0)), None);
    assert!(!state.sources.contains_key(&real(0)));
    assert!(!state.connections.contains(&0));
    assert_eq!(state.route_to(fake(newest)), Some(real(newest)));
}

/// An `AF_UNSPEC` disconnect that releases the socket's port drops the socket's routes, with their
/// sources and their intproxy connections, which the caller closes, because the intproxy replies
/// to the old port. A disconnect that keeps the port, which the program bound, keeps the routes.
#[test]
fn disconnects_that_release_the_port_drop_the_routes() {
    let fake = SocketAddr::from(([192, 0, 2, 1], 9191));
    let real = SocketAddr::from(([127, 0, 0, 1], 20000));
    let route = |state: &mut SocketState| {
        state.add_route(fake, real, Some(7));
    };

    let mut bound = SocketState::default();
    route(&mut bound);
    assert_eq!(bound.disconnected(false), Vec::<u128>::new());
    assert_eq!(bound.route_to(fake), Some(real));

    let mut unbound = SocketState::default();
    route(&mut unbound);
    assert_eq!(unbound.disconnected(true), [7]);
    assert_eq!(unbound.route_to(fake), None);
    assert!(unbound.sources.is_empty());
    assert!(unbound.connections.is_empty());
}

/// The route and the faked peer of a socket that sends to a magic nameserver and connects to it
/// share one local address, the DNS server's endpoint. A disconnect that keeps the routes keeps
/// the magic nameserver as the source of the datagrams from that address.
#[test]
fn disconnects_keep_the_source_of_a_route_that_the_peer_shared() {
    let magic = SocketAddr::from(([127, 53, 53, 53], 53));
    let endpoint = SocketAddr::from(([127, 0, 0, 1], 20053));
    let mut state = SocketState::default();
    state.add_route(magic, endpoint, None);
    state.peer = Some(Peer {
        remote: magic,
        real: Some(endpoint),
        local: None,
        connection: None,
        connect_unreported: false,
    });
    state.sources.insert(endpoint, magic);

    assert_eq!(state.disconnected(false), Vec::<u128>::new());
    assert_eq!(state.route_to(magic), Some(endpoint));
    assert_eq!(state.sources.get(&endpoint), Some(&magic));
}
