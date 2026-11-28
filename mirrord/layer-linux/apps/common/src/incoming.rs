//! The listeners, the clients and the accepts that the programs of the incoming traffic tests
//! share, and the addresses of the remote connections that the tests send them.
//!
//! The tests play the agent and send remote connections, and the intproxy makes a local connection
//! to the program's listener for each of them. The layer gives these connections the remote
//! addresses that the test chose, by default [`REMOTE_PEER_IP`] and [`POD_IP`], and the program's
//! own connections keep their real addresses.

use std::{
    mem::{self, MaybeUninit},
    net::{Ipv4Addr, SocketAddr},
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    ptr,
    time::Duration,
};

use anyhow::Context;
use nix::{
    errno::Errno,
    sys::socket::{
        AddressFamily, MsgFlags, SockFlag, SockType, SockaddrLike, SockaddrStorage, bind, connect,
        recv, send, setsockopt, socket, sockopt::ReuseAddr,
    },
};

use crate::net::{Address, tcp_socket, wait_readable};

/// The peer of the remote connections that the tests send, which the programs check.
pub const REMOTE_PEER_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

/// The pod's address, the local address of the remote connections that the tests send.
pub const POD_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 42);

/// How long a program waits for a connection.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// The backlog of the listeners whose backlog doesn't matter to their program.
pub const BACKLOG: i32 = 16;

/// The `SO_RCVTIMEO` of the accepts that must time out, or fail before they would.
pub const RECEIVE_TIMEOUT: Duration = Duration::from_millis(500);

/// An address in the first page, which is never mapped, so the kernel fails to write to it with
/// `EFAULT`.
pub const UNMAPPED: *mut libc::sockaddr = ptr::without_provenance_mut(1);

/// The syscalls of an accept, because each libc makes one of `accept` and `accept4`.
pub const ACCEPT: [libc::c_long; 2] = [libc::SYS_accept, libc::SYS_accept4];

/// The local port of `socket`, if `getsockname` gives an IPv4 address.
pub fn local_port(socket: &impl AsFd) -> Option<u16> {
    Address::local(socket)
        .ok()?
        .ipv4()
        .map(|address| address.port())
}

/// Binds `socket` to `address`, and listens on it with `backlog`.
pub fn bind_and_listen(socket: &OwnedFd, address: SocketAddr, backlog: i32) -> nix::Result<()> {
    bind(socket.as_raw_fd(), &SockaddrStorage::from(address))?;
    listen(socket, backlog)
}

/// Listens on `socket` with `backlog`.
pub fn listen(socket: &impl AsFd, backlog: i32) -> nix::Result<()> {
    // nix's `Backlog` rejects a backlog above `SOMAXCONN`, which musl defines as 128, while the
    // kernel takes any backlog, and caps it at `net.core.somaxconn`.
    // SAFETY: `listen` takes no pointers.
    Errno::result(unsafe { libc::listen(socket.as_fd().as_raw_fd(), backlog) }).map(drop)
}

/// A TCP listener on 0.0.0.0:`port` with `SO_REUSEADDR`, whose port the layer subscribes.
pub fn tcp_listener(port: u16, backlog: i32) -> anyhow::Result<OwnedFd> {
    let listener = tcp_socket(AddressFamily::Inet)?;
    setsockopt(&listener, ReuseAddr, &true).context("setsockopt(SO_REUSEADDR)")?;
    bind_and_listen(&listener, (Ipv4Addr::UNSPECIFIED, port).into(), backlog)
        .with_context(|| format!("bind/listen 0.0.0.0:{port}"))?;

    Ok(listener)
}

/// Connects to `address`, and sends `token`. A signal handler may call it, because it doesn't
/// allocate.
pub fn connect_with_token(address: impl Into<SocketAddr>, token: &str) -> nix::Result<OwnedFd> {
    let address = SockaddrStorage::from(address.into());
    let family = address.family().ok_or(Errno::EAFNOSUPPORT)?;
    let client = socket(family, SockType::Stream, SockFlag::SOCK_CLOEXEC, None)?;
    connect(client.as_raw_fd(), &address)?;
    send(client.as_raw_fd(), token.as_bytes(), MsgFlags::empty())?;

    Ok(client)
}

/// Accepts a connection on `listener`, with `accept(listener, address, len)`. The programs call
/// libc's `accept` rather than `TcpListener::accept`, because the tests check the syscall that each
/// libc makes for it, and the addresses that the layer writes into its buffer.
///
/// # Safety
///
/// `address` and `len` must be what `accept(2)` may get: null pointers, an address that isn't
/// mapped, or a buffer of at least `*len` bytes.
pub unsafe fn accept_into(
    listener: &impl AsFd,
    address: *mut libc::sockaddr,
    len: *mut libc::socklen_t,
) -> nix::Result<OwnedFd> {
    // SAFETY: the caller passes pointers that the kernel either fills or rejects.
    let connection =
        Errno::result(unsafe { libc::accept(listener.as_fd().as_raw_fd(), address, len) })?;
    // SAFETY: `accept` returned a new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(connection) })
}

/// Accepts a connection on `listener` with an address buffer, and returns it with its peer.
pub fn accept(listener: &impl AsFd) -> nix::Result<(OwnedFd, Address)> {
    let mut address = MaybeUninit::<libc::sockaddr_storage>::zeroed();
    let mut len = mem::size_of_val(&address) as libc::socklen_t;
    // SAFETY: the buffer holds `len` bytes.
    let connection = unsafe { accept_into(listener, address.as_mut_ptr().cast(), &mut len) }?;
    // SAFETY: the kernel wrote `len` bytes of the address, and the rest is zeroed.
    let peer = unsafe { Address::from_raw(&address, len) };

    Ok((connection, peer))
}

/// Accepts a connection on `listener` without an address buffer, with `accept(listener, NULL,
/// NULL)`.
pub fn accept_without_address(listener: &impl AsFd) -> nix::Result<OwnedFd> {
    // SAFETY: the kernel writes no address.
    unsafe { accept_into(listener, ptr::null_mut(), ptr::null_mut()) }
}

/// A connection that [`accept_token`] accepted and closed.
pub struct Accepted {
    /// What the client sent, empty for a remote connection, which sends nothing.
    pub token: String,

    /// The peer that `accept` returned.
    pub peer: Address,
}

/// Accepts a connection on `listener`, reads its token, and closes it.
pub fn accept_token(listener: &impl AsFd) -> nix::Result<Accepted> {
    let (connection, peer) = accept(listener)?;
    let mut token = [0; 63];
    let len = if wait_readable(&connection, READY_TIMEOUT) {
        recv(connection.as_raw_fd(), &mut token, MsgFlags::empty()).unwrap_or(0)
    } else {
        0
    };
    let token = String::from_utf8_lossy(token.get(..len).unwrap_or_default()).into_owned();

    Ok(Accepted { token, peer })
}
