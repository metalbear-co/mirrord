use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream, UdpSocket},
    os::fd::AsFd,
    time::{Duration, Instant},
};

use socket2::SockRef;
use tokio::sync::mpsc;

use super::*;

fn cookie_of(socket: &impl AsFd) -> u64 {
    SockRef::from(socket).cookie().unwrap()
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
/// connections, and unconnected sockets.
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
}
