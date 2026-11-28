use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream, UdpSocket},
    os::fd::AsFd,
    time::Instant,
};

use netlink_packet_core::NLM_F_MULTIPART;
use netlink_packet_sock_diag::inet::InetResponse;
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::stat::fstat,
};
use socket2::SockRef;
use tokio::sync::mpsc;

use super::*;

fn cookie_of(socket: &impl AsFd) -> u64 {
    SockRef::from(socket).cookie().unwrap()
}

/// Dumps the live sockets, again when the sockets of the tests that run meanwhile interrupt the
/// dump.
async fn dump() -> HashSet<u64> {
    tokio::time::timeout(Duration::from_secs(5), resync())
        .await
        .expect("sock_diag dump timed out")
        .unwrap()
        .expect("the sockets kept changing during the dumps")
}

/// An interrupted dump fails, because it may miss live sockets.
#[test]
fn interrupted_dump_fails() {
    let response = InetResponse {
        header: InetResponseHeader {
            family: AF_INET,
            state: 0,
            timer: None,
            socket_id: SocketId::new_v4(),
            recv_queue: 0,
            send_queue: 0,
            uid: 0,
            inode: 0,
        },
        nlas: Default::default(),
    };
    let buf = encode(
        SockDiagMessage::InetResponse(Box::new(response)),
        NLM_F_MULTIPART | NLM_F_DUMP_INTR,
        1,
    );

    let mut cookies = HashSet::new();
    let error = parse_dump(&buf, 1, &mut cookies).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

/// Waits for the `Destroyed` events of all `cookies`, and prints how long after `since` each one
/// arrived.
async fn wait_destroyed(
    sock_event_rx: &mut mpsc::UnboundedReceiver<SockEvent>,
    mut cookies: HashMap<u64, &'static str>,
    since: Instant,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !cookies.is_empty() {
        let event = tokio::time::timeout_at(deadline, sock_event_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("no destroy events for {cookies:?}"))
            .unwrap();
        if let SockEvent::Destroyed(cookie) = event
            && let Some(name) = cookies.remove(&cookie)
        {
            println!("{name} ({cookie}) destroyed after {:?}", since.elapsed());
        }
    }
}

/// The watcher reports the destruction of the TCP and UDP sockets, IPv4 and IPv6: listeners,
/// connections, and unconnected sockets. The client of a connection that only the client closes is
/// destroyed after the FIN exchange, and a dump doesn't report its mini socket as live.
#[tokio::test]
async fn reports_the_destroyed_sockets() {
    let (sock_event_tx, mut sock_event_rx) = mpsc::unbounded_channel();
    let socket = open_events_socket(EVENTS_RCVBUF).unwrap();
    tokio::spawn(async move {
        watch(socket, move |event| {
            let _ = sock_event_tx.send(event);
        })
        .await
        .unwrap()
    });

    // The sockets close at the end of the block.
    let (cookies, since) = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        client.write_all(b"hello").unwrap();
        let mut buf = [0; 5];
        server.read_exact(&mut buf).unwrap();
        let unconnected_tcp =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let udp6 = UdpSocket::bind("[::1]:0").ok();
        let listener6 = TcpListener::bind("[::1]:0").ok();

        let mut cookies = HashMap::from([
            (cookie_of(&listener), "tcp listener"),
            (cookie_of(&client), "tcp client"),
            (cookie_of(&server), "tcp server"),
            (cookie_of(&unconnected_tcp), "unconnected tcp"),
            (cookie_of(&udp), "udp"),
        ]);
        if let Some(udp6) = &udp6 {
            cookies.insert(cookie_of(udp6), "udp6");
        }
        if let Some(listener6) = &listener6 {
            cookies.insert(cookie_of(listener6), "tcp6 listener");
        }

        let since = Instant::now();
        // The client closes its side first, and the server closes its side once it reads the end
        // of the stream.
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(server.read(&mut buf).unwrap(), 0);
        (cookies, since)
    };
    wait_destroyed(&mut sock_event_rx, cookies, since).await;

    // In a connection that only the client closes, the server's socket stays alive, and the
    // client's socket is destroyed after the FIN exchange. The client's socket then becomes a
    // `FIN_WAIT2` mini socket, which has the same cookie, and which the dump must not report as
    // live. The client closes at the end of the block.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (server, client_cookie, since) = {
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (server, cookie_of(&client), Instant::now())
    };
    wait_destroyed(
        &mut sock_event_rx,
        HashMap::from([(client_cookie, "half-closed tcp client")]),
        since,
    )
    .await;
    let server_cookie = cookie_of(&server);
    let live = dump().await;
    assert!(live.contains(&server_cookie));
    assert!(!live.contains(&client_cookie));
}

fn inode_of(socket: &impl AsFd) -> u64 {
    fstat(socket.as_fd()).unwrap().st_ino
}

/// `/proc/net` lists the bound sockets, like a dump, and not the closed ones.
#[test]
fn proc_net_lists_live_sockets() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let udp6 = UdpSocket::bind("[::1]:0").ok();
    // The UDP socket closes at the end of the block.
    let closed = {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let live = live_inodes().unwrap();
        for socket in [inode_of(&listener), inode_of(&client), inode_of(&udp)] {
            assert!(live.contains(&socket));
        }
        if let Some(udp6) = &udp6 {
            assert!(live.contains(&inode_of(udp6)));
        }
        inode_of(&udp)
    };
    assert!(!live_inodes().unwrap().contains(&closed));
}

/// A dump reports the bound and the connected sockets, and neither the unbound nor the closed ones.
#[tokio::test]
async fn a_dump_reports_the_bound_sockets() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let udp6 = UdpSocket::bind("[::1]:0").ok();
    // The kernel doesn't hash an unbound socket, so a dump doesn't report it.
    let unbound_udp6 =
        socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None).unwrap();
    // The UDP socket closes at the end of the block.
    let closed = {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let live = dump().await;
        println!("{} live sockets", live.len());
        for socket in [cookie_of(&listener), cookie_of(&client), cookie_of(&udp)] {
            assert!(live.contains(&socket));
        }
        if let Some(udp6) = &udp6 {
            assert!(live.contains(&cookie_of(udp6)));
        }
        assert!(!live.contains(&cookie_of(&unbound_udp6)));
        cookie_of(&udp)
    };
    assert!(!dump().await.contains(&closed));
}

/// When the destroy events overflow the socket, the watcher dumps the live sockets, and reports
/// them after `DumpStarted`.
#[tokio::test]
async fn an_overflow_starts_a_resync() {
    // The socket gets the smallest receive buffer, and many events arrive before the watcher's
    // first read.
    let socket = open_events_socket(0).unwrap();
    for _ in 0..500 {
        // The socket closes at the end of the statement.
        UdpSocket::bind("127.0.0.1:0").unwrap();
    }
    let live_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    // The events are broadcast from a workqueue, so they may overflow the socket only after the
    // binds. The overflow sets `POLLERR`, which `poll` reports for any events.
    let mut fds = [PollFd::new(socket.as_fd(), PollFlags::empty())];
    let polled = poll(&mut fds, PollTimeout::from(5000u16)).unwrap();
    assert_eq!(polled, 1, "no overflow");
    assert!(fds[0].revents().unwrap().contains(PollFlags::POLLERR));

    let (sock_event_tx, mut sock_event_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        watch(socket, move |event| {
            let _ = sock_event_tx.send(event);
        })
        .await
        .unwrap()
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut destroyed = 0;
    let mut dump_started = false;
    loop {
        let event = tokio::time::timeout_at(deadline, sock_event_rx.recv())
            .await
            .expect("no resync")
            .unwrap();
        match event {
            SockEvent::Destroyed(_) => destroyed += 1,
            SockEvent::DumpStarted => dump_started = true,
            SockEvent::Resync(live) => {
                assert!(dump_started, "Resync must follow DumpStarted");
                println!(
                    "resync after {destroyed} destroy events, {} live",
                    live.len()
                );
                assert!(live.contains(&cookie_of(&live_udp)));
                break;
            }
            SockEvent::ResyncInodes(..) => panic!("the watcher reported inodes"),
        }
    }
}
