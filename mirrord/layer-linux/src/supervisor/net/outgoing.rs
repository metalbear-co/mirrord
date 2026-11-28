//! The outgoing traffic through the remote: `connect`, and the routes of the unconnected datagram
//! sends ([`Net::route`]).
//!
//! The local address of a remote address comes from an `OutgoingConnectRequest`. The supervisor
//! sends the request from a task of its own, whose result the syscalls that wait for the request
//! share ([`Pending`]). A call that ends because the thread wants attention (see [`super::Wait`])
//! leaves the request running, and the restarted call, or the next call on the socket, waits for
//! the same request rather than send another one. In the kernel, an interrupted blocking `connect`
//! goes on in the background as well, and the next `connect` waits for it.
//!
//! When an intproxy request misses its deadline, the call fails like a native one whose peer is
//! silent. A stream fails with `ETIMEDOUT`, like after an unanswered SYN, and a datagram socket
//! fails with `ENETUNREACH`, like for a destination without a route, which datagram programs
//! retry. The supervisor's intproxy client closes the outgoing connection of a response that comes
//! after the deadline (see [`super::super::proxy`]).

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::Rc,
};

use mirrord_intproxy_protocol::{
    NetProtocol, OutgoingConnCloseRequest, OutgoingConnectRequest, OutgoingConnectRequestMetadata,
    OutgoingConnectResponse,
};
use mirrord_protocol::{ResponseError, outgoing::SocketAddress};
use tokio::sync::watch;

use super::{
    super::{Call, proxy::ProxyError},
    Net, Pending, Socket, Wait, completed,
};
use crate::supervisor::CallResult;

/// The errno of an outgoing request past its deadline, see the module's docs.
pub(super) fn deadline_errno(protocol: NetProtocol) -> i32 {
    match protocol {
        NetProtocol::Stream => libc::ETIMEDOUT,
        _ => libc::ENETUNREACH,
    }
}

/// Where the traffic to a remote address really goes, from the intproxy.
#[derive(Debug, Clone, Copy)]
struct Resolved {
    /// The local address of the remote address.
    real: SocketAddr,

    /// The intproxy's id of the connection, which the supervisor closes with the socket.
    connection: u128,

    /// The pod's address of the connection, when the intproxy knows it.
    local: Option<SocketAddr>,
}

impl Net {
    /// Asks the intproxy for a connection to the remote address `remote`, of `protocol`. Returns
    /// the errno that the program gets when it fails.
    ///
    /// `hostname` is the name that the remote DNS resolved an IP address from, if any.
    pub(super) async fn request_connection(
        &self,
        remote: SocketAddress,
        protocol: NetProtocol,
        hostname: Option<String>,
    ) -> Result<OutgoingConnectResponse, i32> {
        let request = OutgoingConnectRequest {
            remote_address: remote.clone(),
            protocol,
            metadata: OutgoingConnectRequestMetadata { hostname },
        };

        match self.proxy.request_in_time(request).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => {
                tracing::info!(%remote, %error, ?protocol, "the outgoing connection failed");
                // Unlike a failed file request (see `FileTarget::errno`), a failed outgoing
                // connection without an errno from the remote is a refused connection.
                Err(match error {
                    ResponseError::RemoteIO(remote) => {
                        remote.raw_os_error.unwrap_or(libc::ECONNREFUSED)
                    }
                    _ => libc::ECONNREFUSED,
                })
            }
            Err(ProxyError::TimedOut) => {
                tracing::warn!(%remote, ?protocol, "the outgoing connection's request timed out");
                Err(deadline_errno(protocol))
            }
            Err(error) => {
                tracing::warn!(%remote, %error, ?protocol, "the outgoing connection's request failed");
                Err(libc::EIO)
            }
        }
    }

    /// Asks the intproxy for the local address of the remote IP address `fake`, see
    /// [`Self::request_connection`].
    async fn resolve_remotely(
        &self,
        fake: SocketAddr,
        protocol: NetProtocol,
    ) -> Result<Resolved, i32> {
        let response = self.request_connection(fake.into(), protocol, None).await?;
        let Ok(mut real) = SocketAddr::try_from(response.layer_address) else {
            self.proxy.notify(OutgoingConnCloseRequest {
                conn_id: response.connection_id,
            });
            return Err(libc::ECONNREFUSED);
        };
        // The intproxy may give an unspecified address, so the supervisor always connects to the
        // loopback address of the address's family, as the `LD_PRELOAD` layer does for the
        // sockets that the program didn't bind.
        real.set_ip(if real.is_ipv4() {
            Ipv4Addr::LOCALHOST.into()
        } else {
            Ipv6Addr::LOCALHOST.into()
        });

        let local = response
            .in_cluster_address
            .and_then(|local| SocketAddr::try_from(local).ok());
        tracing::info!(
            %fake,
            %real,
            connection_id = response.connection_id,
            ?protocol,
            "outgoing connection through the remote"
        );

        Ok(Resolved {
            real,
            connection: response.connection_id,
            local,
        })
    }

    /// Returns the local address that the datagrams of `socket` to the remote address `fake` go
    /// to, and asks the intproxy for it the first time, see the module's docs and
    /// [`SocketState::route_to`]. `wait` is how the send waits.
    ///
    /// [`SocketState::route_to`]: super::SocketState::route_to
    pub(super) async fn route(
        self: &Rc<Self>,
        call: &Call,
        socket: &Socket,
        fake: SocketAddr,
        wait: Wait,
    ) -> CallResult<SocketAddr> {
        let known = self.update(socket, |state| {
            if let Some(real) = state.route_to(fake) {
                return Some(Ok(real));
            }
            state.routing.get(&fake).cloned().map(Err)
        });
        let pending = match known {
            Some(known) => known,
            None => {
                // The kernel would bind the socket during the send, but the send waits for the
                // route first. So the supervisor binds the socket before it asks for the route,
                // and marks it bound, so that a resync tears the route down even when the program
                // closes the socket before the send, for example after the send's timeout has
                // expired, see `Sockets::resync`.
                socket.bind_if_unbound()?;
                self.mark_bound(socket.cookie);
                let pending = self.spawn_route(socket.cookie, fake);
                self.update(socket, |state| state.routing.insert(fake, pending.clone()));
                Err(pending)
            }
        };

        match pending {
            Ok(real) => Ok(real),
            Err(pending) => Ok(wait.run(call, libc::EAGAIN, completed(pending)).await??),
        }
    }

    /// Starts the request of the route of the datagrams of the socket with `cookie` to `fake`, see
    /// [`Self::route`].
    fn spawn_route(self: &Rc<Self>, cookie: u64, fake: SocketAddr) -> Pending<SocketAddr> {
        let (tx, rx) = watch::channel(None);
        let net = self.clone();
        tokio::task::spawn_local(async move {
            let result = net.resolve_remotely(fake, NetProtocol::Datagrams).await;
            let _ = tx.send(Some(net.settle_route(cookie, fake, result)));
        });

        rx
    }

    /// Stores the route that [`Self::spawn_route`] found.
    fn settle_route(
        &self,
        cookie: u64,
        fake: SocketAddr,
        result: Result<Resolved, i32>,
    ) -> Result<SocketAddr, i32> {
        self.update_existing(cookie, |state| {
            let Some(state) = state else {
                // The socket was destroyed meanwhile, so nothing will send on the connection, and
                // the supervisor closes it.
                if let Ok(resolved) = result {
                    self.proxy.notify(OutgoingConnCloseRequest {
                        conn_id: resolved.connection,
                    });
                }
                return result.map(|resolved| resolved.real);
            };

            state.routing.remove(&fake);
            let resolved = result?;
            if let Some(conn_id) = state.add_route(fake, resolved.real, resolved.connection) {
                self.proxy.notify(OutgoingConnCloseRequest { conn_id });
            }
            Ok(resolved.real)
        })
    }
}
