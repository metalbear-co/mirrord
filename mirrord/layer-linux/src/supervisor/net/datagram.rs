//! The datagram sends to the remote, and the receives on the sockets that talk to it.
//!
//! The supervisor executes `sendto`, `sendmsg` and `sendmmsg` to a remote address itself, and
//! sends the datagrams to the address's route (see [`Net::route`]). It also executes `recvfrom`,
//! `recvmsg` and `recvmmsg` that ask for the source on the datagram sockets that may receive from
//! the remote (see [`Net::receiving_socket`]), to put the remote address in place of the
//! intproxy's as the source of the datagrams. Both the sends and the receives wait like the native
//! calls, see [`super::Wait`]. The supervisor treats the datagrams to a magic nameserver the same
//! way: they go to the DNS server, and their replies come from the magic nameserver, see
//! [`super::super::dns`].

use std::{
    io::{self, IoSlice},
    mem,
    net::SocketAddr,
    os::fd::{AsFd, AsRawFd},
    rc::Rc,
    time::{Duration, Instant},
};

use itertools::Itertools;
use mirrord_intproxy_protocol::NetProtocol;
use nix::errno::Errno;
use socket2::{MsgHdr, Type};
use tokio::io::Interest;

use super::{
    super::{
        Call,
        memory::{Segments, UIO_MAXIOV, scatter, total_len},
        notify::Response,
        wait::wait_ready,
    },
    Net, RawSockaddr, Socket, Wait,
    selection::{Destination, Traffic},
};
use crate::supervisor::{CallError, CallResult};
use crate::sys;

/// The maximum number of bytes of a datagram that the supervisor copies from or to the program,
/// which is the size of the largest UDP datagram.
const MAX_DATAGRAM: usize = 64 * 1024;

/// The maximum number of bytes of control messages that the supervisor copies from or to the
/// program.
const MAX_CONTROL: usize = 64 * 1024;

/// A message to send, read from the program's `msghdr`. The caller reads the destination address
/// (`msg_name`) itself.
struct Message {
    data: Vec<u8>,
    control: Vec<u8>,
}

/// A message that the supervisor received for the program.
struct Received {
    /// The syscall's result, which is larger than `data` with `MSG_TRUNC`.
    ret: i64,
    data: Vec<u8>,
    from: Option<SocketAddr>,
    control: Vec<u8>,
    flags: i32,
}

impl Net {
    /// Checks the destination of a send. Returns the socket, the remote address and how the send
    /// waits, when the supervisor executes the send.
    async fn send_target(
        &self,
        call: &Call,
        dest: Option<RawSockaddr>,
        flags: i32,
    ) -> CallResult<Option<(Socket, SocketAddr, Wait)>> {
        let Some(dest) = dest else {
            return Ok(None);
        };

        // A stream send with `MSG_FASTOPEN` connects, see below.
        let traffic = if flags & libc::MSG_FASTOPEN != 0 {
            Traffic::Connect(NetProtocol::Stream)
        } else {
            Traffic::SendTo
        };
        if self
            .destination_now(dest.addr, traffic)
            .is_some_and(|destination| destination.is_local())
        {
            return Ok(None);
        }

        let Some(socket) = call.take_socket(None)? else {
            return Ok(None);
        };
        if socket.ty == Type::STREAM {
            self.reject_remote_fastopen(call, &socket, dest.addr, flags)
                .await?;
            return Ok(None);
        }
        if socket.ty != Type::DGRAM || !socket.accepts(&dest) {
            return Ok(None);
        }

        let wait = socket.send_wait(flags);
        let routed = self
            .state(socket.cookie, |state| state.route_to(dest.addr))
            .is_some();
        if !routed {
            let destination = self
                .destination(call, dest.addr, Traffic::SendTo, wait, libc::EAGAIN)
                .await?;
            if destination.is_local() {
                return Ok(None);
            }
        }

        Ok(Some((socket, dest.addr, wait)))
    }

    /// Fails a send on a stream socket with `MSG_FASTOPEN` to a remote address or to a magic
    /// nameserver `dest`, because the kernel would connect the socket to the address directly,
    /// without the intproxy or the DNS server. Without `MSG_FASTOPEN`, a stream send ignores its
    /// address.
    async fn reject_remote_fastopen(
        &self,
        call: &Call,
        socket: &Socket,
        dest: SocketAddr,
        flags: i32,
    ) -> CallResult<()> {
        if flags & libc::MSG_FASTOPEN == 0 {
            return Ok(());
        }

        let wait = socket.send_wait(flags);
        let destination = self
            .destination(
                call,
                dest,
                Traffic::Connect(NetProtocol::Stream),
                wait,
                libc::EAGAIN,
            )
            .await?;
        if !destination.is_local() {
            return Err(io::Error::from(Errno::EOPNOTSUPP).into());
        }

        Ok(())
    }

    /// Executes a `sendto` to a remote address or to a magic nameserver, see the module's docs.
    /// Returns [`None`] for the other sends, which the kernel then executes, see [`Net::handle`].
    pub(super) async fn sendto(self: &Rc<Self>, call: &Call) -> CallResult<Option<Response>> {
        let flags = call.arg(3) as i32;
        let dest = call.read_sockaddr(call.arg(4), call.arg(5))?;
        let Some((socket, fake, wait)) = self.send_target(call, dest, flags).await? else {
            return Ok(None);
        };

        let data = call
            .mem
            .read(call.arg(1), (call.arg(2) as usize).min(MAX_DATAGRAM))?;
        call.ensure_valid()?;

        let real = self.route(call, &socket, fake, wait).await?;
        let result = call
            .send_one(&socket, Some(real), &data, &[], flags, wait)
            .await;

        self.mark_bound_by_send(&socket, result.is_ok());

        Ok(Some(Response::from_result(result)))
    }

    /// Executes a `sendmsg` to a remote address or to a magic nameserver, see the module's docs.
    /// Returns [`None`] for the other sends, which the kernel then executes, see [`Net::handle`].
    pub(super) async fn sendmsg(self: &Rc<Self>, call: &Call) -> CallResult<Option<Response>> {
        let flags = call.arg(2) as i32;
        let hdr: libc::msghdr = call.mem.read_value(call.arg(1))?;
        let dest = call.read_sockaddr(hdr.msg_name as u64, u64::from(hdr.msg_namelen))?;
        let Some((socket, fake, wait)) = self.send_target(call, dest, flags).await? else {
            return Ok(None);
        };

        let Message { data, control, .. } = call.read_msghdr(&hdr)?;
        call.ensure_valid()?;

        let real = self.route(call, &socket, fake, wait).await?;
        let result = call
            .send_one(&socket, Some(real), &data, &control, flags, wait)
            .await;

        self.mark_bound_by_send(&socket, result.is_ok());

        Ok(Some(Response::from_result(result)))
    }

    /// Executes a `sendmmsg` on a datagram socket when one of its messages may go to a remote
    /// address or to a magic nameserver, see the module's docs. Returns [`None`] for the other
    /// calls, which the kernel then executes, see [`Net::handle`].
    pub(super) async fn sendmmsg(self: &Rc<Self>, call: &Call) -> CallResult<Option<Response>> {
        let base = call.arg(1);
        let count = (call.arg(2) as usize).min(UIO_MAXIOV);
        let flags = call.arg(3) as i32;
        let entry = |index: usize| base + (index * mem::size_of::<libc::mmsghdr>()) as u64;

        // The supervisor reads only the headers before it decides whether it executes the call. As
        // in the kernel, the reading stops at the first message that can't be read.
        let traffic = if flags & libc::MSG_FASTOPEN != 0 {
            Traffic::Connect(NetProtocol::Stream)
        } else {
            Traffic::SendTo
        };
        let mut headers = Vec::with_capacity(count);
        let mut maybe_remote = None;
        for (index, hdr) in call.read_mmsghdrs(base, count)?.into_iter().enumerate() {
            let header = call
                .read_sockaddr(hdr.msg_name as u64, u64::from(hdr.msg_namelen))
                .map(|name| (hdr, name));
            match header {
                Ok((hdr, name)) => {
                    if maybe_remote.is_none()
                        && let Some(name) = name
                        && self
                            .destination_now(name.addr, traffic)
                            .is_none_or(|destination| !destination.is_local())
                    {
                        maybe_remote = Some(name.addr);
                    }
                    headers.push((hdr, name));
                }
                Err(error) if index == 0 => return Err(error),
                Err(..) => break,
            }
        }

        let Some(maybe_remote) = maybe_remote else {
            return Ok(None);
        };
        let Some(socket) = call.take_socket(None)? else {
            return Ok(None);
        };
        if socket.ty == Type::STREAM {
            self.reject_remote_fastopen(call, &socket, maybe_remote, flags)
                .await?;
            return Ok(None);
        }
        if socket.ty != Type::DGRAM {
            return Ok(None);
        }

        // The whole call has one deadline, as in the kernel.
        let wait = socket.send_wait(flags);
        let mut sent = 0;

        // The supervisor executes the whole batch and decides where each message goes, in order,
        // because a message that goes through the remote may follow a message that the outgoing
        // filter keeps local, possibly only after the supervisor has resolved a hostname.
        for (index, (hdr, name)) in headers.iter().enumerate() {
            let result = async {
                let message = call.read_msghdr(hdr)?;
                call.ensure_valid()?;

                let dest = match *name {
                    Some(name) if socket.accepts(&name) => {
                        let routed = self.state(socket.cookie, |state| state.route_to(name.addr));
                        let real = match routed {
                            Some(real) => real,
                            None => match self
                                .destination(call, name.addr, Traffic::SendTo, wait, libc::EAGAIN)
                                .await?
                            {
                                Destination::Remote | Destination::Dns(..) => {
                                    self.route(call, &socket, name.addr, wait).await?
                                }
                                Destination::Local | Destination::LocalByName { .. } => name.addr,
                            },
                        };
                        Some(real)
                    }
                    other => other.map(|name| name.addr),
                };

                call.send_one(&socket, dest, &message.data, &message.control, flags, wait)
                    .await
            }
            .await;

            // As in the kernel, when the supervisor can't write a message's length, the batch ends
            // as if the send had failed, although the message was sent.
            let written = match result {
                Ok(len) => {
                    call.ensure_valid()?;
                    let len_addr = entry(index) + mem::offset_of!(libc::mmsghdr, msg_len) as u64;
                    call.mem
                        .write_value(len_addr, &(len as u32))
                        .map_err(CallError::from)
                }
                Err(error) => Err(error),
            };

            match written {
                Ok(()) => sent += 1,
                // When the batch is interrupted, or fails, after a message has been sent, the call
                // returns the number of messages sent, as `sendmmsg` does in the kernel.
                Err(..) if sent > 0 => break,
                Err(error) => {
                    self.mark_bound_by_send(&socket, false);
                    return Err(error);
                }
            }
        }

        self.mark_bound_by_send(&socket, sent > 0);

        Ok(Some(Response::Return(sent)))
    }

    /// Records that a send bound `socket`, see [`Sockets::mark_bound`]: a send that succeeded
    /// (`sent`), or a send that failed after the kernel bound the socket. The kernel binds an
    /// unbound socket before it checks the datagram, so a send that fails, for example with
    /// `EMSGSIZE`, leaves the socket bound too. Without this record, the socket's state would stay
    /// after the socket is destroyed, when the supervisor reads the live sockets from `/proc/net`,
    /// see [`Sockets::resync`].
    ///
    /// [`Sockets::mark_bound`]: super::Sockets::mark_bound
    /// [`Sockets::resync`]: super::Sockets::resync
    fn mark_bound_by_send(&self, socket: &Socket, sent: bool) {
        if sent || socket.local_addr().is_ok_and(|local| local.port() != 0) {
            self.mark_bound(socket.cookie);
        }
    }

    /// Returns the program's socket of a receive, when the supervisor executes the receive: on a
    /// datagram socket that may receive datagrams from the local address of a remote address, so
    /// that the supervisor can fake their source, see [`Self::fake_source`].
    ///
    /// The supervisor can't take over a receive that already waits in the kernel, so it executes
    /// the receives of every unconnected datagram socket, even before the socket has a route,
    /// because another thread may create a route while the receive waits. A socket that the kernel
    /// connected to an address that isn't the local address of a remote address receives only from
    /// that address, so its receives continue in the kernel.
    fn receiving_socket(&self, call: &Call, flags: i32) -> Option<Socket> {
        // The error queue carries no data of the peer, and a receive from it never blocks.
        if flags & libc::MSG_ERRQUEUE != 0 {
            return None;
        }

        let socket = call.take_socket_or_continue(Some(Type::DGRAM))?;

        let talks_to_remote = self
            .sockets()
            .by_cookie
            .get(&socket.cookie)
            .is_some_and(|state| !state.sources.is_empty());
        if !talks_to_remote && socket.sock().peer_addr().is_ok() {
            return None;
        }

        Some(socket)
    }

    /// The source of a datagram that the socket with `cookie` received from `from`: the remote
    /// address that `from` stands for, when `from` is the local address of a remote address, see
    /// [`SocketState::sources`]. The supervisor looks the source up only after it has received the
    /// datagram, so that it also finds the routes that were created while the receive waited.
    ///
    /// [`SocketState::sources`]: super::SocketState::sources
    fn fake_source(&self, cookie: u64, from: SocketAddr) -> SocketAddr {
        self.state(cookie, |state| state.sources.get(&from).copied())
            .unwrap_or(from)
    }

    /// Executes a `recvfrom` on a socket that may receive datagrams from the remote, see
    /// [`Self::receiving_socket`]. Returns [`None`] for the other receives, which the kernel then
    /// executes, see [`Net::handle`].
    pub(super) async fn recvfrom(&self, call: &Call) -> CallResult<Option<Response>> {
        let buf = call.arg(1);
        let len = (call.arg(2) as usize).min(MAX_DATAGRAM);
        let flags = call.arg(3) as i32;
        let addr = call.arg(4);
        let addrlen = call.arg(5);
        let Some(socket) = self.receiving_socket(call, flags) else {
            return Ok(None);
        };

        let wait = socket.recv_wait(flags);
        let received = call.recv_one(&socket, len, 0, flags, Some(wait)).await?;

        call.ensure_valid()?;
        call.mem.write(buf, &received.data)?;
        let from = received
            .from
            .map(|from| sys::encode_sockaddr(self.fake_source(socket.cookie, from), socket.family));
        call.mem
            .write_sockaddr(addr, addrlen, &from.unwrap_or_default())?;

        Ok(Some(Response::Return(received.ret)))
    }

    /// Executes a `recvmsg` that asks for the source on a socket that may receive datagrams from
    /// the remote, see [`Self::receiving_socket`]. Returns [`None`] for the other receives, which
    /// the kernel then executes, see [`Net::handle`].
    pub(super) async fn recvmsg(&self, call: &Call) -> CallResult<Option<Response>> {
        let flags = call.arg(2) as i32;
        // When the supervisor can't read the header, the kernel reports the error.
        let hdr = match call.mem.read_value::<libc::msghdr>(call.arg(1)) {
            Ok(hdr) if !hdr.msg_name.is_null() => hdr,
            _ => return Ok(None),
        };
        let Some(socket) = self.receiving_socket(call, flags) else {
            return Ok(None);
        };
        let (iovs, len, control_len) = call.read_recv_msghdr(&hdr)?;

        let wait = socket.recv_wait(flags);
        let received = call
            .recv_one(&socket, len, control_len, flags, Some(wait))
            .await?;

        call.ensure_valid()?;
        let from = received
            .from
            .map(|from| self.fake_source(socket.cookie, from));
        call.write_msghdr(
            call.arg(1),
            hdr,
            &iovs,
            &received,
            from,
            socket.family,
            false,
        )?;

        Ok(Some(Response::Return(received.ret)))
    }

    /// Emulates `recvmmsg` like the kernel. Each message waits like a `recvmsg` with the call's
    /// flags, but with `MSG_WAITFORONE`, only the first message waits. The supervisor checks the
    /// timeout argument only after each message, so a blocking call without `MSG_WAITFORONE` waits
    /// for all the messages unless the timeout has expired. The supervisor then writes the time
    /// left back to the timeout.
    ///
    /// Returns [`None`] for the receives that don't ask for the source, or whose socket can't
    /// receive datagrams from the remote (see [`Self::receiving_socket`]), which the kernel then
    /// executes, see [`Net::handle`].
    pub(super) async fn recvmmsg(&self, call: &Call) -> CallResult<Option<Response>> {
        let base = call.arg(1);
        let count = (call.arg(2) as usize).min(UIO_MAXIOV);
        let flags = call.arg(3) as i32;
        let timeout_addr = call.arg(4);
        let entry = |index: usize| base + (index * mem::size_of::<libc::mmsghdr>()) as u64;

        let Ok(headers) = call.read_mmsghdrs(base, count) else {
            return Ok(None);
        };
        if !headers.iter().any(|hdr| !hdr.msg_name.is_null()) {
            return Ok(None);
        }
        let Some(socket) = self.receiving_socket(call, flags) else {
            return Ok(None);
        };

        // The kernel reads the timeout before it receives anything, and so does the supervisor.
        let timeout = if timeout_addr == 0 {
            None
        } else {
            let timeout: libc::timespec = call.mem.read_value(timeout_addr)?;
            let valid = timeout.tv_sec >= 0 && (0..1_000_000_000).contains(&timeout.tv_nsec);
            if !valid {
                return Err(io::Error::from(Errno::EINVAL).into());
            }
            Some(Duration::new(timeout.tv_sec as u64, timeout.tv_nsec as u32))
        };
        let started = Instant::now();
        let mut left = timeout;

        // As in the kernel, each message that waits gets the whole `SO_RCVTIMEO`.
        let nonblocking = flags & libc::MSG_DONTWAIT != 0 || socket.is_nonblocking();
        let rcv_timeout = if nonblocking {
            None
        } else {
            socket.sock().read_timeout().ok().flatten()
        };

        let mut received_count = 0;
        for (index, hdr) in headers.into_iter().enumerate() {
            let addr = entry(index);
            let (iovs, len, control_len) = match call.read_recv_msghdr(&hdr) {
                Ok(message) => message,
                Err(error) if index == 0 => return Err(error),
                Err(..) => break,
            };

            let waits = index == 0 || flags & libc::MSG_WAITFORONE == 0;
            let wait = waits.then(|| Wait::new(nonblocking, || Ok(rcv_timeout)));
            let recv_flags = flags & !libc::MSG_WAITFORONE;
            let received = match call
                .recv_one(&socket, len, control_len, recv_flags, wait)
                .await
            {
                Ok(received) => received,
                Err(error) if index == 0 => return Err(error),
                // When a later message fails, for example with `EAGAIN` after `MSG_WAITFORONE`, or
                // because of a signal, the call returns the number of messages received, as a
                // native `recvmmsg` does.
                Err(..) => break,
            };

            call.ensure_valid()?;
            let from = received
                .from
                .map(|from| self.fake_source(socket.cookie, from));
            // As in the kernel, a message that the supervisor can't write to the program's memory
            // ends the batch, and is lost.
            let written = call.write_msghdr(addr, hdr, &iovs, &received, from, socket.family, true);
            match written {
                Ok(()) => received_count += 1,
                Err(error) if index == 0 => return Err(error.into()),
                Err(..) => break,
            }

            if let Some(timeout) = timeout {
                let remaining = timeout.saturating_sub(started.elapsed());
                left = Some(remaining);
                if remaining.is_zero() {
                    break;
                }
            }
        }

        if received_count > 0
            && let Some(left) = left
        {
            let left = libc::timespec {
                tv_sec: left.as_secs() as _,
                tv_nsec: left.subsec_nanos() as libc::c_long,
            };
            call.ensure_valid()?;
            call.mem.write_value(timeout_addr, &left)?;
        }

        Ok(Some(Response::Return(received_count)))
    }
}

/// The reads and writes of messages in the program's memory, and the transfers on its sockets.
impl Call {
    /// Reads the data of a `msghdr`, gathered from its `iovec`s, and its control messages.
    fn read_msghdr(&self, hdr: &libc::msghdr) -> CallResult<Message> {
        let iovs = self.read_iovecs(hdr)?;
        // A datagram holds at most `MAX_DATAGRAM` bytes, so the segments are cut at that length.
        let mut remaining = MAX_DATAGRAM;
        let segments = iovs
            .iter()
            .map(|&(addr, len)| {
                let len = len.min(remaining);
                remaining -= len;
                (addr, len)
            })
            .collect_vec();
        let data = self.mem.read_segments(&segments)?;
        // The kernel's `sendmsg` fails the same way from memory that the program can't read.
        if data.len() < MAX_DATAGRAM - remaining {
            return Err(io::Error::from(Errno::EFAULT).into());
        }

        let control = if hdr.msg_control.is_null() {
            Vec::new()
        } else {
            self.mem.read(
                hdr.msg_control as u64,
                MAX_CONTROL.min(hdr.msg_controllen as _),
            )?
        };

        Ok(Message { data, control })
    }

    /// Reads the `msghdr`s of the `mmsghdr` array at `base`, up to `count` of them. This stops at
    /// the first entry that it can't read, and fails only when it can't read the first one, as the
    /// kernel does, because the kernel reads the entries one by one.
    fn read_mmsghdrs(&self, base: u64, count: usize) -> CallResult<Vec<libc::msghdr>> {
        let size = mem::size_of::<libc::mmsghdr>();
        // Usually the whole array is readable, and one read takes all of it.
        if let Ok(raw) = self.mem.read(base, count * size) {
            let headers = raw
                .chunks_exact(size)
                .map(|chunk| {
                    // SAFETY: the chunk holds the bytes of an `mmsghdr`, which may be unaligned.
                    let entry =
                        unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast::<libc::mmsghdr>()) };
                    entry.msg_hdr
                })
                .collect();
            return Ok(headers);
        }

        let mut headers = Vec::new();
        for index in 0..count {
            match self
                .mem
                .read_value::<libc::mmsghdr>(base + (index * size) as u64)
            {
                Ok(header) => headers.push(header.msg_hdr),
                Err(error) if index == 0 => return Err(error.into()),
                Err(..) => break,
            }
        }

        Ok(headers)
    }

    /// Reads the `iovec`s of a `msghdr`, and fails like the kernel, with `EMSGSIZE`, when there
    /// are more than [`UIO_MAXIOV`].
    fn read_iovecs(&self, hdr: &libc::msghdr) -> CallResult<Segments> {
        // musl's `msghdr` keeps the kernel's layout, with a narrower field and padding.
        let iovlen: usize = hdr.msg_iovlen as _;
        if iovlen > UIO_MAXIOV {
            return Err(io::Error::from(Errno::EMSGSIZE).into());
        }

        Ok(self.mem.read_iovecs(hdr.msg_iov as u64, iovlen)?)
    }

    /// Writes a received message into the program's `msghdr` at `addr`, whose `iovec`s are `iovs`,
    /// with `from` as its source, and, for an entry of `recvmmsg`, the `msg_len` of its
    /// `mmsghdr`. One write of the memory covers all the parts.
    #[allow(clippy::too_many_arguments)]
    fn write_msghdr(
        &self,
        addr: u64,
        mut hdr: libc::msghdr,
        iovs: &[(u64, usize)],
        received: &Received,
        from: Option<SocketAddr>,
        family: libc::c_int,
        mmsg: bool,
    ) -> io::Result<()> {
        let encoded = from.map(|from| sys::encode_sockaddr(from, family));
        let name = if hdr.msg_name.is_null() {
            None
        } else {
            match &encoded {
                Some(encoded) => {
                    let fitting = encoded.get(..hdr.msg_namelen as usize).unwrap_or(encoded);
                    hdr.msg_namelen = encoded.len() as libc::socklen_t;
                    Some((hdr.msg_name as u64, fitting))
                }
                None => {
                    hdr.msg_namelen = 0;
                    None
                }
            }
        };

        let control = (!hdr.msg_control.is_null())
            .then_some((hdr.msg_control as u64, received.control.as_slice()));
        hdr.msg_controllen = received.control.len() as _;
        hdr.msg_flags = received.flags;

        let msg_len = received.ret as u32;
        let len_part = mmsg.then(|| {
            let len_addr = addr + mem::offset_of!(libc::mmsghdr, msg_len) as u64;
            (len_addr, sys::as_bytes(&msg_len))
        });

        let parts = scatter(iovs, &received.data)
            .chain(name)
            .chain(control)
            .chain([(addr, sys::as_bytes(&hdr))])
            .chain(len_part);
        let total: usize = parts.clone().map(|(_, part)| part.len()).sum();
        // The kernel's `recvmsg` fails the same way into memory that the program can't write.
        if self.mem.write_parts(parts) < total {
            return Err(io::Error::from(Errno::EFAULT));
        }

        Ok(())
    }

    /// Reads the `iovec`s of `hdr`, a `msghdr` to receive into. Returns them, and the lengths of
    /// the data and of the control messages.
    fn read_recv_msghdr(&self, hdr: &libc::msghdr) -> CallResult<(Segments, usize, usize)> {
        let iovs = self.read_iovecs(hdr)?;
        let len = total_len(&iovs)?.min(MAX_DATAGRAM);
        let control_len = if hdr.msg_control.is_null() {
            0
        } else {
            MAX_CONTROL.min(hdr.msg_controllen as _)
        };

        Ok((iovs, len, control_len))
    }

    /// Sends one message on the program's socket to `dest`, and waits for room in the buffer when
    /// `wait` is blocking.
    async fn send_one(
        &self,
        socket: &Socket,
        dest: Option<SocketAddr>,
        data: &[u8],
        control: &[u8],
        flags: i32,
        wait: Wait,
    ) -> CallResult<i64> {
        let dest = dest.map(|dest| sys::sockaddr_for(dest, socket.family));
        let data = [IoSlice::new(data)];
        let mut message = MsgHdr::new().with_buffers(&data);
        if let Some(dest) = &dest {
            message = message.with_addr(dest);
        }
        if !control.is_empty() {
            message = message.with_control(control);
        }

        loop {
            let error = match socket.sock().sendmsg(&message, flags | libc::MSG_DONTWAIT) {
                Ok(sent) => return Ok(sent as i64),
                Err(error) => error,
            };
            if error.raw_os_error() != Some(libc::EAGAIN) || !wait.is_blocking() {
                return Err(error.into());
            }

            let writable = wait_ready(socket.fd.as_fd(), Interest::WRITABLE);
            wait.run(self, libc::EAGAIN, writable).await??;
        }
    }

    /// Receives one message on the program's socket, and waits for a message when `wait` is
    /// blocking. Without a `wait`, this never waits.
    async fn recv_one(
        &self,
        socket: &Socket,
        len: usize,
        control_len: usize,
        flags: i32,
        wait: Option<Wait>,
    ) -> CallResult<Received> {
        // The buffers stay uninitialized, because zeroing up to 64 KiB of each for every receive
        // costs more than the receive itself. The kernel writes the bytes that the lengths below
        // cover.
        let mut data = Vec::<u8>::with_capacity(len);
        let mut control = Vec::<u8>::with_capacity(control_len);

        loop {
            // SAFETY: zeroed `sockaddr_storage` and `msghdr` are valid values.
            let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
            let mut iov = libc::iovec {
                iov_base: data.as_mut_ptr().cast(),
                iov_len: len,
            };
            let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
            hdr.msg_name = (&raw mut storage).cast();
            hdr.msg_namelen = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1;
            if control_len > 0 {
                hdr.msg_control = control.as_mut_ptr().cast();
                hdr.msg_controllen = control_len as _;
            }

            // SAFETY: `hdr` points to the buffers above, which outlive the call.
            let ret = unsafe {
                libc::recvmsg(socket.fd.as_raw_fd(), &mut hdr, flags | libc::MSG_DONTWAIT)
            };
            let error = match Errno::result(ret) {
                Ok(ret) => {
                    // SAFETY: the kernel wrote the received bytes, and the control messages, which
                    // are at most the capacities that it was given.
                    unsafe {
                        data.set_len((ret as usize).min(len));
                        control.set_len(control_len.min(hdr.msg_controllen as _));
                    }
                    let from = sys::as_bytes(&storage)
                        .get(..hdr.msg_namelen as usize)
                        .and_then(sys::parse_sockaddr);
                    return Ok(Received {
                        ret: ret as i64,
                        data,
                        from,
                        control,
                        flags: hdr.msg_flags,
                    });
                }
                Err(error) => error,
            };

            let wait = match wait {
                Some(wait) if wait.is_blocking() && error == Errno::EAGAIN => wait,
                _ => return Err(io::Error::from(error).into()),
            };
            let readable = wait_ready(socket.fd.as_fd(), Interest::READABLE);
            wait.run(self, libc::EAGAIN, readable).await??;
        }
    }
}
