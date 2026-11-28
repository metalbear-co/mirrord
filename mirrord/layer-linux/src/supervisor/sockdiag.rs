//! Unprivileged processes can subscribe to the `SKNLGRP_INET{,6}_{TCP,UDP}_DESTROY` multicast
//! groups, and get live destroy events. The `idiag_inode` of a destroy event is already 0, so the
//! watcher identifies the sockets by their cookies (`SO_COOKIE`, the `idiag_cookie` of
//! `inet_diag_msg`).
//!
//! The timing of the events has these limits:
//!
//! - The kernel broadcasts the destroy events from a workqueue, so they arrive shortly after the
//!   socket is freed.
//! - A socket is freed only once its last reference is gone. A closed TCP socket is freed after
//!   the FIN exchange, when it turns into a `TIME_WAIT` mini socket, which isn't reported, so the
//!   event may come long after the `close` when the peer is slow or doesn't answer.

use std::{convert::Infallible, io};

use netlink_packet_core::{
    DecodeError, NLMSG_ALIGNTO, NetlinkBuffer, NetlinkHeader, NetlinkMessage, NetlinkPayload,
    Parseable,
};
use netlink_packet_sock_diag::{SockDiagMessage, inet::InetResponseHeader};
use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_SOCK_DIAG};
use nix::sys::socket::{
    setsockopt,
    sockopt::{RcvBuf, RcvBufForce},
};
use tokio::io::{Interest, unix::AsyncFd};

#[cfg(test)]
mod tests;

/// What the watcher learned about the sockets, see [`watch`].
#[derive(Debug)]
pub enum SockEvent {
    /// The socket with this cookie was destroyed.
    Destroyed(u64),
}

/// The receive buffer that the watcher asks for its events socket. The kernel caps it at
/// `net.core.rmem_max` for unprivileged processes.
const EVENTS_RCVBUF: usize = 16 * 1024 * 1024;

/// The size of the buffer that receives a netlink datagram. The datagrams of a dump have at most
/// 32 KiB, and those of the destroy events are much smaller.
const RECV_BUF: usize = 64 * 1024;

/// Opens the socket of the destroy events, for [`watch`]. The supervisor opens it before the
/// program runs, so that it gets the events of all the program's sockets.
pub fn open() -> io::Result<Socket> {
    open_events_socket(EVENTS_RCVBUF)
}

/// Registers `socket` with the runtime, for the readiness of `interest`.
fn register(socket: Socket, interest: Interest) -> io::Result<AsyncFd<Socket>> {
    // SAFETY: the `AsyncFd` owns the socket, so the descriptor stays open while it's registered.
    unsafe { AsyncFd::register_with_interest(socket, interest) }
        .map_err(|error| error.into_parts().1)
}

/// Opens a non-blocking netlink socket that is subscribed to the destroy groups, with a receive
/// buffer of `rcvbuf` bytes.
fn open_events_socket(rcvbuf: usize) -> io::Result<Socket> {
    /// `enum sknetlink_groups`, from `linux/sock_diag.h`, which the `sock_diag` crate doesn't
    /// name.
    const SKNLGRP_INET_TCP_DESTROY: u32 = 1;
    const SKNLGRP_INET_UDP_DESTROY: u32 = 2;
    const SKNLGRP_INET6_TCP_DESTROY: u32 = 3;
    const SKNLGRP_INET6_UDP_DESTROY: u32 = 4;

    /// The bit of a multicast group in `nl_groups`.
    const fn group_bit(group: u32) -> u32 {
        1 << (group - 1)
    }

    const DESTROY_GROUPS: u32 = group_bit(SKNLGRP_INET_TCP_DESTROY)
        | group_bit(SKNLGRP_INET_UDP_DESTROY)
        | group_bit(SKNLGRP_INET6_TCP_DESTROY)
        | group_bit(SKNLGRP_INET6_UDP_DESTROY);

    let mut socket = netlink_socket()?;
    // `SO_RCVBUFFORCE` ignores `rmem_max`, but requires `CAP_NET_ADMIN`.
    if setsockopt(&socket, RcvBufForce, &rcvbuf).is_err() {
        setsockopt(&socket, RcvBuf, &rcvbuf)?;
    }
    socket.bind(&SocketAddr::new(0, DESTROY_GROUPS))?;

    Ok(socket)
}

/// Watches the destruction of the sockets on `socket`, from [`open`], and calls `on_event` with
/// what it learns. Must run on the supervisor's runtime.
///
/// Returns only when a receive fails, also when events were lost because the socket overflowed
/// (`ENOBUFS`) or a datagram was truncated.
pub async fn watch(socket: Socket, mut on_event: impl FnMut(SockEvent)) -> io::Result<Infallible> {
    let rcvbuf = socket.get_rx_buf_sz()?;
    tracing::debug!(rcvbuf, "watching the destruction of sockets");
    let socket = register(socket, Interest::READABLE)?;
    let mut buf = Vec::with_capacity(RECV_BUF);

    loop {
        socket
            .async_io(Interest::READABLE, |socket| netlink_recv(socket, &mut buf))
            .await?;
        for message in messages(&buf) {
            match message.payload {
                Ok(NetlinkPayload::InnerMessage(SockDiagMessage::InetResponse(response))) => {
                    let cookie = cookie_of(&response.header);
                    tracing::trace!(
                        cookie,
                        family = response.header.family,
                        "a socket was destroyed"
                    );
                    on_event(SockEvent::Destroyed(cookie));
                }
                Ok(payload) => tracing::debug!(?payload, "unexpected sock_diag message"),
                Err(error) => tracing::warn!(%error, "malformed sock_diag destroy event"),
            }
        }
    }
}

/// The cookie of a socket that `sock_diag` reports, its `SO_COOKIE`. The kernel writes the cookie
/// as two `u32`s, the low half first.
fn cookie_of(header: &InetResponseHeader) -> u64 {
    let [l0, l1, l2, l3, h0, h1, h2, h3] = header.socket_id.cookie;
    u64::from(u32::from_ne_bytes([l0, l1, l2, l3]))
        | (u64::from(u32::from_ne_bytes([h0, h1, h2, h3])) << 32)
}

/// A netlink message of a datagram, see [`messages`].
struct Message {
    header: NetlinkHeader,

    /// The payload, or the error when it doesn't parse, such as a malformed `inet_diag_msg`.
    payload: Result<NetlinkPayload<SockDiagMessage>, DecodeError>,
}

/// Iterates over the netlink messages of a datagram. A message whose header is malformed ends the
/// iteration, because the header gives the start of the next message.
fn messages(mut buf: &[u8]) -> impl Iterator<Item = Message> {
    std::iter::from_fn(move || {
        if buf.is_empty() {
            return None;
        }

        let message = NetlinkBuffer::new_checked(&buf)
            .inspect_err(|error| tracing::warn!(%error, "malformed netlink message"))
            .ok()?;
        let header = NetlinkHeader::parse(&message).ok()?;
        let payload =
            NetlinkMessage::<SockDiagMessage>::parse(&message).map(|message| message.payload);
        buf = buf
            .get((header.length as usize).next_multiple_of(NLMSG_ALIGNTO.into())..)
            .unwrap_or_default();

        Some(Message { header, payload })
    })
}

/// Opens a non-blocking `sock_diag` socket, with `FD_CLOEXEC`.
fn netlink_socket() -> io::Result<Socket> {
    let socket = Socket::new(NETLINK_SOCK_DIAG)?;
    socket.set_non_blocking(true)?;

    Ok(socket)
}

/// Receives one datagram into `buf`, in place of its content. A datagram that is longer than the
/// capacity of `buf` is an [`io::ErrorKind::InvalidData`] error, because its end is lost.
fn netlink_recv(socket: &Socket, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.clear();
    // With `MSG_TRUNC`, the kernel returns the length of the whole datagram.
    let len = socket.recv(buf, libc::MSG_TRUNC)?;
    if len > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("truncated netlink datagram ({len} bytes)"),
        ));
    }

    Ok(())
}
