//! Connects a TCP socket to the remote's HTTP server at 192.0.2.1:80, and then to 192.0.2.1:81.
//! The second connect must fail with `EISCONN` in the kernel, as without the layer, rather than
//! ask the remote for a connection, and the socket must keep its peer.
//!
//! Before that, it connects a non-blocking TCP socket to a local listener whose backlog is full,
//! so that the connect stays in progress, and then to 192.0.2.1:81. That connect must fail with
//! `EALREADY` in the kernel, as without the layer, rather than ask the remote for a connection.

use std::{
    net::{SocketAddrV4, TcpStream},
    os::fd::{AsRawFd, OwnedFd},
};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, expect_address, set_nonblocking, set_timeouts, tcp_socket},
    outgoing::{REMOTE_HTTP_PORT, REMOTE_IP, http_get, remote},
};
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, Backlog, SockaddrIn, bind, connect, getsockname, listen},
};

pub fn main() -> anyhow::Result<()> {
    /// A port of the remote that the second connect names.
    const OTHER_PORT: u16 = 81;

    let (_listener, _queued, connecting) = connecting_stream()?;
    let again = connect(connecting.as_raw_fd(), &remote(OTHER_PORT));
    assert_eq!(
        again,
        Err(Errno::EALREADY),
        "a connect of a connecting stream to another address should fail"
    );

    let stream = TcpStream::from(tcp_socket(AddressFamily::Inet)?);
    set_timeouts(&stream);
    connect(stream.as_raw_fd(), &remote(REMOTE_HTTP_PORT)).context("connect")?;

    let again = connect(stream.as_raw_fd(), &remote(OTHER_PORT));
    assert_eq!(
        again,
        Err(Errno::EISCONN),
        "a connect of the connected stream to another address should fail"
    );
    expect_address(
        "getpeername after the second connect",
        Address::peer(&stream),
        REMOTE_IP,
        Some(REMOTE_HTTP_PORT),
    );
    http_get(&stream, "/again");

    Ok(())
}

/// Starts a connect of a non-blocking TCP socket to a local listener whose backlog is full, so
/// that the kernel drops the socket's SYNs, and the connect stays in progress. Returns the
/// listener and the connection in its backlog, which must stay open while the connect is in
/// progress, and the connecting socket.
fn connecting_stream() -> anyhow::Result<(OwnedFd, TcpStream, OwnedFd)> {
    let listener = tcp_socket(AddressFamily::Inet)?;
    bind(listener.as_raw_fd(), &SockaddrIn::new(127, 0, 0, 1, 0)).context("bind")?;
    // The kernel takes one connection into a backlog of 0.
    listen(&listener, Backlog::new(0)?).context("listen")?;
    let address = getsockname::<SockaddrIn>(listener.as_raw_fd()).context("getsockname")?;
    let queued = TcpStream::connect(SocketAddrV4::from(address))
        .context("the connect that fills the backlog")?;

    let connecting = tcp_socket(AddressFamily::Inet)?;
    set_nonblocking(&connecting, true).context("fcntl(O_NONBLOCK)")?;
    assert_eq!(
        connect(connecting.as_raw_fd(), &address),
        Err(Errno::EINPROGRESS),
        "a connect to a full backlog should stay in progress"
    );

    Ok((listener, queued, connecting))
}
