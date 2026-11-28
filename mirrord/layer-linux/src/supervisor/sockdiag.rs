//! The detection of the destroyed sockets with `sock_diag` (`NETLINK_SOCK_DIAG`), which tells the
//! supervisor when to tear down the state of a socket of the program, such as the intproxy's
//! outgoing connections of the socket, see [`super::net`].
//!
//! Unprivileged processes can subscribe to the `SKNLGRP_INET{,6}_{TCP,UDP}_DESTROY` multicast
//! groups, and get live destroy events. The `idiag_inode` of a destroy event is already 0, so the
//! watcher identifies the sockets by their cookies (`SO_COOKIE`, the `idiag_cookie` of
//! `inet_diag_msg`).
//!
//! When the netlink socket overflows (`ENOBUFS`), events may have been lost. The watcher then dumps
//! all the TCP and UDP sockets, IPv4 and IPv6, with `SOCK_DIAG_BY_FAMILY` requests, and reports
//! the cookies of the live ones with [`SockEvent::Resync`]. When the sockets change during a dump,
//! the kernel marks the dump with `NLM_F_DUMP_INTR`, because the dump may miss live sockets. The
//! watcher then dumps again.
//!
//! When the supervisor can't use `sock_diag`, for example because the environment doesn't allow
//! netlink sockets, it reads the live sockets from `/proc/net` every [`PROC_NET_INTERVAL`] instead
//! ([`live_inodes`]). The files list the same sockets as a dump, by their inodes, and the
//! supervisor reports them with [`SockEvent::ResyncInodes`]. The states of the destroyed sockets
//! then stay for up to that long.
//!
//! The timing of the events has these limits:
//!
//! - The kernel broadcasts the destroy events from a workqueue, so they arrive shortly after the
//!   socket is freed.
//! - A socket is freed only once its last reference is gone. A closed TCP socket is freed after
//!   the FIN exchange, when it turns into a `TIME_WAIT` mini socket, which isn't reported, so the
//!   event may come long after the `close` when the peer is slow or doesn't answer.
//! - A dump reports every socket of the network namespace, not only the program's.
//! - The destroy events only cover TCP and UDP, so the filter makes MPTCP sockets fail, see
//!   [`super::filter`].

use std::{collections::HashSet, convert::Infallible, io, time::Duration};

use netlink_packet_core::{
    DecodeError, NLM_F_DUMP, NLM_F_DUMP_INTR, NLM_F_REQUEST, NLMSG_ALIGNTO, NetlinkBuffer,
    NetlinkHeader, NetlinkMessage, NetlinkPayload, Parseable,
};
use netlink_packet_sock_diag::{
    AF_INET, AF_INET6, IPPROTO_TCP, IPPROTO_UDP, SockDiagMessage,
    inet::{ExtensionFlags, InetRequest, InetResponseHeader, SocketId, StateFlags, Timer},
};
use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_SOCK_DIAG};
use nix::sys::socket::{
    setsockopt,
    sockopt::{RcvBuf, RcvBufForce},
};
use procfs::{ProcError, ProcResult};
use tokio::io::{Interest, unix::AsyncFd};

#[cfg(test)]
mod tests;

/// What the watcher learned about the sockets, see [`watch`].
#[derive(Debug)]
pub enum SockEvent {
    /// The socket with this cookie was destroyed.
    Destroyed(u64),

    /// A dump of all the sockets starts, because events were lost, or a read of [`live_inodes`]
    /// starts. The event comes before the dump's first request or the read. The sockets that are
    /// bound after this event may be missing from the following [`SockEvent::Resync`] or
    /// [`SockEvent::ResyncInodes`], and so may the sockets that are never bound, which the kernel
    /// doesn't dump.
    DumpStarted,

    /// The dump is done, with the cookies of all the bound TCP and UDP sockets that were live when
    /// it started, and possibly of some that were bound since. When the sockets change during
    /// every dump of a resync, this event never comes.
    Resync(HashSet<u64>),

    /// Like [`SockEvent::Resync`], with the inodes of the live sockets, from [`live_inodes`], when
    /// `sock_diag` isn't available.
    ResyncInodes(HashSet<u64>),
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

/// Returns the cookies of all the live TCP and UDP sockets, IPv4 and IPv6, of the network
/// namespace.
///
/// The kernel dumps only the hashed sockets, so the sockets that are neither bound nor connected,
/// such as a new UDP socket before its first `sendto`, are missing. The `TIME_WAIT` mini sockets
/// are left out, because their full sockets were already destroyed. Fails with
/// [`io::ErrorKind::Interrupted`] when the sockets changed during the dump, see [`parse_dump`].
async fn dump_live_cookies() -> io::Result<HashSet<u64>> {
    /// The families and the protocols that a dump covers.
    const DUMP_TARGETS: [(u8, u8); 4] = [
        (AF_INET, IPPROTO_TCP),
        (AF_INET, IPPROTO_UDP),
        (AF_INET6, IPPROTO_TCP),
        (AF_INET6, IPPROTO_UDP),
    ];

    let socket = register(netlink_socket()?, Interest::READABLE | Interest::WRITABLE)?;
    let mut cookies = HashSet::new();
    let mut buf = Vec::with_capacity(RECV_BUF);

    for (seq, (family, protocol)) in (1..).zip(DUMP_TARGETS) {
        let request = InetRequest {
            family,
            protocol,
            extensions: ExtensionFlags::empty(),
            // Every state, including the ones that the crate doesn't name, such as
            // `TCP_BOUND_INACTIVE`, which a TCP socket that is only bound has.
            states: StateFlags::from_bits_retain(u32::MAX),
            socket_id: if family == AF_INET6 {
                SocketId::new_v6()
            } else {
                SocketId::new_v4()
            },
        };
        let request = encode(
            SockDiagMessage::InetRequest(request),
            NLM_F_REQUEST | NLM_F_DUMP,
            seq,
        );
        socket
            .async_io(Interest::WRITABLE, |socket| socket.send(&request, 0))
            .await?;

        loop {
            socket
                .async_io(Interest::READABLE, |socket| netlink_recv(socket, &mut buf))
                .await?;
            if parse_dump(&buf, seq, &mut cookies)? {
                break;
            }
        }
    }

    Ok(cookies)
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
/// what it learns. `on_event` handles each event before the watcher goes on, so that the state of
/// the sockets is up to date with [`SockEvent::DumpStarted`] when the dump starts. Must run on the
/// supervisor's runtime.
///
/// Returns only when a receive fails for a reason other than lost events, or when every attempt of
/// a resync's dump fails.
pub async fn watch(socket: Socket, mut on_event: impl FnMut(SockEvent)) -> io::Result<Infallible> {
    let rcvbuf = socket.get_rx_buf_sz()?;
    tracing::debug!(rcvbuf, "watching the destruction of sockets");
    let socket = register(socket, Interest::READABLE)?;
    let mut buf = Vec::with_capacity(RECV_BUF);

    loop {
        let result = socket
            .async_io(Interest::READABLE, |socket| netlink_recv(socket, &mut buf))
            .await;
        match result {
            Ok(()) => {}
            // Netlink messages were lost: the socket overflowed, or a datagram was truncated.
            Err(error)
                if error.raw_os_error() == Some(libc::ENOBUFS)
                    || error.kind() == io::ErrorKind::InvalidData =>
            {
                tracing::warn!(%error, "lost sock_diag events, resyncing");
                on_event(SockEvent::DumpStarted);
                match resync().await? {
                    Some(live) => {
                        tracing::debug!(live = live.len(), "the sock_diag resync is done");
                        on_event(SockEvent::Resync(live));
                    }
                    None => tracing::warn!(
                        "the sockets kept changing during the sock_diag dumps, skipping the \
                         resync: the states of the sockets destroyed meanwhile stay until the \
                         program exits"
                    ),
                }
                continue;
            }
            Err(error) => return Err(error),
        }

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

/// Dumps the live sockets, and tries again a few times when that fails, or when the sockets
/// changed during the dump. Returns [`None`] when they kept changing, because a resync must not
/// tear down the live sockets that an interrupted dump missed.
async fn resync() -> io::Result<Option<HashSet<u64>>> {
    /// How many times the watcher tries the dump of a resync when it fails.
    const DUMP_ATTEMPTS: usize = 3;

    /// How many times the watcher tries the dump of a resync when the sockets change during it.
    const INTERRUPTED_DUMP_ATTEMPTS: usize = 10;

    let mut failures = 0;
    let mut interruptions = 0;
    loop {
        match dump_live_cookies().await {
            Ok(live) => return Ok(Some(live)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                interruptions += 1;
                if interruptions == INTERRUPTED_DUMP_ATTEMPTS {
                    return Ok(None);
                }
                tracing::debug!(
                    interruptions,
                    "the sock_diag dump was interrupted, retrying"
                );
            }
            Err(error) => {
                failures += 1;
                if failures == DUMP_ATTEMPTS {
                    return Err(error);
                }
                tracing::warn!(%error, failures, "the sock_diag dump failed, retrying");
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How often the supervisor reads the live sockets from `/proc/net` when it can't watch them with
/// `sock_diag`, see [`live_inodes`].
pub const PROC_NET_INTERVAL: Duration = Duration::from_secs(5);

/// Returns the inodes of all the live TCP and UDP sockets, IPv4 and IPv6, of the network
/// namespace, from `/proc/net`, for when `sock_diag` isn't available, for example because the
/// environment doesn't allow netlink sockets. The files list the same sockets as a dump (see
/// [`dump_live_cookies`]), the hashed ones, but with their inodes rather than their cookies. A
/// file that doesn't exist, such as `tcp6` without IPv6, lists none.
///
/// Blocks while it reads the files.
pub fn live_inodes() -> ProcResult<HashSet<u64>> {
    /// The sockets that a file lists, or none when the file doesn't exist.
    fn listed<T>(entries: ProcResult<Vec<T>>) -> ProcResult<Vec<T>> {
        match entries {
            Err(ProcError::NotFound(_)) => Ok(Vec::new()),
            entries => entries,
        }
    }

    let mut inodes = HashSet::new();
    for entries in [procfs::net::tcp(), procfs::net::tcp6()] {
        inodes.extend(listed(entries)?.into_iter().map(|entry| entry.inode));
    }
    for entries in [procfs::net::udp(), procfs::net::udp6()] {
        inodes.extend(listed(entries)?.into_iter().map(|entry| entry.inode));
    }
    // The `TIME_WAIT` mini sockets have the inode 0, because their full sockets were already
    // destroyed.
    inodes.remove(&0);

    Ok(inodes)
}

/// Processes one datagram of the response to the dump request `seq`, and adds the cookies of the
/// full sockets that it reports to `cookies`. Returns whether the dump is done.
///
/// Fails with [`io::ErrorKind::Interrupted`] when the kernel marks the dump interrupted
/// (`NLM_F_DUMP_INTR`): the sockets changed during it, so it may miss live sockets. Fails with
/// [`io::ErrorKind::InvalidData`] when a message of the dump doesn't parse, because it may be the
/// one that ends the dump.
fn parse_dump(buf: &[u8], seq: u32, cookies: &mut HashSet<u64>) -> io::Result<bool> {
    for message in messages(buf) {
        if message.header.sequence_number != seq {
            continue;
        }
        if message.header.flags & NLM_F_DUMP_INTR != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "the sock_diag dump was interrupted",
            ));
        }

        let payload = message
            .payload
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        match payload {
            NetlinkPayload::InnerMessage(SockDiagMessage::InetResponse(response)) => {
                if is_full_socket(&response.header) {
                    cookies.insert(cookie_of(&response.header));
                }
            }
            NetlinkPayload::Done(done) if done.code < 0 => {
                return Err(io::Error::from_raw_os_error(-done.code));
            }
            NetlinkPayload::Done(..) => return Ok(true),
            // An error without a code is an acknowledgment.
            NetlinkPayload::Error(error) if error.code.is_some() => return Err(error.into()),
            _ => {}
        }
    }

    Ok(false)
}

/// The cookie of a socket that `sock_diag` reports, its `SO_COOKIE`. The kernel writes the cookie
/// as two `u32`s, the low half first.
fn cookie_of(header: &InetResponseHeader) -> u64 {
    let [l0, l1, l2, l3, h0, h1, h2, h3] = header.socket_id.cookie;
    u64::from(u32::from_ne_bytes([l0, l1, l2, l3]))
        | (u64::from(u32::from_ne_bytes([h0, h1, h2, h3])) << 32)
}

/// Whether a socket that a dump reports is a full socket, rather than a mini socket:
///
/// - the `TIME_WAIT` mini sockets, also in the `FIN_WAIT2` substate, carry the cookie of the
///   closed full socket, which was already destroyed and reported;
/// - the `NEW_SYN_RECV` request sockets belong to nobody yet.
fn is_full_socket(header: &InetResponseHeader) -> bool {
    /// `TCP_NEW_SYN_RECV`, from `include/net/tcp_states.h`, which the `sock_diag` crate doesn't
    /// name.
    const TCP_NEW_SYN_RECV: u8 = 12;

    header.timer != Some(Timer::TimeWait) && header.state != TCP_NEW_SYN_RECV
}

/// Encodes a `sock_diag` message with the netlink `flags` and the sequence number `seq`.
fn encode(message: SockDiagMessage, flags: u16, seq: u32) -> Vec<u8> {
    let mut header = NetlinkHeader::default();
    header.flags = flags;
    header.sequence_number = seq;
    let mut message = NetlinkMessage::new(header, message.into());
    message.finalize();

    let mut buf = vec![0; message.buffer_len()];
    message.serialize(&mut buf);

    buf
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
