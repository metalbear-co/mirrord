//! The outgoing traffic through the remote: `connect`, and the routes of the unconnected datagram
//! sends ([`Net::route`]).
//!
//! The local address of a remote address comes from an `OutgoingConnectRequest`. The request
//! carries the hostname that the remote DNS resolved the address from, as in the `LD_PRELOAD`
//! layer. The supervisor sends the request from a task of its own, whose result the syscalls that
//! wait for the request share ([`Pending`]). A call that ends because the thread wants attention
//! (see [`super::Wait`]) leaves the request running, and the restarted call, or the next call
//! on the socket, waits for the same request rather than send another one. In the kernel, an
//! interrupted blocking `connect` goes on in the background as well, and the next `connect` waits
//! for it.
//!
//! The task of a `connect` also connects the socket to the local address, and keeps a copy of the
//! socket until then. The supervisor's own connects never block its runtime's thread, which
//! answers every trapped syscall (see [`Socket::connect_nonblocking`]). So the task of a blocking
//! call waits until the kernel has connected the socket, which happens right away unless the
//! intproxy's listener has a full backlog ([`Net::await_connected`]). When the program's call has
//! ended meanwhile, with `EINTR`, or with `EINPROGRESS` once `SO_SNDTIMEO` has expired, the task
//! connects the socket in the background. The next `connect` to the same address then returns 0,
//! and the `connect` after it returns `EISCONN`, as after a native `connect`. Until the task
//! connects the socket, the socket isn't connecting in the kernel, so `poll` reports it closed
//! (`POLLHUP`).
//!
//! The faked peer changes only once the kernel has connected the socket. So the supervisor executes
//! the connects of the sockets with state itself, including the local ones, the `AF_UNSPEC`
//! disconnects, and the connects to an address that the kernel rejects (see
//! [`Net::connect_locally`]). A later connect on the socket replaces the one that still runs, and
//! the task of the earlier connect then neither connects the socket nor changes its state (see
//! [`Net::connect_resolved`]). A connect that replaces the faked peer, or a disconnect, closes the
//! intproxy's connection of the previous peer. The datagrams that the program sends with the
//! peer's address go to the peer's local address rather than to a route of their own, because the
//! kernel drops what a connected socket receives from other addresses. A disconnect that releases
//! the port that the kernel bound the socket to drops the routes too, because their intproxy
//! connections reply to that port (see [`super::SocketState::disconnected`]).
//!
//! A connect of a datagram socket to the remote address of one of its routes makes the route the
//! faked peer, with the route's intproxy connection, so that the remote keeps seeing the same
//! source, and the socket receives the replies to the datagrams that it sent before the connect.
//!
//! The kernel executes the connect of a stream that is connected or listening, as in the
//! `LD_PRELOAD` layer, and of a stream that is still connecting after a connect that the kernel
//! executed. So nothing reaches the remote: the kernel fails the connect, for example with
//! `EISCONN`, or with `EALREADY` for a non-blocking stream that is still connecting.
//!
//! When an intproxy request misses its deadline, the call fails like a native one whose peer is
//! silent. A stream fails with `ETIMEDOUT`, like after an unanswered SYN, and a datagram socket
//! fails with `ENETUNREACH`, like for a destination without a route, which datagram programs
//! retry. The supervisor's intproxy client closes the outgoing connection of a response that comes
//! after the deadline (see [`super::super::proxy`]).

use std::{
    io, mem,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    os::{
        fd::{AsFd, RawFd},
        unix::ffi::OsStrExt,
    },
    rc::Rc,
};

use mirrord_intproxy_protocol::{
    NetProtocol, OutgoingConnCloseRequest, OutgoingConnectRequest, OutgoingConnectRequestMetadata,
    OutgoingConnectResponse,
};
use mirrord_layer_lib::socket::get_hostname_for_ip;
use mirrord_protocol::{
    ResponseError,
    outgoing::{SocketAddress, UnixAddr},
};
use nix::errno::Errno;
use socket2::{SockAddr, Type};
use tokio::{io::Interest, sync::watch};

use super::{
    super::{Call, dns::LocalResolver, notify::Response, proxy::ProxyError, wait::wait_ready},
    ConnectAddress, Connecting, Net, Peer, Pending, Socket, Wait, completed,
    is_connected_or_listening,
    selection::{Destination, Traffic},
    unix,
};
use crate::supervisor::{CallError, CallResult};
use crate::sys;

/// The errno of an outgoing request past its deadline, see the module's docs.
pub(super) fn deadline_errno(protocol: NetProtocol) -> i32 {
    match protocol {
        NetProtocol::Stream => libc::ETIMEDOUT,
        _ => libc::ENETUNREACH,
    }
}

/// Where the traffic to a remote address or to a magic nameserver really goes: to the local
/// address that the intproxy gave, or to the DNS server.
#[derive(Debug, Clone, Copy)]
struct Resolved {
    /// The local address of the remote address, or the endpoint of the DNS server.
    real: SocketAddr,

    /// The intproxy's id of the connection, which the supervisor closes with the socket. [`None`]
    /// for the DNS server.
    connection: Option<u128>,

    /// The pod's address of the connection, when the intproxy knows it.
    local: Option<SocketAddr>,
}

/// What a `connect` does, see [`Net::connect`].
enum Connect {
    /// Returns the success of a connect that completed in the background, see
    /// [`super::Peer::connect_unreported`].
    Done,

    /// Connects again to the local address of the faked peer. The kernel answers, for example
    /// with `EISCONN` or `EALREADY`, or with the result of a connect in progress.
    Again {
        /// The local address of the faked peer.
        real: SocketAddr,
    },

    /// Connects to the local address of the route of a datagram socket to the same remote address,
    /// which the faked peer takes over, see [`super::SocketState::take_route`].
    Route(Resolved),

    /// Waits for the connect that is still running.
    Wait(Pending<i64>),
}

impl Net {
    /// Asks the intproxy for a connection to the remote address `remote`, of `protocol`. Returns
    /// the errno that the program gets when it fails.
    ///
    /// `hostname` is the name that the remote DNS resolved an IP address from, see the module's
    /// docs.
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
        let hostname = get_hostname_for_ip(fake.ip());
        let response = self
            .request_connection(fake.into(), protocol, hostname)
            .await?;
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
            connection: Some(response.connection_id),
            local,
        })
    }

    /// Returns the local address that the datagrams of `socket` to the remote address `fake` go
    /// to, and asks the intproxy for it the first time, see the module's docs and
    /// [`SocketState::route_to`]. `wait` is how the send waits. The datagrams to a magic
    /// nameserver go to the DNS server.
    ///
    /// [`SocketState::route_to`]: super::SocketState::route_to
    pub(super) async fn route(
        self: &Rc<Self>,
        call: &Call,
        socket: &Socket,
        fake: SocketAddr,
        wait: Wait,
    ) -> CallResult<SocketAddr> {
        let dns = self
            .dns_route(fake)
            .map(|route| route.endpoint(NetProtocol::Datagrams));
        let known = self.update(socket, |state| {
            if let Some(real) = state.route_to(fake) {
                return Some(Ok(real));
            }
            if let Some(real) = dns {
                if let Some(conn_id) = state.add_route(fake, real, None) {
                    self.proxy.notify(OutgoingConnCloseRequest { conn_id });
                }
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

        if dns.is_some() {
            self.admit_dns_client(socket, NetProtocol::Datagrams)?;
        }

        match pending {
            Ok(real) => Ok(real),
            Err(pending) => Ok(wait.run(call, libc::EAGAIN, completed(pending)).await??),
        }
    }

    /// Lets the DNS server answer the queries of `socket`, of `protocol`, see [`DnsClients`].
    /// Binds the socket first when it isn't bound, as the kernel binds it for its first send or
    /// connect, so that the server knows the socket's port before the first query arrives.
    ///
    /// [`DnsClients`]: super::super::dns::DnsClients
    fn admit_dns_client(&self, socket: &Socket, protocol: NetProtocol) -> io::Result<()> {
        let Some(dns) = &self.dns else {
            return Ok(());
        };

        let local = socket.bind_if_unbound()?;
        self.mark_bound(socket.cookie);
        dns.clients.admit(socket.cookie, protocol, local);

        Ok(())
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
                if let Ok(Resolved {
                    connection: Some(conn_id),
                    ..
                }) = result
                {
                    self.proxy.notify(OutgoingConnCloseRequest { conn_id });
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

    /// Takes the program's socket, and connects it to `address` with [`Self::connect_locally`].
    pub(super) async fn take_and_connect_locally(
        &self,
        call: &Call,
        address: &ConnectAddress,
    ) -> CallResult<Option<Response>> {
        if !self.tracking() {
            return Ok(None);
        }

        match call.take_socket_or_continue(None) {
            Some(socket) => self.connect_locally(call, &socket, address).await,
            None => Ok(None),
        }
    }

    /// Executes a connect to `address` that doesn't go through the remote, on a datagram socket
    /// with state, or on a stream that has a faked peer or a connect that is still running. Such a
    /// connect goes to a local address, or has `AF_UNSPEC` or an address that the kernel rejects.
    /// The supervisor executes it, so that the socket's state changes only once the kernel has
    /// connected, or disconnected, the socket. Returns [`None`] for the other sockets, whose
    /// connects continue in the kernel.
    ///
    /// A stream connect may really connect the stream, for example when the stream's connect to
    /// the remote failed in the background, and the kernel's connect to an address that doesn't
    /// answer would block for minutes. So a stream connect waits like the native one, without
    /// blocking the runtime's thread, see [`Socket::connect_waiting`]. A datagram connect, and an
    /// `AF_UNSPEC` disconnect, never block.
    pub(super) async fn connect_locally(
        &self,
        call: &Call,
        socket: &Socket,
        address: &ConnectAddress,
    ) -> CallResult<Option<Response>> {
        let stream = socket.ty == Type::STREAM;
        // A datagram socket with state, for example with routes only, matters too, because an
        // `AF_UNSPEC` disconnect may release its port, and so drop its routes.
        let changes_state = self
            .sockets()
            .by_cookie
            .get(&socket.cookie)
            .is_some_and(|state| state.peer.is_some() || state.connecting.is_some() || !stream);
        if !changes_state {
            return Ok(None);
        }

        let to = address
            .sock_addr()
            .ok_or_else(|| io::Error::from(Errno::EINVAL))?;
        let unspec = address.is_unspec();
        call.ensure_valid()?;

        // The result of an `AF_UNSPEC` disconnect, which never blocks, and the intproxy
        // connections that the disconnect released.
        let disconnected = {
            let mut sockets = self.sockets();
            let Some(state) = sockets.by_cookie.get_mut(&socket.cookie) else {
                return Ok(None);
            };
            if stream
                && state
                    .connecting
                    .as_ref()
                    .is_some_and(Connecting::is_running)
                && !unspec
            {
                return Err(io::Error::from(Errno::EALREADY).into());
            }
            // This connect replaces the one that is still running, see `Self::connect_resolved`.
            state.connecting = None;

            unspec.then(|| {
                let result = socket.sock().connect(&to);
                let released = match &result {
                    // `AF_UNSPEC` releases the port that the kernel bound the socket to for a
                    // send or a connect, but not the one that the program bound it to.
                    Ok(()) => {
                        let unbound = socket.local_addr().is_ok_and(|local| local.port() == 0);
                        state.disconnected(unbound)
                    }
                    Err(..) => Vec::new(),
                };
                (result, released)
            })
        };
        if let Some((result, released)) = disconnected {
            for conn_id in released {
                self.proxy.notify(OutgoingConnCloseRequest { conn_id });
            }
            return Ok(Some(Response::from_result(result.map(|()| 0))));
        }

        let wait = Wait::new(!stream || socket.is_nonblocking(), || {
            socket.sock().write_timeout()
        });
        let result = socket
            .connect_waiting(call, &to, wait, || self.on_local_connect(socket.cookie))
            .await;

        Ok(Some(Response::from_result(result.map(|()| 0))))
    }

    /// Executes a `connect` through the remote, to a magic nameserver, to a local resolver's
    /// socket, or to the program's own listener, and the local connects of the sockets with state,
    /// see the module's docs and [`Self::connect_locally`]. Returns [`None`] for the other
    /// connects, which the kernel then executes, see [`Net::handle`].
    ///
    /// The connects of a `skipped` process stay local, see [`Net::handle`].
    pub(super) async fn connect(
        self: &Rc<Self>,
        call: &Call,
        skipped: bool,
    ) -> CallResult<Option<Response>> {
        let address = call.read_connect_address()?;
        if skipped {
            return self.take_and_connect_locally(call, &address).await;
        }

        if let Some(dns) = &self.dns
            && let Some(resolver) = call.local_resolver(&address)?
        {
            tracing::debug!(
                tid = call.notif.tid,
                ?resolver,
                "a connect to a local resolver"
            );
            return match resolver {
                // The connect fails as if nscd didn't run, so that glibc resolves the names itself.
                LocalResolver::Nscd => {
                    Ok(Some(Response::error(io::Error::from(Errno::ECONNREFUSED))))
                }
                LocalResolver::Resolved => call.connect_varlink(&dns.varlink).await.map(Some),
            };
        }
        if let Some(response) = self.connect_unix_stream(call, &address).await? {
            return Ok(Some(response));
        }

        let Some(fake) = address.ip() else {
            return self.take_and_connect_locally(call, &address).await;
        };

        // With `tcp_ping4_mock`, the supervisor answers the connects to port 7 itself, without
        // connecting, for the health checks of `ping4` over TCP, as the `LD_PRELOAD` layer does.
        let ping = self.setup.experimental().tcp_ping4_mock && fake.addr.port() == 7;
        // A magic nameserver is a loopback address, but its traffic goes to the DNS server, even
        // when the program listens on the nameservers' port itself.
        if !ping
            && self.dns_route(fake.addr).is_none()
            && let Some(listener) = self.own_listener(fake.addr)
            && let Some(socket) = call.take_socket_or_continue(Some(Type::STREAM))
            && socket.accepts(&fake)
        {
            return self
                .connect_own_listener(call, socket, &address, fake.addr, listener)
                .await;
        }

        // Most connects stay local for both socket types, and the supervisor then doesn't take
        // the socket to learn its type.
        let maybe_remote = [NetProtocol::Stream, NetProtocol::Datagrams]
            .into_iter()
            .any(|protocol| {
                self.destination_now(fake.addr, Traffic::Connect(protocol))
                    != Some(Destination::Local)
            });
        if !ping && !maybe_remote {
            return self.take_and_connect_locally(call, &address).await;
        }

        let Some(socket) = call.take_socket(None)? else {
            return Ok(None);
        };
        let protocol = if socket.ty == Type::STREAM {
            NetProtocol::Stream
        } else if socket.ty == Type::DGRAM {
            NetProtocol::Datagrams
        } else {
            return Ok(None);
        };

        if ping {
            return Ok(Some(Response::Return(0)));
        }
        if !socket.accepts(&fake) {
            return Ok(None);
        }

        let fake = fake.addr;
        let stream = protocol == NetProtocol::Stream;
        // The supervisor's own connects decide the result of a connect to the faked peer, which may
        // report a connect that completed in the background (see `Connect::Done`), and of a connect
        // while one of them still runs.
        let supervised = self
            .state(socket.cookie, |state| {
                let to_peer = state.peer.is_some_and(|peer| peer.remote == fake);
                let running = state
                    .connecting
                    .as_ref()
                    .is_some_and(Connecting::is_running);
                Some(to_peer || running)
            })
            .unwrap_or(false);
        if stream
            && !supervised
            && (is_connected_or_listening(&socket.sock())? || socket.is_connecting()?)
        {
            return Ok(None);
        }

        // In the kernel, only a blocking stream connect waits, until `SO_SNDTIMEO` expires.
        let wait = Wait::new(!stream || socket.is_nonblocking(), || {
            socket.sock().write_timeout()
        });

        // No connect runs while the hostnames of the filter resolve, so a timeout that expires
        // meanwhile fails the connect with `ETIMEDOUT`, like an unanswered SYN, rather than with
        // the `EINPROGRESS` of a connect that goes on in the background.
        let destination = self
            .destination(
                call,
                fake,
                Traffic::Connect(protocol),
                wait,
                libc::ETIMEDOUT,
            )
            .await?;
        match destination {
            Destination::Remote => {}
            Destination::Local => return self.connect_locally(call, &socket, &address).await,
            Destination::LocalByName { hostname: name } => {
                let result = self.connect_by_name(call, &socket, fake, &name, wait).await;
                return Ok(Some(Response::from_result(result)));
            }
            // The DNS server needs no intproxy request, so the supervisor connects the socket to
            // the server's endpoint right away, and a blocking call waits for the connection as a
            // native `connect` does.
            Destination::Dns(route) => {
                self.update(&socket, |state| match &state.connecting {
                    Some(connecting) if stream && connecting.is_running() => {
                        Err(io::Error::from(Errno::EALREADY))
                    }
                    _ => Ok(()),
                })?;
                self.admit_dns_client(&socket, protocol)?;

                let resolved = Resolved {
                    real: route.endpoint(protocol),
                    connection: None,
                    local: None,
                };
                let result = self.connect_resolved(&socket, fake, None, Ok(resolved), false);

                let result = match result {
                    Err(libc::EINPROGRESS) if wait.is_blocking() => {
                        let to = sys::sockaddr_for(route.endpoint(protocol), socket.family);
                        socket
                            .connect_waiting(call, &to, wait, || {})
                            .await
                            .map(|()| 0)
                    }
                    result => result.map_err(|error| io::Error::from_raw_os_error(error).into()),
                };
                return Ok(Some(Response::from_result(result)));
            }
        }

        let next = self.update(&socket, |state| {
            match &state.connecting {
                Some(connecting) if connecting.to == fake => {
                    return Ok(Connect::Wait(connecting.pending.clone()));
                }
                Some(connecting) if stream && connecting.is_running() => {
                    return Err(io::Error::from(Errno::EALREADY));
                }
                _ => {}
            }

            if let Some(peer) = &mut state.peer
                && peer.remote == fake
                && let Some(real) = peer.real
            {
                if mem::take(&mut peer.connect_unreported) {
                    return Ok(Connect::Done);
                }
                // This connect replaces the one that is still running, see
                // `Self::connect_resolved`.
                state.connecting = None;
                return Ok(Connect::Again { real });
            }

            if let Some(route) = state.take_route(fake) {
                return Ok(Connect::Route(Resolved {
                    real: route.real,
                    connection: route.connection,
                    local: None,
                }));
            }

            state.connects += 1;
            let id = state.connects;
            let blocking = stream && wait.is_blocking();
            let pending = self.spawn_connect(&socket, fake, protocol, id, blocking)?;
            state.connecting = Some(Connecting {
                to: fake,
                id,
                pending: pending.clone(),
            });
            Ok(Connect::Wait(pending))
        });

        let result = match next? {
            Connect::Done => Ok(0),
            Connect::Again { real } => {
                let to = sys::sockaddr_for(real, socket.family);
                socket
                    .connect_waiting(call, &to, wait, || {})
                    .await
                    .map(|()| 0)
            }
            Connect::Route(resolved) => self
                .connect_resolved(&socket, fake, None, Ok(resolved), false)
                .map_err(|errno| io::Error::from_raw_os_error(errno).into()),
            Connect::Wait(pending) => {
                let result = wait
                    .run(call, libc::EINPROGRESS, completed(pending))
                    .await?;
                self.update(&socket, |state| {
                    if let Some(peer) = &mut state.peer {
                        peer.connect_unreported = false;
                    }
                });

                result.map_err(CallError::from)
            }
        };

        Ok(Some(Response::from_result(result)))
    }

    /// Starts the connect `id` of `socket` to `fake` in the background, see [`Self::connect`].
    /// When `blocking` is set, the task waits until the kernel has connected the socket, see
    /// [`Self::finish_connect`]. The task keeps a copy of the socket until it ends.
    fn spawn_connect(
        self: &Rc<Self>,
        socket: &Socket,
        fake: SocketAddr,
        protocol: NetProtocol,
        id: u64,
        blocking: bool,
    ) -> io::Result<Pending<i64>> {
        let socket = socket.try_clone()?;
        let (tx, rx) = watch::channel(None);
        let net = self.clone();
        tokio::task::spawn_local(async move {
            let result = net
                .finish_connect(&socket, fake, protocol, id, blocking)
                .await;
            let _ = tx.send(Some(result));
        });

        Ok(rx)
    }

    /// The task of [`Self::spawn_connect`]: asks the intproxy, and connects the socket, see
    /// [`Self::connect_resolved`]. When `blocking` is set, waits until the kernel has connected
    /// the socket, for the program's blocking call, see [`Self::await_connected`].
    async fn finish_connect(
        &self,
        socket: &Socket,
        fake: SocketAddr,
        protocol: NetProtocol,
        id: u64,
        blocking: bool,
    ) -> Result<i64, i32> {
        let resolved = self.resolve_remotely(fake, protocol).await;
        let real = resolved.as_ref().ok().map(|resolved| resolved.real);
        let result = self.connect_resolved(socket, fake, Some(id), resolved, blocking);

        match (result, real) {
            (Err(libc::EINPROGRESS), Some(real)) if blocking => {
                self.await_connected(socket, real, id).await
            }
            (result, _) => result,
        }
    }

    /// Waits until the kernel has connected the stream `socket` to `real`, for the connect `id`
    /// that runs in the background for a blocking call, see [`Self::connect_resolved`]. Returns the
    /// result of the connect, which the kernel gives to a `connect` once the socket is writable.
    async fn await_connected(
        &self,
        socket: &Socket,
        real: SocketAddr,
        id: u64,
    ) -> Result<i64, i32> {
        let to = sys::sockaddr_for(real, socket.family);

        loop {
            if let Err(error) = wait_ready(socket.fd.as_fd(), Interest::WRITABLE).await {
                return Err(error.raw_os_error().unwrap_or(libc::EIO));
            }

            let (result, released) = {
                let mut sockets = self.sockets();
                let state = sockets
                    .by_cookie
                    .get_mut(&socket.cookie)
                    .filter(|state| state.connecting.as_ref().is_some_and(|c| c.id == id));
                // An `AF_UNSPEC` disconnect reset the connect, see `Self::connect_resolved`.
                let Some(state) = state else {
                    return Err(libc::ECONNRESET);
                };
                let result = socket.connect_nonblocking(&to);
                if let Err(error) = &result
                    && matches!(
                        error.raw_os_error(),
                        Some(libc::EINPROGRESS | libc::EALREADY)
                    )
                {
                    continue;
                }

                state.connecting = None;
                let released = match result {
                    Ok(()) => {
                        if let Some(peer) = &mut state.peer {
                            peer.connect_unreported = true;
                        }
                        None
                    }
                    // The socket isn't connected, so it has no peer.
                    Err(..) => state.take_peer(),
                };
                (result, released)
            };

            if let Some(conn_id) = released {
                self.proxy.notify(OutgoingConnCloseRequest { conn_id });
            }

            return result
                .map(|()| 0)
                .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO));
        }
    }

    /// Connects `socket` to the local address of `fake`, and updates the socket's state, unless a
    /// later connect on the socket superseded the connect `id`. Returns the result of the kernel's
    /// `connect`, which doesn't block, see [`Socket::connect_nonblocking`].
    ///
    /// A stream connect may return `EINPROGRESS`, for example when the listener of the intproxy
    /// or of the DNS server has a full backlog, and a blocking call then waits for the connect.
    /// When `blocking` is set, the connect runs in the background for a blocking call, and stays
    /// in [`super::SocketState::connecting`] until [`Self::await_connected`] is done.
    ///
    /// `id` is [`None`] for a connect that the program's call runs itself rather than in the
    /// background. Such a connect replaces the connect that is still running, and its call
    /// returns the result, see [`super::Peer::connect_unreported`].
    ///
    /// A superseded datagram connect returns 0 and changes nothing, because in the kernel it
    /// would have completed before the later connect, and the later connect decides where the
    /// socket is connected. Only an `AF_UNSPEC` disconnect supersedes a stream connect, and the
    /// superseded stream connect fails with `ECONNRESET`, because the disconnect resets the
    /// kernel's connect in progress.
    fn connect_resolved(
        &self,
        socket: &Socket,
        fake: SocketAddr,
        id: Option<u64>,
        resolved: Result<Resolved, i32>,
        blocking: bool,
    ) -> Result<i64, i32> {
        let stream = socket.ty == Type::STREAM;
        let close = |resolved: &Resolved| {
            if let Some(conn_id) = resolved.connection {
                self.proxy.notify(OutgoingConnCloseRequest { conn_id });
            }
        };

        let (done, released) = {
            // The kernel's connect follows the check of `connecting` with no await in between, so
            // that a later connect on the socket can't happen between the two.
            let mut sockets = self.sockets();
            let state = sockets.by_cookie.get_mut(&socket.cookie).filter(|state| {
                id.is_none_or(|id| state.connecting.as_ref().is_some_and(|c| c.id == id))
            });
            let Some(state) = state else {
                if let Ok(resolved) = &resolved {
                    close(resolved);
                }
                return if stream { Err(libc::ECONNRESET) } else { Ok(0) };
            };

            let connecting = state.connecting.take();
            let resolved = resolved?;
            let to = sys::sockaddr_for(resolved.real, socket.family);
            let done = match socket.connect_nonblocking(&to) {
                Ok(()) => true,
                // The kernel returns `EALREADY` when the call is restarted after it has ended
                // because the thread wanted attention.
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::EINPROGRESS | libc::EALREADY)
                    ) =>
                {
                    false
                }
                Err(error) => {
                    close(&resolved);
                    return Err(error.raw_os_error().unwrap_or(libc::EIO));
                }
            };
            if !done && blocking && id.is_some() {
                state.connecting = connecting;
            }

            let released = state.take_peer();
            state.peer = Some(Peer {
                remote: fake,
                real: Some(resolved.real),
                local: resolved.local,
                connection: resolved.connection,
                // The supervisor knows whether the program's call returns the result of a connect
                // in the background only once the call has waited, so `Net::connect` clears this
                // flag after the wait.
                connect_unreported: done && id.is_some() && stream,
            });
            state.sources.insert(resolved.real, fake);
            state.connections.extend(resolved.connection);
            // The kernel binds a socket that it connects, or starts to connect.
            sockets.mark_bound(socket.cookie);
            (done, released)
        };

        if let Some(conn_id) = released {
            self.proxy.notify(OutgoingConnCloseRequest { conn_id });
        }

        if done { Ok(0) } else { Err(libc::EINPROGRESS) }
    }

    /// Connects the socket to the address that the local resolver gives for `name`, in place of
    /// `fake`, which the remote DNS resolved from `name`, see [`Destination::LocalByName`]. Fails
    /// with `EHOSTUNREACH` when `name` has no local address that the socket can connect to.
    ///
    /// The local resolution, and a blocking stream connect, wait as `wait` says. The connection
    /// isn't a remote one, so the supervisor fakes no address of the socket, and neither does the
    /// `LD_PRELOAD` layer.
    async fn connect_by_name(
        &self,
        call: &Call,
        socket: &Socket,
        fake: SocketAddr,
        name: &str,
        wait: Wait,
    ) -> CallResult<i64> {
        let lookup = tokio::net::lookup_host((name, fake.port()));
        // The lookup waits like the resolution of the filter's hostnames, see `Self::connect`.
        let resolved: Vec<SocketAddr> = match wait.run(call, libc::ETIMEDOUT, lookup).await? {
            Ok(resolved) => resolved.map(sys::unmap).collect(),
            Err(error) => {
                tracing::debug!(name, %error, "a hostname that the remote resolved didn't resolve locally");
                Vec::new()
            }
        };

        // An IPv6 socket connects to an IPv4 address through its IPv4-mapped one.
        let local = resolved
            .iter()
            .find(|local| local.is_ipv4() == (socket.family == libc::AF_INET))
            .or_else(|| resolved.first().filter(|_| socket.family == libc::AF_INET6))
            .copied()
            .ok_or_else(|| io::Error::from(Errno::EHOSTUNREACH))?;
        tracing::info!(
            %fake,
            %local,
            name,
            "a local connection to an address that the remote resolved goes to the local address of its name"
        );

        // As in `Self::connect_locally`, this connect replaces the one that is still running, and
        // `Self::on_local_connect` drops the faked peer once the kernel connects the socket
        // elsewhere.
        self.update_existing(socket.cookie, |state| {
            let Some(state) = state else {
                return Ok(());
            };
            if socket.ty == Type::STREAM
                && state
                    .connecting
                    .as_ref()
                    .is_some_and(Connecting::is_running)
            {
                return Err(io::Error::from(Errno::EALREADY));
            }
            state.connecting = None;
            Ok(())
        })?;

        let to = sys::sockaddr_for(local, socket.family);

        socket
            .connect_waiting(call, &to, wait, || self.on_local_connect(socket.cookie))
            .await
            .map(|()| 0)
    }
}

/// The connects of the program's sockets to the machine's local resolvers.
impl Call {
    /// The local resolver whose Unix socket the `connect` to `address` goes to, if any.
    fn local_resolver(&self, address: &ConnectAddress) -> CallResult<Option<LocalResolver>> {
        self.ensure_valid()?;

        Ok(match address.unix() {
            Some(UnixAddr::Pathname(path)) => LocalResolver::of(path.as_os_str().as_bytes()),
            _ => None,
        })
    }

    /// Connects the program's socket, which connects to systemd-resolved, to the DNS server's
    /// varlink endpoint at `endpoint` instead, see [`super::super::dns`].
    ///
    /// The connect runs on the blocking pool, because only the runtime's thread accepts the
    /// connections of the endpoint, see [`unix::connect_on_pool`].
    async fn connect_varlink(&self, endpoint: &SockAddr) -> CallResult<Response> {
        let fd = self.take_fd(self.arg(0) as RawFd)?;
        let result = unix::connect_on_pool(fd, endpoint.clone()).await;

        Ok(Response::from_result(result.map(|()| 0)))
    }
}
