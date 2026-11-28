//! The incoming traffic: `bind`, `listen` and `accept` of the TCP sockets whose ports the
//! supervisor subscribes in the intproxy, as `feature.network.incoming` selects. The intproxy then
//! connects to these sockets for each connection that the remote receives, as for the `LD_PRELOAD`
//! layer. Like the `LD_PRELOAD` layer, the supervisor also binds the UDP sockets, which no incoming
//! traffic reaches, so that a program can bind a UDP socket to an address of the pod, for example
//! before it sends datagrams through the remote.
//!
//! The supervisor handles these syscalls only when the incoming mode isn't `off` and the run has a
//! target (see [`LayerSetup::handles_incoming`]). The `LD_PRELOAD` layer keeps the listeners of a
//! targetless run local too, because no service exposes a targetless agent.
//!
//! # Bind
//!
//! The supervisor binds a TCP socket that the program binds to a port other than 0, and a UDP
//! socket that the program binds to any port. The kernel binds the socket instead when one of
//! these conditions holds and `listen_ports` doesn't list the port, as in the `LD_PRELOAD` layer
//! (see [`LayerSetup::ignores_incoming_bind`]):
//!
//! 1. `ignore_localhost` is on, and the address is a loopback one.
//! 2. For a TCP socket, `ports` is set, and doesn't list the port that `port_mapping` maps the
//!    port to.
//! 3. The port is the port of a debugger on localhost (see
//!    [`LayerSetup::is_debugger_port`]).
//! 4. `ignore_ports` lists the port.
//!
//! The supervisor binds the requested address. When that fails, for example because another
//! process listens on it, or because the port is privileged, it binds a similar address, as the
//! `LD_PRELOAD` layer does. It tries the requested IP with a port that the kernel picks. Then, for
//! an IP that is neither loopback nor unspecified, and so may be the pod's, it tries `127.0.0.1`
//! (IPv4) or `::` (IPv6), first with the requested port and then with a port that the kernel
//! picks. When `listen_ports` maps the requested port to another port, the supervisor uses that
//! port in place of the requested one, and doesn't fall back to a port that the kernel picks.
//! `getsockname` returns the requested address, with the port that the kernel picked when the
//! requested port is 0.
//!
//! When another socket of the program, of the same protocol, requested the same address with a
//! port other than 0, the supervisor binds the socket to that socket's real address only, so that
//! the kernel decides as it does without the layer whether both sockets may have the address. The
//! kernel then refuses with `EADDRINUSE`, as the `LD_PRELOAD` layer does, unless the options of
//! both sockets allow them to share the address, such as `SO_REUSEPORT`. The two listeners then
//! share the subscription of the address (see below). The state of a socket that the program
//! closed stays until the kernel destroys the socket (see [`Net::on_sock_event`]), but a closed
//! listener no longer holds its address, so the bind of another socket to that address succeeds
//! right away, as without the layer.
//!
//! # Listen
//!
//! `listen` of a socket that the supervisor bound returns right away, as a native `listen` does,
//! and the supervisor subscribes the port in the background. Its `PortSubscribe` names the port
//! that `port_mapping` maps the requested port to, and the address that the socket is really bound
//! to, which the intproxy connects to. The `PortSubscribe` asks for the incoming mode of the
//! configuration: mirror or steal, with the HTTP filter (see [`IncomingMode::subscription`]). The
//! listener counts as subscribed until the intproxy answers. A socket that the supervisor bound
//! only because of `listen_ports` listens without a subscription, and `getsockname` returns its
//! real address from then on, as in the `LD_PRELOAD` layer.
//!
//! The intproxy knows a subscription by its port and its listening address ([`SubscriptionKey`]),
//! so a second `PortSubscribe` of the same address would be cancelled by the `PortUnsubscribe` of
//! the first listener. The supervisor therefore keeps one [`Subscription`] for each key, which all
//! the live listeners of the address share, and undoes the subscription once the last of these
//! listeners is destroyed. Several listeners have the same address when they use `SO_REUSEPORT`,
//! like the workers of a server, or when a new listener, for example of a server that restarts
//! with `SO_REUSEADDR`, listens before the supervisor learns that the previous listener is closed.
//! The supervisor learns that only once the kernel destroys the previous listener, shortly after
//! the `close` (see [`super::super::sockdiag`]).
//!
//! The subscription fails when the intproxy refuses it, or doesn't answer before the deadline
//! ([`ProxyClient::request_in_time`]). The listener is then local only, and the supervisor tells
//! the user through the wrapper, because `listen` already succeeded. After the deadline, the
//! supervisor undoes the subscription with a `PortUnsubscribe`, because the intproxy may still
//! execute it. The supervisor's intproxy client can't undo it by itself, because a late success of
//! a `PortSubscribe` carries no port (see [`super::super::proxy`]). The `LD_PRELOAD` layer waits
//! for the subscription in `listen`, and fails the `listen` instead.
//!
//! Once the subscription succeeds, the supervisor warns the user through the wrapper when the
//! target's container doesn't declare the port, as the `LD_PRELOAD` layer does (see
//! [`LayerSetup::port_not_in_target`]).
//!
//! # Accept
//!
//! The supervisor emulates the accepts on a listener that `listen` subscribed, so that it can fake
//! the addresses of the connections. A `ConnMetadataRequest` asks the intproxy for the remote peer
//! and the pod's address. When the request fails or misses its deadline, the supervisor delivers
//! the connection with its real peer and the requested local address, where the `LD_PRELOAD` layer
//! fails the accept. The supervisor also emulates the accepts on a listener whose subscription
//! failed, and the accepts of a skipped process, but these accepts return the real addresses.
//!
//! The faked addresses take the listener's family: an IPv4 address is mapped for an IPv6 listener,
//! and an IPv6 address that an IPv4 listener can't hold, like a peer in an IPv6 cluster, becomes
//! `127.0.0.1`. The supervisor keeps the faked addresses for `getpeername` and `getsockname` only
//! once it has delivered the connection, because a connection that isn't delivered goes to the
//! next accept, which may return the real addresses.
//!
//! Every accept on the listener goes through the supervisor, because the filter traps `accept` and
//! `accept4` on every socket, even in forked children and on duplicated descriptors. The
//! supervisor dequeues a connection only on its runtime's thread, with a zero-timeout `poll` and
//! then `accept4`, so its `accept4` never blocks, even when many threads accept on one listener.
//! That holds only while the kernel never executes an accept on the listener for the program,
//! because such an accept would take the connection between the `poll` and the `accept4`. So the
//! supervisor keeps emulating the accepts on a listener for as long as the listener lives, even
//! after its subscription has failed. When the supervisor can't take the socket of an accept, for
//! example because the process isn't dumpable, it can't tell whether the socket is a listener
//! whose accepts it emulates. So while the supervisor emulates the accepts on any listener, an
//! accept whose socket it can't take fails with the error of `pidfd_getfd`, such as `EPERM`.
//!
//! An emulated accept behaves as follows:
//!
//! - An accept fails with `EMFILE` right away when the program's thread has no free descriptor, as
//!   in the kernel, which reserves the descriptor before it dequeues a connection or waits.
//! - A non-blocking accept, or a blocking one with a pending connection, dequeues the connection
//!   right away.
//! - A blocking accept waits on the runtime for the readiness of the listener, like a receive (see
//!   [`super::datagram`]), or for a connection that is queued again (see below). When the
//!   program's thread wants attention or is gone, or the socket's timeout expires, the wait ends.
//! - A dequeued connection is never lost: the supervisor finishes its metadata request, and injects
//!   the connection into the program. When the supervisor can't deliver the connection, because
//!   the thread wants attention during the metadata request, or because the injection failed, for
//!   example with `EMFILE`, it queues the connection ([`Acceptor::queue`]). The next accept on the
//!   listener takes the queued connection first, even a blocked accept: each queued connection
//!   wakes one blocked accept. When the thread wants attention, the supervisor ends the call with
//!   `-ERESTARTNOINTR`, so that the kernel restarts it, because a native accept with a pending
//!   connection doesn't wait and isn't interrupted. Otherwise, `poll` on the listener must report
//!   the queued connection, which isn't in the kernel's queue, so the supervisor connects a socket
//!   of its own to the listener (see [`Acceptor::keep_readable`]).
//! - The listeners of an address share the queued connections and the supervisor's own
//!   connections to these listeners. With `SO_REUSEPORT`, the kernel gives each new connection,
//!   including the supervisor's own connections, to any one of the listeners of the address. So an
//!   accept on any of these listeners takes the queued connection first, and drops the
//!   supervisor's connection rather than return it. The supervisor drops the queued connections
//!   once the kernel destroys the last listener of the address (see [`Net::on_sock_event`]).
//!
//! A process outside the supervisor's tree that shares a listener, for example through
//! `SCM_RIGHTS`, can take a connection between the `poll` and the `accept4`, and the supervisor's
//! `accept4` then blocks.
//!
//! # The program's own listeners
//!
//! A stream `connect` to a loopback or unspecified address goes to a subscribed listener of the
//! program, rather than through the remote, when the connect's port is the listener's requested
//! port and the outgoing `ignore_localhost` is off, as in the `LD_PRELOAD` layer (see
//! [`Net::own_listener`]). The listeners of all the program's processes count, where the
//! `LD_PRELOAD` layer knows only the listeners of the process that connects.
//!
//! Like the `LD_PRELOAD` layer, the supervisor connects the socket to the listener's real address,
//! which may differ from the requested one, or from the address that the program connects to, for
//! example when the program connects to `127.0.0.1` and the listener is on `127.0.0.2`. Unlike the
//! `LD_PRELOAD` layer, the supervisor only picks a listener that takes the connections of the
//! address's family. For `127.0.0.1`, for example, it picks an IPv4 listener rather than an IPv6
//! one with `IPV6_V6ONLY`.
//!
//! # Differences from the `LD_PRELOAD` layer
//!
//! - A bind to an address that another socket of the program requested fails only when the kernel
//!   refuses the other socket's real address, so two listeners with `SO_REUSEPORT` share the
//!   address. The `LD_PRELOAD` layer always fails such a bind with `EADDRINUSE`.
//! - With the incoming mode `off`, or without a target, the kernel executes the binds, where the
//!   `LD_PRELOAD` layer still binds a similar address.
//! - The faked addresses of an accepted connection take the listener's family, where the
//!   `LD_PRELOAD` layer writes them in the family of the remote address, for example a
//!   `sockaddr_in6` for an IPv4 listener in an IPv6 cluster.
//!
//! [`LayerSetup::handles_incoming`]: mirrord_layer_lib::setup::LayerSetup::handles_incoming
//! [`LayerSetup::ignores_incoming_bind`]: mirrord_layer_lib::setup::LayerSetup::ignores_incoming_bind
//! [`LayerSetup::is_debugger_port`]: mirrord_layer_lib::setup::LayerSetup::is_debugger_port
//! [`LayerSetup::port_not_in_target`]: mirrord_layer_lib::setup::LayerSetup::port_not_in_target
//! [`IncomingMode::subscription`]: mirrord_layer_lib::setup::IncomingMode::subscription
//! [`ProxyClient::request_in_time`]: super::super::proxy::ProxyClient::request_in_time

use std::{
    cell::{RefCell, RefMut},
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::fd::{AsFd, OwnedFd},
    pin::pin,
    rc::Rc,
};

use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use itertools::{Either, Itertools};
use mirrord_intproxy_protocol::{ConnMetadataRequest, PortSubscribe, PortUnsubscribe};
use mirrord_protocol::ResponseError;
use nix::errno::Errno;
use socket2::{Domain, Protocol, SockRef, Type};
use tokio::{io::Interest, sync::Notify};

use super::{
    super::{
        Call, Reply,
        notify::Response,
        proxy::ProxyError,
        wait::{Interrupted, poll_now, wait_ready},
    },
    ConnectAddress, Connecting, Handled, Net, Peer, Socket, Sockets, Wait, inode_of, ip_addr,
};
use crate::supervisor::{CallError, CallResult};
use crate::sys;

#[cfg(test)]
mod tests;

/// The readiness of a listener for `accept4`: a pending connection, or an error that `accept4`
/// returns immediately.
const ACCEPTABLE: libc::c_short = libc::POLLIN | libc::POLLERR | libc::POLLHUP;

/// The address that the program bound a TCP or UDP socket to, and the address that the supervisor
/// bound the socket to in its place.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bound {
    /// The address that the program asked for, which `getsockname` returns.
    pub(super) requested: SocketAddr,

    /// The address that the socket is really bound to, which the intproxy connects to.
    actual: SocketAddr,

    kind: BoundKind,

    /// Whether the socket is an IPv6 one without `IPV6_V6ONLY`, which also takes the IPv4
    /// connections when it's bound to `::`.
    dual_stack: bool,
}

/// The kind of a socket that the supervisor bound, which decides what its `listen` does, see the
/// module's docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundKind {
    /// A TCP socket whose `listen` subscribes the port.
    Subscribing,

    /// A TCP socket that the supervisor bound only because `listen_ports` lists its port, which
    /// listens without a subscription.
    ListenPort,

    /// A UDP socket, which no incoming traffic reaches.
    Udp,
}

impl Bound {
    /// Whether the listener takes the connections to an address of the family of `ip`: an IPv4
    /// listener, or a dual-stack one on `::`, takes the IPv4 ones, and an IPv6 listener takes the
    /// IPv6 ones. [`ip_addr`] unmaps the address of a listener bound to an IPv4-mapped address.
    fn takes_family_of(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(..) => {
                self.actual.is_ipv4() || (self.dual_stack && self.actual.ip().is_unspecified())
            }
            IpAddr::V6(..) => self.actual.is_ipv6(),
        }
    }
}

/// The address that the kernel connects to for `ip`: the loopback address of its family in place
/// of an unspecified one.
fn connected_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) if v4.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(v6) if v6.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    }
}

/// What the intproxy knows a port subscription by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SubscriptionKey {
    /// The remote's port, which `port_mapping` maps the requested port to.
    port: u16,

    /// The listener's real address, which the intproxy connects to.
    listening_on: SocketAddr,
}

impl SubscriptionKey {
    fn unsubscribe(self) -> PortUnsubscribe {
        PortUnsubscribe {
            port: self.port,
            listening_on: self.listening_on.into(),
        }
    }
}

/// A port subscription in the intproxy, see the module's docs.
///
/// Only [`Net::subscribe_port`] removes a subscription that the intproxy didn't confirm yet, and
/// only the teardown of its last owner removes a confirmed one, see
/// [`Net::release_subscription`].
#[derive(Debug)]
pub(super) struct Subscription {
    /// The cookies of the live listeners that own the subscription. Empty when they're all
    /// destroyed before the intproxy confirms the subscription. [`Net::subscribe_port`] then
    /// undoes the subscription, unless another listener owns it by then.
    owners: HashSet<u64>,

    /// Whether the intproxy confirmed the subscription.
    confirmed: bool,
}

impl Net {
    /// Releases the subscription `key` of the destroyed listener `cookie`, when the listener owns
    /// it. Once no listener owns it, undoes a confirmed subscription, and leaves an unconfirmed
    /// one to [`Net::subscribe_port`].
    ///
    /// The caller must call this with no await after it removes the listener's state, so that
    /// the `PortSubscribe` of a new listener of the same address follows this `PortUnsubscribe`.
    pub(super) fn release_subscription(&self, cookie: u64, key: SubscriptionKey) {
        let mut subscriptions = self.subscriptions();
        let Entry::Occupied(mut subscription) = subscriptions.entry(key) else {
            return;
        };
        if !subscription.get_mut().owners.remove(&cookie) {
            return;
        }

        if subscription.get().owners.is_empty() && subscription.get().confirmed {
            subscription.remove();
            tracing::info!(
                ?key,
                "the last listener was destroyed, unsubscribing its port"
            );
            self.proxy.notify(key.unsubscribe());
        }
    }
}

impl Sockets {
    /// Whether the supervisor emulates the accepts on any listener, see the module's docs.
    fn emulates_accepts(&self) -> bool {
        self.by_cookie
            .values()
            .any(|state| state.acceptor.is_some())
    }
}

/// The faked addresses of an accepted connection, the peer and the local one, from its metadata
/// request.
type Addresses = Shared<BoxFuture<'static, (SocketAddr, SocketAddr)>>;

/// A connection that the supervisor dequeued from a listener.
struct Accepted {
    connection: OwnedFd,

    /// The real peer.
    peer: SocketAddr,

    /// The metadata request of the faked addresses. It starts when the supervisor first tries to
    /// deliver the connection with faked addresses, and a connection that is queued again keeps
    /// it.
    addresses: Option<Addresses>,
}

impl Accepted {
    /// Dequeues a pending connection from the listener, see [`Acceptor::dequeue`]. The
    /// supervisor's copy of the connection is blocking and close-on-exec, and gets the flags of
    /// the program's call once the connection is delivered.
    fn accept(listener: &OwnedFd) -> io::Result<Self> {
        let (connection, peer) = SockRef::from(listener).accept4(libc::SOCK_CLOEXEC)?;

        Ok(Self {
            connection: connection.into(),
            peer: ip_addr(&peer)?,
            addresses: None,
        })
    }
}

/// What the emulated accepts on the listeners of an address share, see the module's docs.
#[derive(Default)]
pub(super) struct Acceptor {
    /// The connections that the supervisor dequeued and didn't deliver, see [`Queue`].
    queue: RefCell<Queue>,

    /// The notification that wakes a blocked accept for each connection that [`Self::requeue`]
    /// queues.
    queued: Notify,
}

/// The connections of the listeners of an address that the supervisor dequeued and didn't
/// deliver, see [`Acceptor`].
#[derive(Default)]
struct Queue {
    /// The connections, which the next accept takes first.
    connections: VecDeque<Accepted>,

    /// The supervisor's own connections to the listeners, by their local addresses, which keep
    /// the listeners readable for `poll` while [`Self::connections`] isn't empty, see
    /// [`Acceptor::keep_readable`].
    readable_connections: HashMap<SocketAddr, OwnedFd>,
}

impl fmt::Debug for Acceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let queue = self.lock();

        f.debug_struct("Acceptor")
            .field("queued", &queue.connections.len())
            .field("readable_connections", &queue.readable_connections.len())
            .finish()
    }
}

impl Acceptor {
    fn lock(&self) -> RefMut<'_, Queue> {
        self.queue.borrow_mut()
    }

    /// Takes a queued connection, or dequeues a pending one from the listener. Drops the
    /// supervisor's own connections that it dequeues, see [`Self::keep_readable`].
    ///
    /// Only the runtime's thread dequeues, and it never executes two `accept4` at the same time, so
    /// the `accept4` after the `poll` doesn't block, see the module's docs.
    fn dequeue(&self, listener: &Socket) -> io::Result<Option<Accepted>> {
        let mut queue = self.lock();
        if let Some(accepted) = queue.connections.pop_front() {
            return Ok(Some(accepted));
        }

        while poll_now(listener.fd.as_fd(), ACCEPTABLE) {
            let accepted = Accepted::accept(&listener.fd)?;
            if queue.readable_connections.remove(&accepted.peer).is_none() {
                return Ok(Some(accepted));
            }
        }

        Ok(None)
    }

    /// Waits for a connection on the listener: for the readiness of the listener, or for a
    /// connection that is queued again, see the module's docs.
    async fn wait(&self, call: &Call, listener: &Socket, wait: Wait) -> CallResult<Accepted> {
        loop {
            let mut queued = pin!(self.queued.notified());
            queued.as_mut().enable();
            if let Some(accepted) = self.dequeue(listener)? {
                return Ok(accepted);
            }

            let readable = wait_ready(listener.fd.as_fd(), Interest::READABLE);
            // Nothing is dequeued during the wait, so it may end at any point.
            wait.run(call, libc::EAGAIN, async {
                tokio::select! {
                    ready = readable => ready,
                    () = &mut queued => Ok(()),
                }
            })
            .await??;
        }
    }

    /// Queues a connection that wasn't delivered, for the next accept.
    fn requeue(&self, accepted: Accepted) {
        tracing::debug!(
            peer = %accepted.peer,
            "an accepted connection wasn't delivered, so it's queued for the next accept"
        );
        // The connection was the oldest one when it was dequeued, so it goes back to the front.
        self.lock().connections.push_front(accepted);

        // The supervisor wakes one blocked accept for each queued connection, so that the other
        // accepts go on waiting. A waiter that is dropped with the notification passes the
        // notification on, see `Self::wait`.
        self.queued.notify_one();
    }

    /// Makes `poll` and `epoll` report the listener readable while a connection is queued and the
    /// kernel's queue is empty. The supervisor connects a socket of its own to the listener, and an
    /// accept that finds no queued connection dequeues the supervisor's connection and drops it,
    /// see [`Self::dequeue`]. A program that waits for the readiness of its listener after a failed
    /// accept, such as an `epoll` loop after `EMFILE`, then accepts the queued connection. The
    /// program may then find the listener readable once more because of the supervisor's
    /// connection, with nothing to accept.
    fn keep_readable(&self, listener: &Socket) {
        if poll_now(listener.fd.as_fd(), ACCEPTABLE) {
            return;
        }

        let connection = listener.local_addr().and_then(|address| {
            let address = SocketAddr::new(connected_ip(address.ip()), address.port());
            let connection = socket2::Socket::new(
                Domain::for_address(address),
                Type::STREAM.nonblocking().cloexec(),
                None,
            )?;
            match connection.connect(&address.into()) {
                Err(error) if error.raw_os_error() != Some(libc::EINPROGRESS) => {
                    return Err(error);
                }
                _ => {}
            }
            let local = ip_addr(&connection.local_addr()?)?;
            Ok((local, OwnedFd::from(connection)))
        });

        match connection {
            Ok((local, connection)) => {
                self.lock().readable_connections.insert(local, connection);
            }
            Err(error) => tracing::warn!(
                %error,
                "failed to keep a listener readable while a connection is queued"
            ),
        }
    }
}

/// Drops the queued connections once the states of all the listeners of the address are torn
/// down, and no accept on them runs anymore, see the module's docs.
impl Drop for Acceptor {
    fn drop(&mut self) {
        let queued = self.queue.get_mut().connections.len();
        if queued > 0 {
            tracing::debug!(
                queued,
                "the last listener of an address was destroyed, dropping its queued connections"
            );
        }
    }
}

/// The addresses that `bind` tries for the `requested` one, in order, see the module's docs.
/// `listen_port` is the port that `listen_ports` maps the requested port to.
///
/// The requested IP keeps its scope id, without which the kernel doesn't bind a link-local IPv6
/// address.
fn bind_candidates(
    requested: SocketAddr,
    listen_port: Option<u16>,
) -> impl Iterator<Item = SocketAddr> {
    let mut first = requested;
    if let Some(port) = listen_port {
        first.set_port(port);
    }

    let ip = first.ip();
    let fallback = (!ip.is_loopback() && !ip.is_unspecified()).then(|| {
        let fallback: IpAddr = if ip.is_ipv4() {
            Ipv4Addr::LOCALHOST.into()
        } else {
            Ipv6Addr::UNSPECIFIED.into()
        };
        SocketAddr::new(fallback, first.port())
    });

    // Without a port from `listen_ports`, each address is tried with its port, and then with any
    // port.
    let with_any_port = |mut address: SocketAddr| {
        address.set_port(0);
        listen_port.is_none().then_some(address)
    };

    [
        Some(first),
        with_any_port(first),
        fallback,
        fallback.and_then(with_any_port),
    ]
    .into_iter()
    .flatten()
}

impl Net {
    /// Binds a TCP or UDP socket to the requested address, or a similar one, see the module's
    /// docs.
    pub(super) fn bind(&self, call: &Call) -> CallResult<Option<Response>> {
        let Some(requested) = call.read_sockaddr(call.arg(1), call.arg(2))? else {
            return Ok(None);
        };

        let listen_port = self
            .setup
            .incoming_config()
            .listen_ports
            .get_by_left(&requested.addr.port())
            .copied();
        // The supervisor first checks the address with the conditions of a UDP socket, which are a
        // subset of the conditions of a TCP socket, so that it doesn't take the socket for a bind
        // that it ignores for both protocols.
        if self.setup.ignores_incoming_bind(&requested.addr, false) && listen_port.is_none() {
            return Ok(None);
        }

        let Some(socket) = call.take_socket_or_continue(None) else {
            return Ok(None);
        };

        // The supervisor binds only TCP and UDP sockets, and not, for example, an SCTP stream
        // socket, because the kernel reports only the destroyed TCP and UDP sockets, so the
        // subscription of an SCTP listener would never be undone.
        let protocol = socket.sock().protocol().ok().flatten();
        let tcp = socket.ty == Type::STREAM && protocol == Some(Protocol::TCP);
        let udp = socket.ty == Type::DGRAM && protocol == Some(Protocol::UDP);
        let ignored = self.setup.ignores_incoming_bind(&requested.addr, tcp);
        if (!tcp && !udp) || (ignored && listen_port.is_none()) {
            return Ok(None);
        }
        let bound = self.state(socket.cookie, |state| state.bound).is_some();
        if bound || !socket.accepts(&requested) {
            return Ok(None);
        }

        let requested = requested.addr;
        // The real address of another socket of the program that requested the same address, see
        // the module's docs. A requested port 0 never conflicts, because the kernel picks the port.
        let taken = self
            .sockets()
            .by_cookie
            .values()
            .filter_map(|state| state.bound)
            .find(|bound| {
                requested.port() != 0
                    && bound.requested == requested
                    && (bound.kind == BoundKind::Udp) == udp
            })
            .map(|bound| bound.actual);
        let candidates = match taken {
            Some(actual) => Either::Left(std::iter::once(actual)),
            None => Either::Right(bind_candidates(requested, listen_port)),
        };
        let result = candidates
            .map(|candidate| {
                socket
                    .sock()
                    .bind(&sys::sockaddr_for(candidate, socket.family))
            })
            .find_or_last(Result::is_ok)
            .unwrap_or_else(|| Err(io::Error::from(Errno::EADDRNOTAVAIL)));
        if let Err(error) = result {
            return Ok(Some(Response::error(error)));
        }

        let actual = socket.local_addr()?;
        // `getsockname` returns the port that the kernel picked for the requested port 0, as in the
        // `LD_PRELOAD` layer.
        let mut requested = requested;
        if requested.port() == 0 {
            requested.set_port(actual.port());
        }
        // `IPV6_V6ONLY` can't change once the socket is bound.
        let dual_stack =
            socket.family == libc::AF_INET6 && !socket.sock().only_v6().unwrap_or(false);
        tracing::info!(%requested, %actual, dual_stack, "bound an incoming socket");

        // The supervisor marks a UDP socket bound right away, because the dumps list a UDP socket
        // once it's bound. It marks a TCP socket only in `Self::listen`, because the dumps of
        // older kernels, and `/proc/net`, list a TCP socket only once it listens or connects, so a
        // resync would tear down the state of a TCP socket that is only bound.
        self.update(&socket, |state| {
            state.bound = Some(Bound {
                requested,
                actual,
                kind: if udp {
                    BoundKind::Udp
                } else if ignored {
                    BoundKind::ListenPort
                } else {
                    BoundKind::Subscribing
                },
                dual_stack,
            });
        });
        if udp {
            self.mark_bound(socket.cookie);
        }

        Ok(Some(Response::Return(0)))
    }

    /// Listens on a socket that the supervisor bound, and subscribes its port in the background,
    /// see the module's docs.
    pub(super) fn listen(self: &Rc<Self>, call: &Call) -> CallResult<Option<Response>> {
        let Some((socket, (bound, listening))) = self.socket_with(call, |state| {
            Some((state.bound?, state.subscription.is_some()))
        }) else {
            return Ok(None);
        };

        // Another `listen` only changes the backlog.
        if listening {
            return Ok(None);
        }

        match bound.kind {
            // The kernel fails a `listen` on a UDP socket with `EOPNOTSUPP`, and the socket keeps
            // the address that `getsockname` fakes.
            BoundKind::Udp => return Ok(None),
            // A socket that the supervisor bound only because of `listen_ports` listens without a
            // subscription, see the module's docs.
            BoundKind::ListenPort => {
                self.update_sockets(|sockets| {
                    if let Some(state) = sockets.by_cookie.get_mut(&socket.cookie) {
                        state.bound = None;
                    }
                    sockets.mark_bound(socket.cookie);
                });
                return Ok(None);
            }
            BoundKind::Subscribing => {}
        }

        if let Err(error) = socket.sock().listen(call.arg(1) as i32) {
            return Ok(Some(Response::error(error)));
        }

        let requested_port = bound.requested.port();
        let key = SubscriptionKey {
            port: self
                .setup
                .incoming_config()
                .port_mapping
                .get_by_left(&requested_port)
                .copied()
                .unwrap_or(requested_port),
            listening_on: bound.actual,
        };
        let subscribe = self.update_sockets(|sockets| {
            // The listeners of an address share their queued connections, see the module's docs.
            let acceptor = sockets
                .by_cookie
                .values()
                .filter(|state| state.subscription == Some(key))
                .find_map(|state| state.acceptor.clone())
                .unwrap_or_default();
            let state = sockets.entry(socket.cookie, || inode_of(socket.fd.as_fd()));
            state.subscription = Some(key);
            state.acceptor.get_or_insert(acceptor);
            sockets.mark_bound(socket.cookie);
            match self.subscriptions().entry(key) {
                Entry::Occupied(mut subscription) => {
                    tracing::info!(
                        ?key,
                        "a new listener shares the subscription of its address"
                    );
                    subscription.get_mut().owners.insert(socket.cookie);
                    false
                }
                Entry::Vacant(subscription) => {
                    subscription.insert(Subscription {
                        owners: HashSet::from([socket.cookie]),
                        confirmed: false,
                    });
                    true
                }
            }
        });

        if subscribe {
            tokio::task::spawn_local(self.clone().subscribe_port(key, requested_port));
        }

        Ok(Some(Response::Return(0)))
    }

    /// Whether the listener `cookie` owns its subscription `key`, and so gets faked addresses.
    fn owns_subscription(&self, cookie: u64, key: SubscriptionKey) -> bool {
        self.subscriptions()
            .get(&key)
            .is_some_and(|subscription| subscription.owners.contains(&cookie))
    }

    /// Emulates an accept on a listener that `listen` subscribed, see the module's docs. `skipped`
    /// is whether the process is skipped, in which case the connection gets its real addresses.
    pub(super) async fn accept(&self, call: &Call, skipped: bool) -> CallResult<Handled> {
        if !self.tracking() {
            return Ok(Response::Continue.into());
        }

        let listener = match call.take_socket(None) {
            Ok(Some(listener)) => listener,
            Ok(None) => return Ok(Response::Continue.into()),
            // The supervisor can't take the socket, for example because the process isn't
            // dumpable, so it can't tell whether the socket is a listener whose accepts it
            // emulates, see the module's docs.
            Err(error) if self.sockets().emulates_accepts() => {
                if !matches!(error, CallError::Gone) {
                    tracing::warn!(
                        %error,
                        tid = call.notif.tid,
                        "failed to take the program's socket, failing its accept"
                    );
                }
                return Err(error);
            }
            Err(..) => return Ok(Response::Continue.into()),
        };
        let Some((bound, key, acceptor)) = self.state(listener.cookie, |state| {
            Some((state.bound?, state.subscription?, state.acceptor.clone()?))
        }) else {
            return Ok(Response::Continue.into());
        };

        let flags = if call.notif.nr == libc::SYS_accept4 {
            call.arg(3) as i32
        } else {
            0
        };
        if flags & !(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC) != 0 {
            return Err(io::Error::from(Errno::EINVAL).into());
        }
        // The kernel reserves the connection's descriptor before it dequeues or waits, and so does
        // the supervisor.
        call.ensure_free_descriptor()?;

        let wait = Wait::new(listener.is_nonblocking(), || listener.sock().read_timeout());
        let accepted = match acceptor.dequeue(&listener)? {
            Some(accepted) => accepted,
            None if !wait.is_blocking() => return Err(io::Error::from(Errno::EAGAIN).into()),
            None => acceptor.wait(call, &listener, wait).await?,
        };

        // The supervisor checks the subscription only once the connection is there, because the
        // subscription may have failed while the accept waited.
        let fake = (!skipped && self.owns_subscription(listener.cookie, key)).then_some(bound);

        self.deliver_accepted(call, &listener, &acceptor, fake, accepted, flags)
            .await
    }

    /// Delivers a dequeued connection: finishes its metadata request when `fake` has the
    /// listener's addresses, and injects the connection into the program. Queues the connection
    /// when the supervisor can't deliver it, see the module's docs.
    async fn deliver_accepted(
        &self,
        call: &Call,
        listener: &Socket,
        acceptor: &Acceptor,
        fake: Option<Bound>,
        mut accepted: Accepted,
        flags: i32,
    ) -> CallResult<Handled> {
        let peer = accepted.peer;
        let addresses = match fake {
            Some(bound) => {
                let addresses = accepted
                    .addresses
                    .get_or_insert_with(|| self.request_addresses(bound, peer))
                    .clone();
                match call.until_interrupted(addresses).await {
                    Ok(addresses) => Some(addresses),
                    Err(interrupted) => {
                        acceptor.requeue(accepted);
                        // When the thread wants attention, the restarted call takes the connection.
                        // When the thread is gone, another accept must take it, so the listener
                        // must stay readable.
                        if interrupted == Interrupted::Gone {
                            acceptor.keep_readable(listener);
                        }
                        return Err(match interrupted {
                            Interrupted::Attention => {
                                io::Error::from_raw_os_error(sys::ERESTARTNOINTR).into()
                            }
                            Interrupted::Gone => CallError::Gone,
                        });
                    }
                }
            }
            None => None,
        };

        let connection = SockRef::from(&accepted.connection);
        if let Err(error) = connection.set_nonblocking(flags & libc::SOCK_NONBLOCK != 0) {
            tracing::warn!(%error, %peer, "failed to prepare an accepted connection, dropping it");
            return Err(error.into());
        }

        // The connection's cookie and inode, and the `Peer` with its faked addresses.
        let faked = match addresses {
            Some((fake_peer, fake_local)) => {
                // The supervisor disables Nagle's algorithm, as the `LD_PRELOAD` layer does,
                // because the intproxy relays the remote's requests one at a time, and Nagle's
                // algorithm could hold back each request until a delayed ACK.
                if let Err(error) = connection.set_nodelay(true) {
                    tracing::debug!(
                        %error,
                        %peer,
                        "failed to set TCP_NODELAY on an accepted connection"
                    );
                }
                let cookie = match connection.cookie() {
                    Ok(cookie) => cookie,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            %peer,
                            "failed to prepare an accepted connection, dropping it"
                        );
                        return Err(error.into());
                    }
                };
                let inode = inode_of(accepted.connection.as_fd());
                let fake = Peer {
                    remote: in_family(fake_peer, listener.family),
                    real: None,
                    local: Some(in_family(fake_local, listener.family)),
                    connection: None,
                    connect_unreported: false,
                };
                Some((cookie, inode, fake))
            }
            None => None,
        };
        let program_peer = faked.map_or(peer, |(.., fake)| fake.remote);

        let written = call.ensure_valid().and_then(|()| {
            let addr = call.arg(1);
            let len_addr = call.arg(2);
            // The kernel writes the peer, and reads the length, only when the address pointer
            // isn't null.
            if addr == 0 {
                return Ok(());
            }
            let encoded = sys::encode_sockaddr(program_peer, listener.family);
            Ok(call.mem.write_sockaddr(addr, len_addr, &encoded)?)
        });
        if let Err(error) = written {
            acceptor.requeue(accepted);
            acceptor.keep_readable(listener);
            return Err(error);
        }

        let reply = Reply::from(Response::InjectFd {
            fd: accepted.connection,
            cloexec: flags & libc::SOCK_CLOEXEC != 0,
        });

        match call.try_deliver(reply) {
            Ok(()) => {
                // The supervisor records the faked addresses only once the connection is delivered,
                // see the module's docs. The supervisor handles the program's `getpeername` on the
                // connection on this thread too, so the `getpeername` comes after this update.
                if let Some((cookie, inode, fake)) = faked {
                    self.update_sockets(|sockets| {
                        sockets.entry(cookie, || inode).peer = Some(fake);
                        // An accepted connection is bound, so the dumps report it.
                        sockets.mark_bound(cookie);
                    });
                }
                tracing::info!(%peer, %program_peer, "accepted an incoming connection");
                Ok(Handled::Delivered)
            }
            Err((error, reply)) => {
                // The reply gives the connection back.
                if let Response::InjectFd { fd, .. } = reply.response {
                    accepted.connection = fd;
                    acceptor.requeue(accepted);
                    acceptor.keep_readable(listener);
                }
                match error.raw_os_error() {
                    // The thread is gone.
                    Some(libc::ENOENT) => Ok(Handled::Delivered),
                    // For example `EMFILE`: the connection stays queued, as it would in the
                    // kernel's queue, and the listener stays readable.
                    _ => Ok(Response::error(error).into()),
                }
            }
        }
    }

    /// The address of the program's own listener that a stream `connect` to `dest` goes to, as in
    /// the `LD_PRELOAD` layer, when `dest` is a loopback or unspecified address, and the outgoing
    /// `ignore_localhost` is off. With `ignore_localhost` on, the `LD_PRELOAD` layer doesn't look
    /// for a listener either, and the kernel executes the `connect`.
    ///
    /// The listener is one of the subscribed listeners whose requested port is the port of
    /// `dest`, and that takes the connections of the family of `dest`, see
    /// [`Bound::takes_family_of`]. A listener whose requested address `dest` reaches comes first.
    /// The address is the listener's real one, with the IP that the kernel connects to for `dest`
    /// when the listener's IP is unspecified, see [`connected_ip`].
    pub(super) fn own_listener(&self, dest: SocketAddr) -> Option<SocketAddr> {
        let ip = dest.ip();
        if self.setup.outgoing_config().ignore_localhost
            || !(ip.is_loopback() || ip.is_unspecified())
        {
            return None;
        }

        let ip = connected_ip(ip);
        let sockets = self.sockets();
        let bound = self
            .subscriptions()
            .values()
            .flat_map(|subscription| &subscription.owners)
            .filter_map(|cookie| sockets.by_cookie.get(cookie)?.bound)
            .filter(|bound| bound.requested.port() == dest.port() && bound.takes_family_of(ip))
            // `false` sorts first, so a listener whose requested address `dest` reaches is picked.
            .min_by_key(|bound| {
                let requested = bound.requested.ip();
                !(requested.is_unspecified() || requested == ip)
            })?;
        let actual = bound.actual;
        let listener_ip = if actual.ip().is_unspecified() {
            ip
        } else {
            actual.ip()
        };

        Some(SocketAddr::new(listener_ip, actual.port()))
    }

    /// Connects the stream `socket` to the program's own listener at `listener` in place of
    /// `dest`, the IP address and port of the connect's `address`, see [`Self::own_listener`].
    /// Leaves the connect to [`Self::connect_locally`] when `dest` already reaches the listener.
    ///
    /// The connect waits like the native one, without blocking the runtime's thread, see
    /// [`Socket::connect_waiting`]: a blocking connect waits until the listener's backlog has
    /// room.
    pub(super) async fn connect_own_listener(
        &self,
        call: &Call,
        socket: Socket,
        address: &ConnectAddress,
        dest: SocketAddr,
        listener: SocketAddr,
    ) -> CallResult<Option<Response>> {
        if listener.ip() == connected_ip(dest.ip()) && listener.port() == dest.port() {
            // The kernel's connect to `dest` already reaches the listener. `Self::connect_locally`
            // executes it when the socket has state that the connect changes, and leaves it to the
            // kernel otherwise.
            return self.connect_locally(call, &socket, address).await;
        }

        // A connect to the remote that is still running fails this connect with `EALREADY`, as a
        // connect in progress does in the kernel.
        let connecting = self
            .sockets()
            .by_cookie
            .get(&socket.cookie)
            .and_then(|state| state.connecting.as_ref())
            .is_some_and(Connecting::is_running);
        if connecting {
            return Err(io::Error::from(Errno::EALREADY).into());
        }

        tracing::debug!(%dest, %listener, "connecting to the program's own listener");
        let wait = Wait::new(socket.is_nonblocking(), || socket.sock().write_timeout());
        let to = sys::sockaddr_for(listener, socket.family);
        let result = socket
            .connect_waiting(call, &to, wait, || self.on_local_connect(socket.cookie))
            .await;

        Ok(Some(Response::from_result(result.map(|()| 0))))
    }
}

/// The faked address `addr` of a connection, in the family of its listener, `family`: unmapped,
/// and `127.0.0.1` in place of an IPv6 address for an IPv4 listener, which never accepts an IPv6
/// peer without the layer. [`sys::encode_sockaddr`] maps an IPv4 address for an IPv6 listener when
/// it writes the address.
fn in_family(addr: SocketAddr, family: libc::c_int) -> SocketAddr {
    match sys::unmap(addr) {
        SocketAddr::V6(v6) if family == libc::AF_INET => {
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), v6.port())
        }
        addr => addr,
    }
}

/// Why a port subscription failed, which the supervisor tells the user, see the module's docs.
#[derive(Debug, thiserror::Error)]
enum SubscribeError {
    #[error("the intproxy refused it: {0}")]
    Refused(ResponseError),

    #[error(transparent)]
    Proxy(ProxyError),
}

/// The intproxy requests of the subscriptions and of the accepted connections.
impl Net {
    /// Starts the metadata request of an accepted connection, see [`Addresses`]. When the request
    /// fails, the connection gets its real peer, and the listener's requested address.
    fn request_addresses(&self, bound: Bound, peer: SocketAddr) -> Addresses {
        let proxy = self.proxy.clone();

        async move {
            let request = ConnMetadataRequest {
                listener_address: bound.actual,
                peer_address: peer,
            };

            match proxy.request_in_time(request).await {
                Ok(metadata) => (
                    metadata.remote_source,
                    SocketAddr::new(metadata.local_address, bound.requested.port()),
                ),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        %peer,
                        "the metadata request of an accepted connection failed, using its real \
                         peer and the listener's requested address"
                    );
                    (peer, bound.requested)
                }
            }
        }
        .boxed()
        .shared()
    }

    /// Subscribes the port of a listener in the intproxy, see the module's docs. `requested_port`
    /// is the port that the program bound the listener to.
    async fn subscribe_port(self: Rc<Self>, key: SubscriptionKey, requested_port: u16) {
        let request = PortSubscribe {
            listening_on: key.listening_on.into(),
            subscription: self.setup.incoming_mode().subscription(key.port),
        };
        let failure = match self.proxy.request_in_time(request).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => {
                tracing::warn!(
                    ?key,
                    %error,
                    "the intproxy refused a port subscription, so the listener is local only"
                );
                Some(SubscribeError::Refused(error))
            }
            Err(error) => {
                tracing::warn!(
                    ?key,
                    %error,
                    "a port subscription failed, so the listener is local only"
                );
                Some(SubscribeError::Proxy(error))
            }
        };
        let subscribed = failure.is_none();

        // The supervisor sends the `PortUnsubscribe` below with no await after it updates the
        // subscriptions, so that the `PortSubscribe` of a new listener of the same address can't
        // come before the `PortUnsubscribe`.
        let owned = match self.subscriptions().entry(key) {
            Entry::Occupied(mut subscription) => {
                let owned = !subscription.get().owners.is_empty();
                if subscribed && owned {
                    subscription.get_mut().confirmed = true;
                } else {
                    subscription.remove();
                }
                owned
            }
            Entry::Vacant(..) => false,
        };

        // No listener owns the subscription, but the intproxy executed it, or may still execute it
        // after the deadline.
        let timed_out = matches!(failure, Some(SubscribeError::Proxy(ProxyError::TimedOut)));
        if (subscribed && !owned) || timed_out {
            tracing::info!(?key, "undoing a port subscription that no listener owns");
            self.proxy.notify(key.unsubscribe());
        }
        if !owned {
            return;
        }

        match failure {
            // `listen` already succeeded, so the program can't learn of the failure.
            Some(reason) => self.status.report_to_user(&format!(
                "failed to subscribe to port {requested_port} ({reason}), so the program's \
                 listener on it gets no traffic from the target"
            )),
            None => {
                tracing::info!(?key, "subscribed a port");
                if let Some(warning) = self.setup.port_not_in_target(requested_port, key.port) {
                    self.status.report_to_user(&warning.to_string());
                }
            }
        }
    }
}
