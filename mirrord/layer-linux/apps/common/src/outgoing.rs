//! The remote peers of the outgoing traffic, which the tests play through the intproxy, and the
//! checks of what the programs receive from them.
//!
//! The tests answer the connect requests to [`REMOTE_IP`]: TCP on [`REMOTE_HTTP_PORT`] with an
//! HTTP server, whose responses [`http_get`] checks, and UDP with an echo server, whose echoes
//! [`expect_datagram`] checks.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    os::fd::{AsFd, AsRawFd, OwnedFd},
};

use anyhow::Context;
use nix::sys::socket::{
    AddressFamily, MsgFlags, SockFlag, SockType, SockaddrIn, SockaddrStorage, connect, recvfrom,
    send, socket,
};

use crate::net::{Address, expect_address};

/// The address of the remote peers, from TEST-NET-1, so that traffic that a layer would leak to
/// the local network never reaches a real host.
pub const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// The port of the remote's HTTP server.
pub const REMOTE_HTTP_PORT: u16 = 80;

/// The port of the remote's UDP echo server.
pub const REMOTE_UDP_PORT: u16 = 9191;

/// The port of the remote's other UDP echo server, for a socket that talks to two remote
/// addresses.
pub const REMOTE_OTHER_UDP_PORT: u16 = 9192;

/// The remote's address with `port`.
pub fn remote(port: u16) -> SockaddrIn {
    SockaddrIn::from(SocketAddrV4::new(REMOTE_IP, port))
}

/// A new UDP socket.
pub fn udp_socket() -> anyhow::Result<OwnedFd> {
    socket(
        AddressFamily::Inet,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .context("socket")
}

/// A UDP socket connected to the remote's echo server.
pub fn connected_udp_socket() -> anyhow::Result<OwnedFd> {
    let socket = udp_socket()?;
    connect(socket.as_raw_fd(), &remote(REMOTE_UDP_PORT))
        .with_context(|| format!("connect({REMOTE_IP}:{REMOTE_UDP_PORT})"))?;

    Ok(socket)
}

/// Sends `payload` on the connected `socket` with `send`.
pub fn send_payload(socket: &impl AsFd, payload: &str) {
    let sent = send(
        socket.as_fd().as_raw_fd(),
        payload.as_bytes(),
        MsgFlags::empty(),
    )
    .unwrap_or_else(|error| panic!("send(\"{payload}\"): {error}"));
    assert_eq!(
        sent,
        payload.len(),
        "send(\"{payload}\") should send the whole payload"
    );
}

/// Checks that a receive, which `what` names, returned `expected`.
pub fn expect_payload(what: &str, received: nix::Result<&[u8]>, expected: &str) {
    let payload = received.unwrap_or_else(|error| panic!("{what}: {error}"));
    assert_eq!(
        String::from_utf8_lossy(payload),
        expected,
        "{what} should receive the payload"
    );
}

/// A received datagram.
pub struct Datagram {
    pub payload: Vec<u8>,

    /// The address that the receive wrote.
    pub source: Address,
}

impl Datagram {
    /// Receives a datagram on `socket` with `recvfrom`, with its source.
    pub fn receive_from(socket: &impl AsFd) -> nix::Result<Self> {
        let mut buffer = [0; 2048];
        let (len, source) = recvfrom::<SockaddrStorage>(socket.as_fd().as_raw_fd(), &mut buffer)?;

        Ok(Self {
            payload: buffer.get(..len).unwrap_or_default().to_vec(),
            source: Address(source),
        })
    }
}

/// Checks that a receive, which `what` names, returned exactly `payload`, from the remote's echo
/// server on `source_port`.
pub fn expect_datagram(
    what: &str,
    received: nix::Result<Datagram>,
    payload: &str,
    source_port: u16,
) {
    let datagram = received.unwrap_or_else(|error| panic!("{what}: {error}"));
    expect_payload(what, Ok(&datagram.payload), payload);
    expect_address(
        &format!("the {what} source"),
        Ok(datagram.source),
        REMOTE_IP,
        Some(source_port),
    );
}

/// Requests `GET <path>` on `stream`, and checks that the remote's response has the body that
/// names the request.
pub fn http_get(mut stream: &TcpStream, path: &str) {
    let request = format!("GET {path} HTTP/1.1\r\nHost: {REMOTE_IP}\r\nAccept: */*\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|error| panic!("send GET {path}: {error}"));

    // The remote sends nothing after the response, so the reader can't take the start of another
    // one.
    let mut response = BufReader::new(stream);
    let mut status = String::new();
    response
        .read_line(&mut status)
        .unwrap_or_else(|error| panic!("GET {path}: the status line: {error}"));
    assert!(
        status.starts_with("HTTP/1.1 200"),
        "GET {path}: the status should be 200, and the status line is {status:?}"
    );

    let mut content_length = None;
    loop {
        let mut header = String::new();
        response
            .read_line(&mut header)
            .unwrap_or_else(|error| panic!("GET {path}: the headers: {error}"));
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse::<usize>().ok();
        }
    }
    let content_length =
        content_length.unwrap_or_else(|| panic!("GET {path}: no valid Content-Length"));

    let mut body = vec![0; content_length];
    response
        .read_exact(&mut body)
        .unwrap_or_else(|error| panic!("GET {path}: the body: {error}"));
    assert_eq!(
        String::from_utf8_lossy(&body),
        format!("Hello from the remote! You requested GET {path}\n"),
        "GET {path}: the body should name the request"
    );
}
