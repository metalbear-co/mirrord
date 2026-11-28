//! The socket addresses that syscalls return and the checks of them, and the sockets, the socket
//! options and the waits that the programs of the network tests share.

use std::{
    fmt,
    mem::MaybeUninit,
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::{AsFd, AsRawFd, OwnedFd},
    time::Duration,
};

use anyhow::Context;
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        socket::{
            AddressFamily, SockFlag, SockType, SockaddrLike, SockaddrStorage, getpeername,
            getsockname, setsockopt, socket,
            sockopt::{ReceiveTimeout, SendTimeout},
        },
        time::{TimeVal, TimeValLike},
    },
};

/// The timeout of the blocking operations that should complete, which ends a broken test sooner
/// than the watchdog, see [`set_timeouts`].
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// A socket address that a syscall returned, which is `None` if its length can't hold one.
#[derive(Clone, Copy, Debug)]
pub struct Address(pub Option<SockaddrStorage>);

impl Address {
    /// The address in `storage`, of which a syscall wrote `len` bytes.
    ///
    /// # Safety
    ///
    /// The bytes of `storage` after the first `len` must be initialized too.
    pub unsafe fn from_raw(
        storage: &MaybeUninit<libc::sockaddr_storage>,
        len: libc::socklen_t,
    ) -> Self {
        // SAFETY: the caller initialized the storage.
        Self(unsafe { SockaddrStorage::from_raw(storage.as_ptr().cast(), Some(len)) })
    }

    /// The local address of `socket`, from `getsockname`.
    pub fn local(socket: &impl AsFd) -> nix::Result<Self> {
        getsockname(socket.as_fd().as_raw_fd()).map(|address| Self(Some(address)))
    }

    /// The peer of `socket`, from `getpeername`.
    pub fn peer(socket: &impl AsFd) -> nix::Result<Self> {
        getpeername(socket.as_fd().as_raw_fd()).map(|address| Self(Some(address)))
    }

    /// The address, if it's an IPv4 one.
    pub fn ipv4(&self) -> Option<SocketAddrV4> {
        let address = self.0.as_ref()?.as_sockaddr_in()?;
        Some(SocketAddrV4::new(address.ip(), address.port()))
    }

    /// Whether the address is the IPv4 address `ip`, with the port `port`, or any port for `None`.
    pub fn is(&self, ip: Ipv4Addr, port: Option<u16>) -> bool {
        self.ipv4().is_some_and(|address| {
            *address.ip() == ip && port.is_none_or(|port| address.port() == port)
        })
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(address) => address.fmt(f),
            None => f.write_str("<no address>"),
        }
    }
}

/// Checks that `address`, which `what` returned, is the IPv4 address `ip`, with the port `port`,
/// or any port for `None`.
pub fn expect_address(what: &str, address: nix::Result<Address>, ip: Ipv4Addr, port: Option<u16>) {
    let address = address.unwrap_or_else(|error| panic!("{what}: {error}"));
    let expected_port = port.map_or_else(|| "<any port>".to_owned(), |port| port.to_string());
    assert!(
        address.is(ip, port),
        "{what} should be {ip}:{expected_port}, and is {address}"
    );
}

/// A new TCP socket of `family`.
pub fn tcp_socket(family: AddressFamily) -> anyhow::Result<OwnedFd> {
    socket(family, SockType::Stream, SockFlag::SOCK_CLOEXEC, None).context("socket")
}

/// Gives `socket` an `SO_RCVTIMEO` of `timeout`, or none for a zero `timeout`.
pub fn set_receive_timeout(socket: &impl AsFd, timeout: Duration) -> nix::Result<()> {
    let timeout = TimeVal::microseconds(timeout.as_micros() as i64);
    setsockopt(socket, ReceiveTimeout, &timeout)
}

/// Gives `socket` an `SO_SNDTIMEO` of `timeout`, which on Linux also bounds a blocking connect.
pub fn set_send_timeout(socket: &impl AsFd, timeout: Duration) -> nix::Result<()> {
    let timeout = TimeVal::microseconds(timeout.as_micros() as i64);
    setsockopt(socket, SendTimeout, &timeout)
}

/// Bounds the blocking operations on `socket`, which should complete, with [`IO_TIMEOUT`].
pub fn set_timeouts(socket: &impl AsFd) {
    set_receive_timeout(socket, IO_TIMEOUT).expect("setsockopt(SO_RCVTIMEO)");
    set_send_timeout(socket, IO_TIMEOUT).expect("setsockopt(SO_SNDTIMEO)");
}

/// Makes `fd` non-blocking, or blocking again.
pub fn set_nonblocking(fd: &impl AsFd, nonblocking: bool) -> nix::Result<()> {
    let mut flags = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL)?);
    flags.set(OFlag::O_NONBLOCK, nonblocking);

    fcntl(fd, FcntlArg::F_SETFL(flags)).map(drop)
}

/// Waits until `fd` is readable, for at most `timeout`, and tells whether it is. A signal handler
/// may call it.
pub fn wait_readable(fd: &impl AsFd, timeout: Duration) -> bool {
    let timeout = PollTimeout::try_from(timeout).expect("the program's timeouts are seconds long");
    let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
    loop {
        match poll(&mut fds, timeout) {
            Err(Errno::EINTR) => {}
            Ok(ready) => {
                let [fd] = &fds;
                return ready == 1
                    && fd
                        .revents()
                        .is_some_and(|events| events.contains(PollFlags::POLLIN));
            }
            Err(_) => return false,
        }
    }
}
