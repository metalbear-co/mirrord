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
    cell::{RefCell, RefMut},
    collections::{HashMap, HashSet},
    io, mem,
    net::SocketAddr,
    os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd},
    time::Duration,
};

use mirrord_intproxy_protocol::OutgoingConnCloseRequest;
use mirrord_layer_lib::setup::LayerSetup;
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::stat::fstat,
};
use socket2::{SockAddr, SockRef, Type};
use tokio::{io::Interest, time::Instant};

use super::{
    Call,
    proxy::ProxyClient,
    sockdiag::SockEvent,
    wait::{Interrupted, wait_ready},
};
use crate::supervisor::{CallError, CallResult};
use crate::sys;

#[cfg(test)]
mod tests;

/// What the supervisor knows about a socket of the program.
#[derive(Debug, Default)]
struct SocketState {
    /// The value of [`Sockets::epoch`] when the supervisor saw that the socket was bound, see
    /// [`Sockets::mark_bound`]. A dump reports only the bound sockets, so a resync tears down the
    /// state of a socket that its dump misses only when the socket was bound before the dump
    /// started, see [`Sockets::resync`]. [`None`] while the socket may be unbound, such as a new
    /// UDP socket before its first send, or a socket disconnected with `AF_UNSPEC`.
    dumped_since: Option<u64>,

    /// The socket's inode, which identifies the socket in `/proc/net`, see
    /// [`Sockets::resync_inodes`]. The supervisor reads the inode when it creates the state,
    /// because it may need the inode later: when the watch of `sock_diag` fails, the supervisor
    /// reads the live sockets from `/proc/net` from then on. [`None`] when the supervisor couldn't
    /// read the inode.
    inode: Option<u64>,

    /// The intproxy's connections, which the supervisor closes when the socket is destroyed.
    connections: HashSet<u128>,
}

/// The inode of the socket `fd`, see [`SocketState::inode`].
fn inode_of(fd: BorrowedFd<'_>) -> Option<u64> {
    fstat(fd).ok().map(|stat| stat.st_ino)
}

/// The states of the sockets, by cookie.
#[derive(Default)]
struct Sockets {
    by_cookie: HashMap<u64, SocketState>,

    /// A counter that orders the bindings of the sockets ([`SocketState::dumped_since`]) and the
    /// starts of the dumps ([`Self::dump_epoch`]).
    epoch: u64,

    /// [`Self::epoch`] when the current resync's dump started, see [`Self::resync`].
    dump_epoch: Option<u64>,
}

impl Sockets {
    /// The state of the socket with `cookie`. When the socket has no state, this creates the state
    /// with the inode that `inode` reads, see [`SocketState::inode`].
    fn entry(&mut self, cookie: u64, inode: impl FnOnce() -> Option<u64>) -> &mut SocketState {
        self.by_cookie.entry(cookie).or_insert_with(|| SocketState {
            inode: inode(),
            ..SocketState::default()
        })
    }

    fn next_epoch(&mut self) -> u64 {
        self.epoch += 1;

        self.epoch
    }

    /// Records that the caller has bound the socket, for example with a send, so that the dumps
    /// that start from now on report the socket while it's alive, see
    /// [`SocketState::dumped_since`].
    fn mark_bound(&mut self, cookie: u64) {
        let epoch = self.next_epoch();
        if let Some(state) = self.by_cookie.get_mut(&cookie) {
            state.dumped_since.get_or_insert(epoch);
        }
    }

    /// Records that a dump starts, see [`SockEvent::DumpStarted`].
    fn dump_started(&mut self) {
        self.dump_epoch = Some(self.next_epoch());
    }

    /// Removes the states of the sockets that the latest dump didn't report, because those sockets
    /// are destroyed, and returns the states, see [`SockEvent::Resync`].
    ///
    /// A dump also misses the live sockets that weren't bound when it started, so their states
    /// stay. The states with work that is still running stay too, because the work updates them
    /// when it finishes. The supervisor tears these states down when their sockets are destroyed,
    /// unless the destroy events were lost too.
    fn resync(&mut self, live: &HashSet<u64>) -> impl Iterator<Item = SocketState> {
        self.remove_dead(|cookie, _| live.contains(cookie))
    }

    /// Removes and returns the states like [`Self::resync`], with `is_live` deciding which sockets
    /// the dump reported as alive. The states are removed as the caller iterates.
    fn remove_dead(
        &mut self,
        is_live: impl Fn(&u64, &SocketState) -> bool,
    ) -> impl Iterator<Item = SocketState> {
        let started = self.dump_epoch.take();

        self.by_cookie
            .extract_if(move |cookie, state| {
                started
                    .is_some_and(|started| state.dumped_since.is_some_and(|since| since < started))
                    && !is_live(cookie, state)
            })
            .map(|(_, state)| state)
    }

    /// Like [`Self::resync`], but with the inodes of the live sockets, see
    /// [`SockEvent::ResyncInodes`]. A socket whose inode the supervisor doesn't know counts as
    /// live.
    fn resync_inodes(&mut self, live_inodes: &HashSet<u64>) -> impl Iterator<Item = SocketState> {
        self.remove_dead(|_, state| state.inode.is_none_or(|inode| live_inodes.contains(&inode)))
    }
}

/// The handler of the socket syscalls, see the module's docs.
pub struct Net {
    sockets: RefCell<Sockets>,

    /// The client of the intproxy, for the outgoing connections.
    proxy: ProxyClient,

    setup: &'static LayerSetup,
}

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

impl Net {
    pub fn new(setup: &'static LayerSetup, proxy: ProxyClient) -> Self {
        Self {
            sockets: RefCell::default(),
            proxy,
            setup,
        }
    }

    fn sockets(&self) -> RefMut<'_, Sockets> {
        self.sockets.borrow_mut()
    }

    /// Returns a value of the socket's state, if it has one.
    fn state<T>(&self, cookie: u64, f: impl FnOnce(&SocketState) -> Option<T>) -> Option<T> {
        f(self.sockets().by_cookie.get(&cookie)?)
    }

    /// Updates the socket's state, and creates the state when the socket has none.
    fn update<T>(&self, socket: &Socket, f: impl FnOnce(&mut SocketState) -> T) -> T {
        f(self
            .sockets()
            .entry(socket.cookie, || inode_of(socket.fd.as_fd())))
    }

    /// Updates the socket's state only when it has one, because work that finishes in the
    /// background must not bring back the state of a destroyed socket.
    fn update_existing<T>(&self, cookie: u64, f: impl FnOnce(Option<&mut SocketState>) -> T) -> T {
        f(self.sockets().by_cookie.get_mut(&cookie))
    }

    /// Records that the socket was bound, for example by a send, see [`Sockets::mark_bound`].
    fn mark_bound(&self, cookie: u64) {
        self.sockets().mark_bound(cookie);
    }

    /// Tears down the states of the destroyed sockets, and closes their intproxy connections.
    pub fn on_sock_event(&self, event: SockEvent) {
        let mut sockets = self.sockets();

        match event {
            SockEvent::Destroyed(cookie) => {
                if let Some(state) = sockets.by_cookie.remove(&cookie) {
                    self.tear_down(state);
                }
            }
            SockEvent::DumpStarted => sockets.dump_started(),
            SockEvent::Resync(live) => {
                for state in sockets.resync(&live) {
                    self.tear_down(state);
                }
            }
            SockEvent::ResyncInodes(live_inodes) => {
                for state in sockets.resync_inodes(&live_inodes) {
                    self.tear_down(state);
                }
            }
        }
    }

    /// Tears down the removed state of a destroyed socket, see [`Self::on_sock_event`].
    fn tear_down(&self, state: SocketState) {
        tracing::debug!(?state, "a socket was destroyed, tearing its state down");
        for conn_id in state.connections {
            self.proxy.notify(OutgoingConnCloseRequest { conn_id });
        }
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
