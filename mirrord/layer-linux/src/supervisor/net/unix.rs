//! The Unix streams that `feature.network.outgoing.unix_streams` sends through the remote.
//!
//! A `connect` of a Unix stream or sequenced-packet socket to a path or an abstract name that
//! `unix_streams` matches goes to the local address that the intproxy gives for it, and the remote
//! connects to the path in the target, as in the `LD_PRELOAD` layer. The supervisor matches the
//! path as the program gives it, like the `LD_PRELOAD` layer, so a relative path is sent as it is.
//! As in the `LD_PRELOAD` layer, only a socket that isn't connected or listening connects through
//! the remote. The kernel executes the connects of the other sockets, and fails them after it has
//! looked the path up on the machine.
//!
//! The call waits for the intproxy's request like a stream `connect` to a remote IP address does
//! (see [`super::Wait`]): when the thread wants attention, the call ends, and the restarted call
//! sends a new request. The intproxy's connection of the abandoned request is closed once its
//! response has arrived, see [`super::super::proxy`]. When `SO_SNDTIMEO` expires during the
//! request, the call fails with `EAGAIN`, like a native connect that waits for room in the
//! listener's backlog.
//!
//! The supervisor then connects the program's socket to the intproxy's listener, see
//! [`connect_on_pool`]. Whatever the result, the supervisor then releases the intproxy's
//! connection (`OutgoingConnCloseRequest`), because it keeps no state of Unix sockets that could
//! release the connection when the program closes the socket (see below). The intproxy still
//! forwards the connection that the program has made: its interceptor accepts the connection from
//! the listener's backlog after the release.
//!
//! # Differences from the `LD_PRELOAD` layer
//!
//! - `getpeername` returns the path of the intproxy's listener rather than the remote path,
//!   because the supervisor keeps no state of Unix sockets: `sock_diag` doesn't report their
//!   destruction (see [`super::super::sockdiag`]), so their states would never be torn down.
//! - The connects of Unix datagram sockets continue in the kernel, because the intproxy serves no
//!   Unix datagram sockets.

use std::{
    io,
    os::fd::{OwnedFd, RawFd},
};

use mirrord_intproxy_protocol::{NetProtocol, OutgoingConnCloseRequest};
use mirrord_protocol::outgoing::{SocketAddress, UnixAddr};
use socket2::{Domain, SockAddr, SockRef, Type};

use super::{
    super::{Call, notify::Response},
    ConnectAddress, Net, Wait, is_connected_or_listening,
};
use crate::supervisor::{CallResult, blocking};

impl Net {
    /// Executes a `connect` of a Unix stream to the `address` that `unix_streams` selects, see the
    /// module's docs. Returns [`None`] for the other connects.
    pub(super) async fn connect_unix_stream(
        &self,
        call: &Call,
        address: &ConnectAddress,
    ) -> CallResult<Option<Response>> {
        let selected = self.setup.remote_unix_streams();
        if selected.is_empty() {
            return Ok(None);
        }

        let Some(remote) = address.unix() else {
            return Ok(None);
        };
        let name = match &remote {
            UnixAddr::Pathname(path) => path.to_string_lossy(),
            UnixAddr::Abstract(name) => String::from_utf8_lossy(name),
            UnixAddr::Unnamed => return Ok(None),
        }
        .into_owned();
        if !selected.is_match(&name) {
            return Ok(None);
        }

        let fd = match call.take_fd(call.arg(0) as RawFd) {
            Ok(fd) => fd,
            Err(error) if error.raw_os_error() == Some(libc::EBADF) => return Ok(None),
            Err(error) => return Err(error),
        };
        let sock = SockRef::from(&fd);
        let ty = sock.r#type()?;
        let protocol = if ty == Type::STREAM {
            NetProtocol::Stream
        } else if ty == Type::SEQPACKET {
            NetProtocol::Seqpacket
        } else {
            return Ok(None);
        };
        // The kernel fails the connect of a socket of another family.
        if sock.domain()? != Domain::UNIX {
            return Ok(None);
        }
        if is_connected_or_listening(&sock)? {
            return Ok(None);
        }

        let wait = Wait::new(sock.nonblocking()?, || sock.write_timeout());
        let request = self.request_connection(SocketAddress::Unix(remote), protocol, None);
        let response = match wait.run(call, libc::EAGAIN, request).await? {
            Ok(response) => response,
            Err(errno) => return Err(io::Error::from_raw_os_error(errno).into()),
        };

        let conn_id = response.connection_id;
        let result = match SockAddr::try_from(response.layer_address) {
            Ok(layer_address) if layer_address.is_unix() => {
                tracing::info!(
                    remote = %name,
                    conn_id,
                    ?protocol,
                    "outgoing Unix connection through the remote"
                );
                connect_on_pool(fd, layer_address).await
            }
            _ => Err(io::Error::from_raw_os_error(libc::ECONNREFUSED)),
        };
        self.proxy.notify(OutgoingConnCloseRequest { conn_id });

        Ok(Some(Response::from_result(result.map(|()| 0))))
    }
}

/// Connects the program's socket `fd` to the Unix socket at `to` on the blocking pool, because the
/// connect of a blocking Unix socket waits while the listener's backlog is full.
pub(super) async fn connect_on_pool(fd: OwnedFd, to: SockAddr) -> io::Result<()> {
    blocking(move || SockRef::from(&fd).connect(&to)).await
}
