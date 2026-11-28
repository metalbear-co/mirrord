//! The datagram sends to the remote.
//!
//! The supervisor executes `sendto`, `sendmsg` and `sendmmsg` to a remote address itself, and
//! sends the datagrams to the address's route (see [`Net::route`]). The sends wait like the
//! native calls, see [`super::Wait`].

use std::{
    io::{self, IoSlice},
    mem,
    net::SocketAddr,
    os::fd::AsFd,
    rc::Rc,
};

use itertools::Itertools;
use mirrord_intproxy_protocol::NetProtocol;
use nix::errno::Errno;
use socket2::{MsgHdr, Type};
use tokio::io::Interest;

use super::{
    super::{
        Call,
        memory::{Segments, UIO_MAXIOV},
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
        if self.destination_now(dest.addr, traffic) == Some(Destination::Local) {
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
            if destination == Destination::Local {
                return Ok(None);
            }
        }

        Ok(Some((socket, dest.addr, wait)))
    }

    /// Fails a send on a stream socket with `MSG_FASTOPEN` to a remote address `dest`, because the
    /// kernel would connect the socket to the address directly, without the intproxy. Without
    /// `MSG_FASTOPEN`, a stream send ignores its address.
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
        if destination == Destination::Remote {
            return Err(io::Error::from(Errno::EOPNOTSUPP).into());
        }

        Ok(())
    }

    /// Executes a `sendto` to a remote address, see the module's docs.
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

    /// Executes a `sendmsg` to a remote address, see the module's docs.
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
    /// address, see the module's docs. Returns [`None`] for the other calls, which the kernel then
    /// executes, see [`Net::handle`].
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
                        && self.destination_now(name.addr, traffic) != Some(Destination::Local)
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
                                Destination::Remote => {
                                    self.route(call, &socket, name.addr, wait).await?
                                }
                                Destination::Local => name.addr,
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
}
