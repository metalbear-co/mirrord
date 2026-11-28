//! The socket syscalls, for the outgoing traffic that `feature.network.outgoing` sends through the
//! remote, and for the incoming traffic that `feature.network.incoming` brings from it.
//!
//! The supervisor takes the program's socket with `pidfd_getfd(2)`, and operates on its copy,
//! which shares the open file description with the program's descriptor. It keeps the copy only
//! while it works for the program: during the syscall, while it finishes an outgoing `connect` in
//! the background (see [`outgoing`]), and while an emulated blocking `accept` waits (see
//! [`incoming`]). A blocked native syscall keeps its socket alive too. The supervisor keys the
//! state of a socket by its cookie (`SO_COOKIE`), and tears the state down once
//! [`super::sockdiag`] reports the socket destroyed.
//!
//! - `connect`, `sendto`, `sendmsg` and `sendmmsg` to an address that goes through the remote (see
//!   [`selection`]) go to the local address that the intproxy gives for it (see [`outgoing`]). The
//!   supervisor fakes the remote peer in `getpeername`, and the pod's address in `getsockname`, as
//!   the `LD_PRELOAD` layer does, and the remote address as the source of the datagrams that the
//!   program receives from the remote (see [`datagram`]).
//! - The same syscalls to a magic nameserver of the mocked `resolv.conf` go to the supervisor's DNS
//!   server, without an intproxy request, and the supervisor fakes the magic nameserver as the
//!   peer and as the source of the replies (see [`super::dns`]). The server answers only the
//!   program's sockets, so it must know the port of each socket that sends it a query, and the
//!   supervisor binds a socket that isn't bound yet before the socket's first query.
//! - `bind` of a TCP socket to a port that the incoming configuration selects binds a similar
//!   local address when the requested one is unavailable. `listen` subscribes the port in the
//!   intproxy, and `accept` fakes the remote addresses of the connections (see [`incoming`]). The
//!   supervisor fakes the requested address of a listener, and the remote addresses of an accepted
//!   connection, in `getsockname` and `getpeername`.
//! - The other socket syscalls continue in the kernel. The filter traps the accepts, the listens
//!   and the address queries on every socket, but while the supervisor has no state for any
//!   socket, these syscalls continue without the supervisor even taking the socket.
//! - A `connect` of a Unix stream to a path that `unix_streams` selects goes to the local address
//!   that the intproxy gives for it, as in the `LD_PRELOAD` layer (see [`unix`]). The connects of
//!   the other Unix sockets continue in the kernel. When `feature.network.dns` is on, the connects
//!   to nscd's socket fail, and the connects to systemd-resolved's socket go to the DNS server
//!   (see [`super::dns::LocalResolver`]).
//!
//! When the supervisor can't take a socket that is about to talk to the remote, for example
//! because the supervisor is out of descriptors, or because the process isn't dumpable, the
//! syscall fails, so that traffic meant for the remote never goes to the local network. When no
//! traffic depends on the socket, as for a receive or an address query, the syscall continues in
//! the kernel, and only the faked addresses are lost.
//!
//! The supervisor executes every receive that asks for the source on an unconnected datagram
//! socket, because it can't take over a receive that already waits in the kernel, see
//! [`datagram`]. It does so whenever the filter traps the outgoing traffic, even with `udp` off,
//! because the datagrams that a send addresses to port 53 go through the remote anyway, see
//! [`selection`]. Each of these receives takes 10 to 20 µs longer than in the kernel, which a
//! program that receives many datagrams on unconnected sockets notices.
//!
//! # Waiting
//!
//! An emulated call waits like the native one ([`Wait`], [`Wait::run`]): for readiness, for an
//! intproxy request, or for a connection. Signals, stops and debuggers reach the thread meanwhile
//! (see [`super::wait`]), and the call ends as the native call does:
//!
//! | wait | blocking | with `SO_RCVTIMEO` / `SO_SNDTIMEO` | non-blocking |
//! |---|---|---|---|
//! | `recvfrom` / `recvmsg` / `recvmmsg`, nothing received yet | `-ERESTARTSYS` | `-EINTR`, `EAGAIN` once expired | `EAGAIN`, never waits |
//! | `sendto` / `sendmsg` / `sendmmsg`, nothing sent yet (the route's request, a full buffer) | `-ERESTARTSYS` | `-EINTR`, `EAGAIN` once expired | `-ERESTARTNOINTR` during the route's request |
//! | stream `connect` (the intproxy request, the connection) | `-ERESTARTSYS` | `-EINTR`, `EINPROGRESS` once expired | `-ERESTARTNOINTR` |
//! | Unix stream `connect` (the intproxy request) | `-ERESTARTSYS` | `-EINTR`, `EAGAIN` once expired | `-ERESTARTNOINTR` |
//! | datagram `connect` (the intproxy request) | `-ERESTARTNOINTR` | `-ERESTARTNOINTR` | `-ERESTARTNOINTR` |
//! | `getsockname` (the request of the pod's address) | `-ERESTARTNOINTR` | `-ERESTARTNOINTR` | `-ERESTARTNOINTR` |
//! | `accept`, no connection yet | `-ERESTARTSYS` | `-EINTR`, `EAGAIN` once expired | `EAGAIN`, never waits |
//! | `accept`, a connection was dequeued (the metadata request) | `-ERESTARTNOINTR` | `-ERESTARTNOINTR` | `-ERESTARTNOINTR` |
//!
//! The kernel restarts `-ERESTARTSYS` after a handler with `SA_RESTART`, and fails it with `EINTR`
//! otherwise. It always restarts `-ERESTARTNOINTR`, which the supervisor returns for the waits of
//! calls that wouldn't wait in the kernel, or no longer would. The restarted call finds the work
//! done or still running (see [`outgoing`] and [`incoming`]). `recvmmsg` and `sendmmsg` return the
//! number of messages once at least one message has been transferred. While the supervisor
//! resolves the hostnames of the outgoing filter, the call waits like the intproxy request that
//! follows the resolution. But a stream `connect` whose timeout expires during the resolution fails
//! with `ETIMEDOUT`, because no connect is running yet that could continue in the background.

use std::{
    cell::{RefCell, RefMut},
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsStr,
    io, mem,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use itertools::Itertools;
use mirrord_intproxy_protocol::{OutgoingConnCloseRequest, OutgoingConnMetadataRequest};
use mirrord_layer_lib::setup::LayerSetup;
use mirrord_protocol::outgoing::UnixAddr;
use netlink_packet_sock_diag::TCP_SYN_SENT;
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::{socket::getsockopt, stat::fstat},
};
use socket2::{SockAddr, SockRef, Type};
use tokio::{io::Interest, sync::watch, time::Instant};

use self::incoming::{Acceptor, Bound, Subscription, SubscriptionKey};
use super::{
    Call,
    dns::{DnsRoute, RealResolvConf, Redirection},
    notify::Response,
    proxy::ProxyClient,
    sockdiag::SockEvent,
    wait::{Interrupted, wait_ready},
};
use crate::supervisor::{CallError, CallResult};
use crate::{status::SupervisorEnd, sys};

#[cfg(test)]
mod tests;

mod datagram;
mod incoming;
mod outgoing;
mod selection;
mod unix;

/// The result of work for a socket that is still running, such as an intproxy request. The
/// syscalls that wait for the work share this result. It holds [`None`] until the work is done,
/// and then the value, or the errno that the program gets.
type Pending<T> = watch::Receiver<Option<Result<T, i32>>>;

/// Waits for the result of work that is still running, see [`Pending`].
async fn completed<T: Clone>(mut pending: Pending<T>) -> io::Result<T> {
    let result = match pending.wait_for(Option::is_some).await {
        Ok(result) => result.clone().unwrap_or(Err(libc::EIO)),
        // The work was dropped, because the runtime is shutting down.
        Err(..) => Err(libc::EIO),
    };

    result.map_err(io::Error::from_raw_os_error)
}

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

    /// The faked peer of a socket that is connected through the remote, or of an accepted
    /// connection.
    peer: Option<Peer>,

    /// Maps the local address of each remote address that the socket sends to back to the remote
    /// address, so that the received datagrams get the remote address as their source.
    sources: HashMap<SocketAddr, SocketAddr>,

    /// The route of each remote address that the program sends datagrams to without connecting
    /// the socket, see [`Net::route`]. The socket keeps at most [`MAX_ROUTES`] routes, see
    /// [`Self::add_route`].
    routes: HashMap<SocketAddr, Route>,

    /// The remote addresses of [`Self::routes`], oldest first.
    route_order: VecDeque<SocketAddr>,

    /// The intproxy requests for the routes of the remote addresses, see [`Net::route`].
    routing: HashMap<SocketAddr, Pending<SocketAddr>>,

    /// The outgoing `connect` that is still running, see [`Net::connect`]. A later connect on the
    /// socket supersedes the running one, and clears or replaces this field.
    connecting: Option<Connecting>,

    /// The number of connects that the supervisor has started on the socket, which gives each
    /// connect its [`Connecting::id`].
    connects: u64,

    /// The intproxy's connections, which the supervisor closes when the socket is destroyed.
    connections: HashSet<u128>,

    /// The address that the program bound the socket to, and the one that the supervisor bound it
    /// to in its place, see [`incoming`].
    bound: Option<Bound>,

    /// The port subscription that `listen` started for the socket, see [`Net::subscriptions`]. The
    /// connections that the socket accepts get faked addresses only while it owns the subscription.
    subscription: Option<SubscriptionKey>,

    /// The state that the emulated accepts on a listener share, created by the listener's first
    /// `listen` that subscribed its port.
    acceptor: Option<Rc<Acceptor>>,
}

impl SocketState {
    /// The local address that the datagrams to the remote address `fake` go to, if the socket has
    /// one. When the socket is connected to `fake`, this is the faked peer's local address,
    /// because the kernel drops the datagrams that a connected socket receives from other
    /// addresses. Otherwise, this is the route's local address, see [`Net::route`].
    fn route_to(&self, fake: SocketAddr) -> Option<SocketAddr> {
        match self.peer {
            Some(Peer {
                remote,
                real: Some(real),
                ..
            }) if remote == fake => Some(real),
            _ => self.routes.get(&fake).map(|route| route.real),
        }
    }

    /// Forgets the faked peer, once the kernel has connected the socket elsewhere, or disconnected
    /// it. Returns the intproxy's connection to the peer, which the caller closes. The routes stay,
    /// because the datagrams that the program sends with an address may still use them.
    fn take_peer(&mut self) -> Option<u128> {
        let peer = self.peer.take()?;
        tracing::debug!(peer = %peer.remote, "dropping the socket's faked peer");
        // A route to the DNS server may share the peer's local address, see `Self::route_to`.
        if let Some(real) = peer.real
            && !self.routes.values().any(|route| route.real == real)
        {
            self.sources.remove(&real);
        }

        let connection = peer.connection?;
        self.connections.remove(&connection);

        Some(connection)
    }

    /// Adds the route of the remote address `fake` to the local address `real`, with the
    /// intproxy's `connection`, see [`Net::route`]. When the socket already has [`MAX_ROUTES`]
    /// routes, this removes the oldest route and returns its intproxy connection, which the caller
    /// closes. When the program sends to the removed route's address again, the supervisor asks
    /// the intproxy for a new route.
    fn add_route(
        &mut self,
        fake: SocketAddr,
        real: SocketAddr,
        connection: Option<u128>,
    ) -> Option<u128> {
        let dropped = if self.routes.len() >= MAX_ROUTES {
            self.route_order
                .pop_front()
                .and_then(|oldest| self.drop_route(oldest))
        } else {
            None
        };

        self.routes.insert(fake, Route { real, connection });
        self.route_order.push_back(fake);
        self.sources.insert(real, fake);
        self.connections.extend(connection);

        dropped
    }

    /// Removes the route of `fake`, and returns its intproxy connection, which the caller closes.
    fn drop_route(&mut self, fake: SocketAddr) -> Option<u128> {
        let route = self.routes.remove(&fake)?;
        tracing::debug!(%fake, real = %route.real, "the socket has too many routes, dropping one");
        // The faked peer may share the route's local address, see `Self::route_to`.
        if self.peer.and_then(|peer| peer.real) != Some(route.real) {
            self.sources.remove(&route.real);
        }

        let connection = route.connection?;
        self.connections.remove(&connection);

        Some(connection)
    }

    /// Removes the route of `fake` for a connect to `fake`, so that the faked peer can take over
    /// the route's local address and intproxy connection. The remote then keeps seeing the same
    /// source, and the connected socket receives the replies to the datagrams that it sent with
    /// the route. The kernel would drop these replies if they came from another local address.
    fn take_route(&mut self, fake: SocketAddr) -> Option<Route> {
        let route = self.routes.remove(&fake)?;
        self.route_order.retain(|&remote| remote != fake);

        Some(route)
    }

    /// Updates the state after an `AF_UNSPEC` disconnect. Forgets the faked peer, and also the
    /// routes when the disconnect released the socket's port (`unbound`), because the intproxy's
    /// connection of a route sends its replies to the old port, and the kernel binds the socket to
    /// a new port for its next send. When the program sends to the address of a forgotten route
    /// again, the supervisor asks the intproxy for a new route. Returns the intproxy's
    /// connections, which the caller closes.
    fn disconnected(&mut self, unbound: bool) -> Vec<u128> {
        self.dumped_since = None;
        let mut released = self.take_peer().into_iter().collect_vec();
        if unbound {
            self.route_order.clear();
            for (_, route) in self.routes.drain() {
                self.sources.remove(&route.real);
                if let Some(connection) = route.connection {
                    self.connections.remove(&connection);
                    released.push(connection);
                }
            }
        }

        released
    }
}

/// The faked peer of a socket, see [`SocketState::peer`].
#[derive(Debug, Clone, Copy)]
struct Peer {
    /// The remote address, which `getpeername` returns.
    remote: SocketAddr,

    /// The local address that the socket is really connected to in place of [`Self::remote`], where
    /// the datagrams to the peer go, see [`SocketState::route_to`]. [`None`] for an accepted
    /// connection, which is a stream.
    real: Option<SocketAddr>,

    /// The pod's address of the connection, which `getsockname` returns: the local address of the
    /// remote connection. [`None`] until the supervisor knows it.
    local: Option<SocketAddr>,

    /// The intproxy's id of the connection, for the request of [`Self::local`]. [`None`] for the
    /// DNS server, and for an accepted connection.
    connection: Option<u128>,

    /// Whether a stream `connect` to the peer completed in the background, after the program's
    /// call has ended, for example with `EINTR`. The next `connect` to [`Self::remote`] then
    /// reports the success, as the kernel does after a native `connect`.
    connect_unreported: bool,
}

/// The maximum number of routes that a socket keeps, see [`SocketState::add_route`]. A program that
/// sends datagrams to many remote addresses from one socket, like a scanner, would otherwise hold
/// an intproxy connection for each until it closes the socket.
const MAX_ROUTES: usize = 1024;

/// Where the datagrams to a remote address go, see [`SocketState::routes`].
#[derive(Debug, Clone, Copy)]
struct Route {
    /// The local address of the remote address.
    real: SocketAddr,

    /// The intproxy's connection of the route, which the supervisor closes with it. [`None`] for
    /// the DNS server.
    connection: Option<u128>,
}

/// A `connect` that the supervisor runs for the program, see [`SocketState::connecting`].
#[derive(Debug)]
struct Connecting {
    /// The remote address that the program connects to, see [`Net::connect`].
    to: SocketAddr,

    /// The connect's number among the socket's connects ([`SocketState::connects`]), which lets
    /// the connect check, once its request is done, whether a later connect superseded it.
    id: u64,

    pending: Pending<i64>,
}

impl Connecting {
    /// Whether the connect is still running.
    fn is_running(&self) -> bool {
        self.pending.borrow().is_none()
    }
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
    /// are destroyed, and returns the states with their cookies, see [`SockEvent::Resync`].
    ///
    /// A dump also misses the live sockets that weren't bound when it started, so their states
    /// stay. The states with work that is still running stay too, because the work updates them
    /// when it finishes. The supervisor tears these states down when their sockets are destroyed,
    /// unless the destroy events were lost too.
    fn resync(&mut self, live: &HashSet<u64>) -> impl Iterator<Item = (u64, SocketState)> {
        self.remove_dead(|cookie, _| live.contains(cookie))
    }

    /// Removes and returns the states like [`Self::resync`], with `is_live` deciding which sockets
    /// the dump reported as alive. The states are removed as the caller iterates.
    fn remove_dead(
        &mut self,
        is_live: impl Fn(&u64, &SocketState) -> bool,
    ) -> impl Iterator<Item = (u64, SocketState)> {
        let started = self.dump_epoch.take();

        self.by_cookie.extract_if(move |cookie, state| {
            started.is_some_and(|started| state.dumped_since.is_some_and(|since| since < started))
                && !is_live(cookie, state)
                && state.routing.is_empty()
                && !state
                    .connecting
                    .as_ref()
                    .is_some_and(Connecting::is_running)
        })
    }

    /// Like [`Self::resync`], but with the inodes of the live sockets, see
    /// [`SockEvent::ResyncInodes`]. A socket whose inode the supervisor doesn't know counts as
    /// live.
    fn resync_inodes(
        &mut self,
        live_inodes: &HashSet<u64>,
    ) -> impl Iterator<Item = (u64, SocketState)> {
        self.remove_dead(|_, state| state.inode.is_none_or(|inode| live_inodes.contains(&inode)))
    }
}

/// The handler of the socket syscalls, see the module's docs.
pub struct Net {
    sockets: RefCell<Sockets>,

    /// The port subscriptions in the intproxy, see [`incoming`]. They are kept apart from
    /// [`Self::sockets`], so that the teardown of a destroyed socket can release its subscription
    /// while it removes the socket's state, see [`Self::on_sock_event`].
    subscriptions: RefCell<HashMap<SubscriptionKey, Subscription>>,

    /// The client of the intproxy, for the outgoing connections, and the port subscriptions.
    proxy: ProxyClient,

    /// The configuration, whose `feature.network.outgoing` decides where the traffic goes (see
    /// [`selection`]), and whose `feature.network.incoming` decides which ports are subscribed (see
    /// [`incoming`]).
    setup: &'static LayerSetup,

    /// The supervisor's end of the status channel, for the user's warnings about the port
    /// subscriptions, see [`incoming`].
    status: Rc<SupervisorEnd>,

    /// The redirection of the traffic to the magic nameservers of the mocked `resolv.conf` to the
    /// DNS server, see [`super::dns`]. [`None`] when `feature.network.dns` is off.
    dns: Option<Redirection>,

    /// The real `resolv.conf`, whose nameservers' traffic stays local, see [`selection`].
    resolv_conf: Option<Rc<RealResolvConf>>,
}

/// How a socket syscall completes, see [`Net::handle`].
#[derive(derive_more::From)]
pub enum Handled {
    /// The syscall completes with this response.
    Respond(Response),

    /// The handler delivered the result itself, see [`incoming`].
    #[from(skip)]
    Delivered,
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

    /// Another copy of the socket, for work that outlives the syscall, see [`outgoing`].
    fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
            cookie: self.cookie,
            ty: self.ty,
            family: self.family,
        })
    }

    fn is_nonblocking(&self) -> bool {
        self.sock().nonblocking().unwrap_or(false)
    }

    /// Whether the stream is connecting in the kernel (`SYN_SENT`).
    fn is_connecting(&self) -> io::Result<bool> {
        use nix::{getsockopt_impl, sockopt_impl};

        sockopt_impl!(
            /// The state of a TCP socket, `tcpi_state`, which is the first byte of `struct
            /// tcp_info`. The kernel copies only as many bytes of the struct as the caller asks
            /// for.
            TcpState,
            GetOnly,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            u8
        );

        Ok(getsockopt(&self.fd, TcpState)? == TCP_SYN_SENT)
    }

    /// The address that the socket is bound to.
    fn local_addr(&self) -> io::Result<SocketAddr> {
        ip_addr(&self.sock().local_addr()?)
    }

    /// Binds the socket, when it isn't bound, to the unspecified address and a port that the
    /// kernel picks, as the kernel does for a socket's first send or connect. Returns the address
    /// that the socket is bound to.
    fn bind_if_unbound(&self) -> io::Result<SocketAddr> {
        let local = self.local_addr()?;
        if local.port() != 0 {
            return Ok(local);
        }

        let unspecified: SocketAddr = if self.family == libc::AF_INET6 {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        };
        self.sock().bind(&unspecified.into())?;

        self.local_addr()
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
    /// * `status` - see [`Self::status`].
    /// * `dns` - see [`Self::dns`].
    /// * `resolv_conf` - see [`Self::resolv_conf`].
    pub fn new(
        setup: &'static LayerSetup,
        proxy: ProxyClient,
        status: Rc<SupervisorEnd>,
        dns: Option<Redirection>,
        resolv_conf: Option<Rc<RealResolvConf>>,
    ) -> Self {
        Self {
            sockets: RefCell::default(),
            subscriptions: RefCell::default(),
            proxy,
            setup,
            status,
            dns,
            resolv_conf,
        }
    }

    /// The route of the magic nameserver `magic`. [`None`] when `magic` isn't a magic nameserver.
    fn dns_route(&self, magic: SocketAddr) -> Option<DnsRoute> {
        self.dns
            .as_ref()?
            .routes
            .iter()
            .find(|route| route.magic == magic)
            .copied()
    }

    fn sockets(&self) -> RefMut<'_, Sockets> {
        self.sockets.borrow_mut()
    }

    fn subscriptions(&self) -> RefMut<'_, HashMap<SubscriptionKey, Subscription>> {
        self.subscriptions.borrow_mut()
    }

    /// Whether the supervisor has state for any socket. While it has none, the address queries and
    /// the connects to local addresses continue in the kernel.
    pub fn tracking(&self) -> bool {
        !self.sockets().by_cookie.is_empty()
    }

    /// Whether the socket syscall `nr` continues in the kernel without the supervisor taking its
    /// socket: an accept, a listen or an address query while the supervisor has no state for any
    /// socket. The supervisor always takes the socket of a receive, because another thread may
    /// create a route while the receive waits, see [`Self::receiving_socket`].
    pub fn continues_immediately(&self, nr: libc::c_long) -> bool {
        !self.tracking()
            && matches!(
                nr,
                libc::SYS_getpeername
                    | libc::SYS_getsockname
                    | libc::SYS_accept
                    | libc::SYS_accept4
                    | libc::SYS_listen
            )
    }

    /// Returns a value of the socket's state, if it has one.
    fn state<T>(&self, cookie: u64, f: impl FnOnce(&SocketState) -> Option<T>) -> Option<T> {
        f(self.sockets().by_cookie.get(&cookie)?)
    }

    /// Updates the socket's state, and creates the state when the socket has none.
    fn update<T>(&self, socket: &Socket, f: impl FnOnce(&mut SocketState) -> T) -> T {
        self.update_sockets(|sockets| {
            f(sockets.entry(socket.cookie, || inode_of(socket.fd.as_fd())))
        })
    }

    /// Updates the states of the sockets.
    fn update_sockets<T>(&self, f: impl FnOnce(&mut Sockets) -> T) -> T {
        f(&mut self.sockets())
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

    /// Updates the state of a socket that the kernel has connected, or started to connect, to a
    /// local address: forgets the faked peer, and closes the intproxy's connection to the peer.
    fn on_local_connect(&self, cookie: u64) {
        let released = self.update_existing(cookie, |state| state.and_then(SocketState::take_peer));
        // The kernel binds a socket that it connects, or starts to connect.
        self.mark_bound(cookie);

        if let Some(conn_id) = released {
            self.proxy.notify(OutgoingConnCloseRequest { conn_id });
        }
    }

    /// Tears down the states of the destroyed sockets: closes their intproxy connections, undoes
    /// their port subscriptions, drops the connections that their accepts dequeued, and keeps the
    /// DNS server from answering them, see [`super::dns::DnsClients`].
    pub fn on_sock_event(&self, event: SockEvent) {
        let mut sockets = self.sockets();

        match event {
            SockEvent::Destroyed(cookie) => {
                if let Some(state) = sockets.by_cookie.remove(&cookie) {
                    self.tear_down(cookie, state);
                }
            }
            SockEvent::DumpStarted => sockets.dump_started(),
            SockEvent::Resync(live) => {
                for (cookie, state) in sockets.resync(&live) {
                    self.tear_down(cookie, state);
                }
            }
            SockEvent::ResyncInodes(live_inodes) => {
                for (cookie, state) in sockets.resync_inodes(&live_inodes) {
                    self.tear_down(cookie, state);
                }
            }
        }
    }

    /// Tears down the removed state of the destroyed socket `cookie`, see [`Self::on_sock_event`].
    fn tear_down(&self, cookie: u64, state: SocketState) {
        tracing::debug!(?state, "a socket was destroyed, tearing its state down");
        for conn_id in state.connections {
            self.proxy.notify(OutgoingConnCloseRequest { conn_id });
        }
        // The release request is sent with no await before it, so that a later subscription of the
        // same address is sent after the release, see `incoming`.
        if let Some(key) = state.subscription {
            self.release_subscription(cookie, key);
        }
        if let Some(dns) = &self.dns {
            dns.clients.forget(cookie);
        }
    }

    /// Handles a trapped socket syscall, see [`super::filter`].
    ///
    /// In a skipped process (see [`super::skip`]), the sends, binds and listens continue in the
    /// kernel, and so do the connects, except on a socket with state, whose faked peer the
    /// kernel's connect replaces, see [`Self::connect_locally`]. Apart from that, the sockets that
    /// the skipped process inherited keep their faked addresses. Its accepts on an inherited
    /// listener return the real addresses, see [`incoming`].
    pub async fn handle(self: &Rc<Self>, call: &Call) -> Handled {
        let skipped = || call.state.skipped.is_skipped(call);
        let result = match call.notif.nr {
            libc::SYS_connect => self.connect(call, skipped()).await,
            libc::SYS_sendto if !skipped() => self.sendto(call).await,
            libc::SYS_sendmsg if !skipped() => self.sendmsg(call).await,
            libc::SYS_sendmmsg if !skipped() => self.sendmmsg(call).await,
            libc::SYS_recvfrom => self.recvfrom(call).await,
            libc::SYS_recvmsg => self.recvmsg(call).await,
            libc::SYS_recvmmsg => self.recvmmsg(call).await,
            libc::SYS_getpeername => self.getpeername(call),
            libc::SYS_getsockname => self.getsockname(call).await,
            libc::SYS_bind if !skipped() => self.bind(call),
            libc::SYS_listen if !skipped() => self.listen(call),
            libc::SYS_accept | libc::SYS_accept4 => {
                return self
                    .accept(call, skipped())
                    .await
                    .unwrap_or_else(|error| Response::error(error).into());
            }
            _ => Ok(None),
        };

        match result {
            Ok(Some(response)) => response,
            // The handler leaves the syscall to the kernel.
            Ok(None) => Response::Continue,
            Err(error) => Response::error(error),
        }
        .into()
    }

    /// Returns the program's socket from the first argument, and the value that `f` reads from the
    /// socket's state, when the socket has state and `f` returns a value.
    fn socket_with<T>(
        &self,
        call: &Call,
        f: impl FnOnce(&SocketState) -> Option<T>,
    ) -> Option<(Socket, T)> {
        if !self.tracking() {
            return None;
        }

        let socket = call.take_socket_or_continue(None)?;
        let value = self.state(socket.cookie, f)?;

        Some((socket, value))
    }

    fn getpeername(&self, call: &Call) -> CallResult<Option<Response>> {
        let Some((socket, peer)) = self.socket_with(call, |state| Some(state.peer?.remote)) else {
            return Ok(None);
        };

        call.ensure_valid()?;
        call.mem.write_sockaddr(
            call.arg(1),
            call.arg(2),
            &sys::encode_sockaddr(peer, socket.family),
        )?;

        Ok(Some(Response::Return(0)))
    }

    /// Returns the faked address of a socket, as the `LD_PRELOAD` layer does. For a socket that is
    /// connected through the remote, and for an accepted connection, this is the pod's address.
    /// When the response of the connect didn't have the pod's address, the supervisor asks the
    /// intproxy for it, and the syscall continues in the kernel when the intproxy doesn't know it.
    /// For a socket that the supervisor bound in the program's place, this is the address that the
    /// program asked for, see [`incoming`].
    async fn getsockname(&self, call: &Call) -> CallResult<Option<Response>> {
        let Some((socket, (local, connection, requested))) = self.socket_with(call, |state| {
            if state.peer.is_none() && state.bound.is_none() {
                return None;
            }
            let requested = state.bound.map(|bound| bound.requested);
            let local = state.peer.and_then(|peer| peer.local);
            let connection = state.peer.and_then(|peer| peer.connection);
            Some((local, connection, requested))
        }) else {
            return Ok(None);
        };

        let local = match (local, connection, requested) {
            (Some(local), ..) => local,
            (None, Some(conn_id), _) => {
                let request = self
                    .proxy
                    .request_in_time(OutgoingConnMetadataRequest { conn_id });
                let response = match Wait::Restart.run(call, libc::EAGAIN, request).await? {
                    Ok(Some(response)) => response,
                    Ok(None) => return Ok(None),
                    Err(error) => {
                        tracing::debug!(%error, conn_id, "failed to get the pod's address");
                        return Ok(None);
                    }
                };
                let local = response.in_cluster_address;
                self.update_existing(socket.cookie, |state| {
                    if let Some(peer) = state.and_then(|state| state.peer.as_mut()) {
                        peer.local = Some(local);
                    }
                });
                local
            }
            (None, None, Some(requested)) => requested,
            (None, None, None) => return Ok(None),
        };

        call.ensure_valid()?;
        call.mem.write_sockaddr(
            call.arg(1),
            call.arg(2),
            &sys::encode_sockaddr(local, socket.family),
        )?;

        Ok(Some(Response::Return(0)))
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

    /// The address, when it's a Unix one that the kernel takes, read as the kernel reads it: a
    /// path ends at its first NUL byte, and an abstract name, which starts with a NUL byte, takes
    /// all the bytes that the length covers.
    fn unix(&self) -> Option<UnixAddr> {
        // The kernel's `unix_validate_addr` fails a length that leaves no room for a byte of the
        // path, or that is longer than a `sockaddr_un`.
        let raw = self
            .bytes()
            .filter(|raw| (3..=mem::size_of::<libc::sockaddr_un>()).contains(&raw.len()))?;
        let (family, path) = raw.split_first_chunk()?;
        if libc::c_int::from(libc::sa_family_t::from_ne_bytes(*family)) != libc::AF_UNIX {
            return None;
        }

        Some(match path {
            [0, name @ ..] => UnixAddr::Abstract(name.to_vec()),
            _ => {
                let path = path.split(|&byte| byte == 0).next().unwrap_or_default();
                UnixAddr::Pathname(PathBuf::from(OsStr::from_bytes(path)))
            }
        })
    }

    /// Whether the address is an `AF_UNSPEC` one, which disconnects the socket.
    fn is_unspec(&self) -> bool {
        self.bytes()
            .and_then(<[u8]>::first_chunk)
            .is_some_and(|family| {
                libc::sa_family_t::from_ne_bytes(*family) == libc::AF_UNSPEC as libc::sa_family_t
            })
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
