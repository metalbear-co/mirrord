//! The incoming traffic: `bind`, `listen` and `accept` of the TCP sockets whose ports the
//! supervisor subscribes in the intproxy, as `feature.network.incoming` selects. The intproxy then
//! connects to these sockets for each connection that the remote receives, as for the `LD_PRELOAD`
//! layer. Like the `LD_PRELOAD` layer, the supervisor also binds the UDP sockets, which no incoming
//! traffic reaches, so that a program can bind a UDP socket to an address of the pod, for example
//! before it sends datagrams through the remote.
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
//! # Differences from the `LD_PRELOAD` layer
//!
//! - A bind to an address that another socket of the program requested fails only when the kernel
//!   refuses the other socket's real address, so two listeners with `SO_REUSEPORT` share the
//!   address. The `LD_PRELOAD` layer always fails such a bind with `EADDRINUSE`.
//!
//! [`LayerSetup::ignores_incoming_bind`]: mirrord_layer_lib::setup::LayerSetup::ignores_incoming_bind
//! [`LayerSetup::is_debugger_port`]: mirrord_layer_lib::setup::LayerSetup::is_debugger_port
//! [`LayerSetup::port_not_in_target`]: mirrord_layer_lib::setup::LayerSetup::port_not_in_target
//! [`IncomingMode::subscription`]: mirrord_layer_lib::setup::IncomingMode::subscription
//! [`ProxyClient::request_in_time`]: super::super::proxy::ProxyClient::request_in_time

use std::{
    collections::{HashSet, hash_map::Entry},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::fd::AsFd,
    rc::Rc,
};

use itertools::{Either, Itertools};
use mirrord_intproxy_protocol::{PortSubscribe, PortUnsubscribe};
use mirrord_protocol::ResponseError;
use nix::errno::Errno;
use socket2::{Protocol, Type};

use super::{
    super::{Call, notify::Response, proxy::ProxyError},
    Net, inode_of,
};
use crate::supervisor::CallResult;
use crate::sys;

#[cfg(test)]
mod tests;

/// The address that the program bound a TCP or UDP socket to, and the address that the supervisor
/// bound the socket to in its place.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bound {
    /// The address that the program asked for, which `getsockname` returns.
    pub(super) requested: SocketAddr,

    /// The address that the socket is really bound to, which the intproxy connects to.
    actual: SocketAddr,

    kind: BoundKind,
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
        tracing::info!(%requested, %actual, "bound an incoming socket");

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
            let state = sockets.entry(socket.cookie, || inode_of(socket.fd.as_fd()));
            state.subscription = Some(key);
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
}

/// Why a port subscription failed, which the supervisor tells the user, see the module's docs.
#[derive(Debug, thiserror::Error)]
enum SubscribeError {
    #[error("the intproxy refused it: {0}")]
    Refused(ResponseError),

    #[error(transparent)]
    Proxy(ProxyError),
}

/// The intproxy requests of the subscriptions.
impl Net {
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
