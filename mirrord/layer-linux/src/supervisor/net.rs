//! The socket syscalls, for the outgoing traffic that `feature.network.outgoing` sends through the
//! remote.
//!
//! When the supervisor can't take a socket that is about to talk to the remote, for example
//! because the supervisor is out of descriptors, or because the process isn't dumpable, the
//! syscall fails, so that traffic meant for the remote never goes to the local network. When no
//! traffic depends on the socket, as for a receive or an address query, the syscall continues in
//! the kernel, and only the faked addresses are lost.
//!
//! # Waiting
//!
//! An emulated call waits like the native one ([`Wait`], [`Wait::run`]): for readiness, for an
//! intproxy request, or for a connection. Signals, stops and debuggers reach the thread meanwhile
//! (see [`super::wait`]), and the call ends as the native call does:
//!
//! | wait | blocking | with `SO_RCVTIMEO` / `SO_SNDTIMEO` | non-blocking |
//! |---|---|---|---|

use std::{
    io, mem,
    net::SocketAddr,
    os::fd::{AsFd, OwnedFd, RawFd},
    time::Duration,
};

use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
};
use socket2::{SockAddr, SockRef, Type};
use tokio::{io::Interest, time::Instant};

use super::{
    Call,
    wait::{Interrupted, wait_ready},
};
use crate::supervisor::{CallError, CallResult};
use crate::sys;

/// The supervisor's copy of a socket of the program.
struct Socket {
    fd: OwnedFd,
    cookie: u64,
    ty: Type,
    family: libc::c_int,
}

impl Socket {
    fn sock(&self) -> SockRef<'_> {
        SockRef::from(&self.fd)
    }

    fn is_nonblocking(&self) -> bool {
        self.sock().nonblocking().unwrap_or(false)
    }

    /// The address that the socket is bound to.
    fn local_addr(&self) -> io::Result<SocketAddr> {
        ip_addr(&self.sock().local_addr()?)
    }

    /// Whether the kernel takes an address of the family of `address` on this socket: an IPv6
    /// stream socket doesn't take a `sockaddr_in`, and an IPv6 datagram socket does, for its
    /// IPv4-mapped traffic.
    fn accepts(&self, address: &RawSockaddr) -> bool {
        self.family == address.family || (self.family == libc::AF_INET6 && self.ty == Type::DGRAM)
    }

    /// How a receive with `flags` waits, from `MSG_DONTWAIT`, `O_NONBLOCK` and `SO_RCVTIMEO`.
    fn recv_wait(&self, flags: i32) -> Wait {
        Wait::new(
            flags & libc::MSG_DONTWAIT != 0 || self.is_nonblocking(),
            || self.sock().read_timeout(),
        )
    }

    /// How a send with `flags` waits, from `MSG_DONTWAIT`, `O_NONBLOCK` and `SO_SNDTIMEO`.
    fn send_wait(&self, flags: i32) -> Wait {
        Wait::new(
            flags & libc::MSG_DONTWAIT != 0 || self.is_nonblocking(),
            || self.sock().write_timeout(),
        )
    }

    /// Connects the socket to `to` without blocking, even when the program's socket blocks. A
    /// datagram connect never blocks.
    ///
    /// Linux has no flag for a single non-blocking connect, so this sets `O_NONBLOCK` on the
    /// blocking stream's open file description for the duration of the connect. The program
    /// shares that open file description, so a thread of the program that changes the socket's
    /// flags during the connect may lose its change, and a thread that uses the socket during the
    /// connect doesn't wait. Programs rarely use a socket in one thread while another thread
    /// connects it.
    fn connect_nonblocking(&self, to: &SockAddr) -> io::Result<()> {
        let sock = self.sock();
        if self.ty != Type::STREAM {
            return sock.connect(to);
        }

        let flags = OFlag::from_bits_retain(fcntl(&self.fd, FcntlArg::F_GETFL)?);
        if flags.contains(OFlag::O_NONBLOCK) {
            return sock.connect(to);
        }

        fcntl(&self.fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        let result = sock.connect(to);
        if let Err(error) = fcntl(&self.fd, FcntlArg::F_SETFL(flags)) {
            tracing::warn!(%error, "failed to restore the flags of the program's socket");
        }

        result
    }

    /// Connects the socket to `to` like a native `connect` that waits like `wait`, without
    /// blocking the runtime's thread (see [`Self::connect_nonblocking`]). A blocking call waits
    /// until the socket is writable, and connects again for the result.
    ///
    /// An interrupted wait leaves the socket connecting, and the restarted call waits for the
    /// connect again, or gets the result, as with a native `connect`. A blocking connect on a
    /// thread of its own would get the same results, but the thread would stay blocked for minutes
    /// when the host doesn't answer.
    ///
    /// `started` runs once the kernel has connected the socket, or has started to connect it.
    async fn connect_waiting(
        &self,
        call: &Call,
        to: &SockAddr,
        wait: Wait,
        mut started: impl FnMut(),
    ) -> CallResult<()> {
        loop {
            let error = match self.connect_nonblocking(to) {
                Ok(()) => {
                    started();
                    return Ok(());
                }
                Err(error) => error,
            };
            if error.raw_os_error() == Some(libc::EINPROGRESS) {
                started();
            }

            let connecting = matches!(
                error.raw_os_error(),
                Some(libc::EINPROGRESS | libc::EALREADY)
            );
            if !connecting || !wait.is_blocking() {
                return Err(error.into());
            }

            let writable = wait_ready(self.fd.as_fd(), Interest::WRITABLE);
            wait.run(call, libc::EINPROGRESS, writable).await??;
        }
    }
}

/// How an emulated socket call waits, like the native call (see the module's docs).
#[derive(Debug, Clone, Copy)]
enum Wait {
    /// A blocking call. When the thread wants attention, the call fails with `-ERESTARTSYS`, or
    /// with `EINTR` when the socket has a timeout (`SO_RCVTIMEO` or `SO_SNDTIMEO`), because the
    /// kernel doesn't restart such calls.
    Blocking {
        /// The time at which the socket's timeout expires, [`None`] for a socket without a timeout.
        deadline: Option<Instant>,
    },

    /// A call that wouldn't wait in the kernel, or no longer would. It waits only for the
    /// supervisor's own work, such as an intproxy request. The kernel always restarts it
    /// (`-ERESTARTNOINTR`), and it never expires.
    Restart,
}

impl Wait {
    /// The wait of a call that blocks unless it's `nonblocking`, with the socket's timeout from
    /// `timeout`, which only a blocking call reads.
    fn new(nonblocking: bool, timeout: impl FnOnce() -> io::Result<Option<Duration>>) -> Self {
        if nonblocking {
            return Self::Restart;
        }

        let deadline = timeout()
            .ok()
            .flatten()
            .map(|timeout| Instant::now() + timeout);

        Self::Blocking { deadline }
    }

    fn is_blocking(self) -> bool {
        matches!(self, Self::Blocking { .. })
    }

    /// The errno that the call fails with when the thread wants attention.
    fn interrupted(self) -> i32 {
        match self {
            Self::Blocking { deadline: None } => sys::ERESTARTSYS,
            Self::Blocking { deadline: Some(..) } => libc::EINTR,
            Self::Restart => sys::ERESTARTNOINTR,
        }
    }

    /// Runs `wait`, a wait of an emulated socket call (see [`Call::until_interrupted`]).
    ///
    /// Fails with `expired` once the socket's timeout expires, with [`Self::interrupted`] when the
    /// thread wants attention, and with [`CallError::Gone`] when the thread is gone. The caller
    /// must reply right away when the thread wants attention. `wait` must not have done anything
    /// for the syscall when it's dropped.
    async fn run<F: Future>(self, call: &Call, expired: i32, wait: F) -> CallResult<F::Output> {
        let deadline = match self {
            Self::Blocking { deadline } => deadline,
            Self::Restart => None,
        };
        let timed = async {
            match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, wait).await.ok(),
                None => Some(wait.await),
            }
        };

        match call.until_interrupted(timed).await {
            Ok(Some(output)) => Ok(output),
            Ok(None) => Err(io::Error::from_raw_os_error(expired).into()),
            Err(Interrupted::Attention) => {
                Err(io::Error::from_raw_os_error(self.interrupted()).into())
            }
            Err(Interrupted::Gone) => Err(CallError::Gone),
        }
    }
}

/// A socket address in the program's memory.
#[derive(Debug, Clone, Copy)]
struct RawSockaddr {
    family: libc::c_int,
    addr: SocketAddr,
}

impl RawSockaddr {
    /// Parses the bytes of a socket address. [`None`] for an address that isn't an IP one.
    fn parse(raw: &[u8]) -> Option<Self> {
        let addr = sys::parse_sockaddr(raw)?;
        let family = raw
            .first_chunk()
            .map(|bytes| libc::sa_family_t::from_ne_bytes(*bytes))?;

        Some(Self {
            family: libc::c_int::from(family),
            addr,
        })
    }
}

/// An IP socket address that the kernel returned, unmapped like the addresses that
/// [`sys::parse_sockaddr`] reads from the program.
fn ip_addr(addr: &SockAddr) -> io::Result<SocketAddr> {
    addr.as_socket()
        .map(sys::unmap)
        .ok_or_else(|| io::Error::from(Errno::EAFNOSUPPORT))
}

/// Whether the kernel fails a `connect` of the stream socket `sock` because the socket is
/// connected or listening. The supervisor leaves such a connect to the kernel, so that nothing
/// reaches the remote. The `LD_PRELOAD` layer does the same, from the states that it keeps for its
/// sockets.
fn is_connected_or_listening(sock: &SockRef<'_>) -> io::Result<bool> {
    match sock.peer_addr() {
        Ok(..) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::ENOTCONN) => sock.is_listener(),
        Err(error) => Err(error),
    }
}

/// The reads of the program's sockets and socket addresses.
impl Call {
    /// Takes a copy of the program's socket from the first argument, see [`Call::take_fd`].
    ///
    /// Returns [`None`] when the descriptor isn't open, isn't an IP socket, or isn't of the type
    /// `ty` when `ty` is given, because the kernel then executes the syscall. Returns an error when
    /// the supervisor couldn't tell, for example because it's out of descriptors. The type is
    /// checked first, so that a socket of another type costs no further `getsockopt`s.
    fn take_socket(&self, ty: Option<Type>) -> CallResult<Option<Socket>> {
        let fd = match self.take_fd(self.arg(0) as RawFd) {
            Ok(fd) => fd,
            Err(error) if error.raw_os_error() == Some(libc::EBADF) => return Ok(None),
            Err(error) => return Err(error),
        };

        let sock = SockRef::from(&fd);
        let socket_ty = match sock.r#type() {
            Ok(socket_ty) => socket_ty,
            Err(error) if error.raw_os_error() == Some(libc::ENOTSOCK) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if ty.is_some_and(|ty| ty != socket_ty) {
            return Ok(None);
        }
        let family = libc::c_int::from(sock.domain()?);
        if family != libc::AF_INET && family != libc::AF_INET6 {
            return Ok(None);
        }

        let cookie = sock.cookie()?;

        Ok(Some(Socket {
            fd,
            cookie,
            ty: socket_ty,
            family,
        }))
    }

    /// Like [`Self::take_socket`], but for the syscalls that may continue in the kernel when the
    /// supervisor can't take the socket, because no traffic depends on them.
    fn take_socket_or_continue(&self, ty: Option<Type>) -> Option<Socket> {
        self.take_socket(ty)
            .inspect_err(|error| {
                if !matches!(error, CallError::Gone) {
                    tracing::warn!(
                        %error,
                        tid = self.notif.tid,
                        nr = self.notif.nr,
                        "failed to take the program's socket"
                    );
                }
            })
            .ok()
            .flatten()
    }

    /// Reads a socket address of `len` bytes at `addr` from the program's memory. [`None`] for a
    /// NULL address, and for an address that isn't an IP one.
    ///
    /// The caller checks the validity, for example by taking the socket afterwards, see
    /// [`Call::take_fd`].
    fn read_sockaddr(&self, addr: u64, len: u64) -> CallResult<Option<RawSockaddr>> {
        if addr == 0 {
            return Ok(None);
        }

        let mut storage = [0u8; mem::size_of::<libc::sockaddr_storage>()];
        let raw = storage
            .get_mut(..(len as usize).min(mem::size_of::<libc::sockaddr_storage>()))
            .unwrap_or_default();
        self.mem.read_into(addr, raw)?;

        Ok(RawSockaddr::parse(raw))
    }

    /// Reads the socket address of a `connect` from the program's memory, as the kernel's
    /// `move_addr_to_kernel` reads it. This runs for every trapped `connect`, so the handlers of
    /// the connect share this one read.
    ///
    /// The caller checks the validity, for example by taking the socket afterwards, see
    /// [`Call::take_fd`].
    fn read_connect_address(&self) -> CallResult<ConnectAddress> {
        let mut storage = [0u8; mem::size_of::<libc::sockaddr_storage>()];
        // The kernel takes the length as an `int`.
        let len = usize::try_from(self.arg(2) as libc::c_int)
            .ok()
            .filter(|&len| len <= storage.len());
        if let Some(raw) = len.and_then(|len| storage.get_mut(..len)) {
            self.mem.read_into(self.arg(1), raw)?;
        }

        Ok(ConnectAddress { storage, len })
    }
}

/// The socket address of a `connect`, see [`Call::read_connect_address`].
struct ConnectAddress {
    /// The program's address in its first `len` bytes, and zeros after them.
    storage: [u8; mem::size_of::<libc::sockaddr_storage>()],

    /// The length of the address, or [`None`] when the kernel fails the connect with `EINVAL`
    /// because of it: a negative length, or one longer than a `sockaddr_storage`.
    len: Option<usize>,
}

impl ConnectAddress {
    /// The bytes of the address, [`None`] when the kernel rejects its length.
    fn bytes(&self) -> Option<&[u8]> {
        self.storage.get(..self.len?)
    }

    /// The address, when it's an IP one.
    fn ip(&self) -> Option<RawSockaddr> {
        RawSockaddr::parse(self.bytes()?)
    }

    /// The address for a connect of the supervisor's copy of the socket. [`None`] when the kernel
    /// rejects its length.
    fn sock_addr(&self) -> Option<SockAddr> {
        let len = self.len?;
        // SAFETY: zeroed bytes are a valid `sockaddr_storage`.
        let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
        // SAFETY: `self.storage` is as long as a `sockaddr_storage`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.storage.as_ptr(),
                (&raw mut storage).cast(),
                self.storage.len(),
            )
        };

        // SAFETY: the storage holds the program's address of `len` bytes, which the kernel checks.
        Some(unsafe { SockAddr::new(storage, len as libc::socklen_t) })
    }
}
