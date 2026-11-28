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
//! both sockets allow them to share the address, such as `SO_REUSEPORT`. The state of a socket
//! that the program closed stays until the kernel destroys the socket (see
//! [`Net::on_sock_event`]), but a closed listener no longer holds its address, so the bind of
//! another socket to that address succeeds right away, as without the layer.
//!
//! # Differences from the `LD_PRELOAD` layer
//!
//! - A bind to an address that another socket of the program requested fails only when the kernel
//!   refuses the other socket's real address, so two listeners with `SO_REUSEPORT` share the
//!   address. The `LD_PRELOAD` layer always fails such a bind with `EADDRINUSE`.
//!
//! [`LayerSetup::ignores_incoming_bind`]: mirrord_layer_lib::setup::LayerSetup::ignores_incoming_bind
//! [`LayerSetup::is_debugger_port`]: mirrord_layer_lib::setup::LayerSetup::is_debugger_port

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use itertools::{Either, Itertools};
use nix::errno::Errno;
use socket2::{Protocol, Type};

use super::{
    super::{Call, notify::Response},
    Net,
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
}
