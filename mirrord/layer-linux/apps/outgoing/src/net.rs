//! The receives that the programs check, and the sockets and the checks that they share.

use std::{
    io::IoSliceMut,
    mem::{self, MaybeUninit},
    os::fd::{AsFd, AsRawFd},
    ptr,
    time::{Duration, Instant},
};

use clap::ValueEnum;
use itertools::Itertools;
use layer_linux_apps_common::{
    net::Address,
    outgoing::{Datagram, REMOTE_UDP_PORT, expect_datagram, send_payload},
};
use nix::{
    errno::Errno,
    sys::socket::{MsgFlags, SockaddrStorage, recvmsg},
    unistd::getpid,
};

/// How long a program waits for a datagram.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// The capacity of the buffers that the programs receive a datagram into.
const DATAGRAM_CAPACITY: usize = 2048;

/// An `mmsghdr` of one buffer, `iov`, and the address `name` of `namelen` bytes, which may be
/// null.
pub fn message_header(
    name: *const libc::sockaddr,
    namelen: libc::socklen_t,
    iov: *const libc::iovec,
) -> libc::mmsghdr {
    // SAFETY: an `mmsghdr` of zeros is valid, with null pointers and some padding on musl.
    let mut header: libc::mmsghdr = unsafe { mem::zeroed() };
    header.msg_hdr.msg_name = name.cast_mut().cast();
    header.msg_hdr.msg_namelen = namelen;
    header.msg_hdr.msg_iov = iov.cast_mut();
    header.msg_hdr.msg_iovlen = 1;
    header
}

/// Receives up to `count` datagrams on `socket` with one `recvmmsg`, with `flags` and `timeout`,
/// each with its source. The kernel writes the time left back to `timeout`, which nix's
/// `recvmmsg` would hide.
pub fn receive_datagrams(
    socket: &impl AsFd,
    count: usize,
    flags: MsgFlags,
    timeout: Option<&mut libc::timespec>,
) -> nix::Result<Vec<Datagram>> {
    let mut buffers = vec![[0u8; DATAGRAM_CAPACITY]; count];
    let mut sources = vec![MaybeUninit::<libc::sockaddr_storage>::zeroed(); count];
    let slices = buffers
        .iter_mut()
        .map(|buffer| IoSliceMut::new(buffer))
        .collect_vec();
    let mut headers = slices
        .iter()
        .zip(&mut sources)
        .map(|(slice, source)| {
            message_header(
                source.as_mut_ptr().cast(),
                mem::size_of_val(source) as libc::socklen_t,
                // `IoSliceMut` has the layout of an `iovec`.
                ptr::from_ref(slice).cast(),
            )
        })
        .collect_vec();
    let timeout = timeout.map_or(ptr::null_mut(), ptr::from_mut);

    // SAFETY: the headers point to the buffers and the sources, which outlive the call.
    let received = Errno::result(unsafe {
        libc::recvmmsg(
            socket.as_fd().as_raw_fd(),
            headers.as_mut_ptr(),
            count as _,
            flags.bits() as _,
            timeout,
        )
    })? as usize;
    let datagrams = headers
        .iter()
        .zip(&slices)
        .zip(&sources)
        .take(received)
        .map(|((header, slice), source)| Datagram {
            payload: slice
                .get(..header.msg_len as usize)
                .unwrap_or_default()
                .to_vec(),
            // SAFETY: the sources are zeroed.
            source: unsafe { Address::from_raw(source, header.msg_hdr.msg_namelen) },
        })
        .collect_vec();
    Ok(datagrams)
}

/// The receive that a program checks, always with an address buffer, so that the supervisor
/// executes the call.
#[derive(Clone, Copy, ValueEnum, strum_macros::Display)]
#[strum(serialize_all = "lowercase")]
pub enum Call {
    Recvfrom,
    Recvmsg,
    Recvmmsg,
}

impl Call {
    /// The number of the call's syscall.
    pub fn syscall(self) -> libc::c_long {
        match self {
            Self::Recvfrom => libc::SYS_recvfrom,
            Self::Recvmsg => libc::SYS_recvmsg,
            Self::Recvmmsg => libc::SYS_recvmmsg,
        }
    }

    /// Receives one datagram on `socket` with `flags`.
    pub fn receive(self, socket: &impl AsFd, flags: MsgFlags) -> nix::Result<Datagram> {
        let fd = socket.as_fd().as_raw_fd();
        let mut buffer = [0u8; DATAGRAM_CAPACITY];
        match self {
            Self::Recvfrom => {
                let mut source = MaybeUninit::<libc::sockaddr_storage>::zeroed();
                let mut len = mem::size_of_val(&source) as libc::socklen_t;
                // SAFETY: the buffers hold the lengths that the call gets.
                let received = Errno::result(unsafe {
                    libc::recvfrom(
                        fd,
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                        flags.bits(),
                        source.as_mut_ptr().cast(),
                        &mut len,
                    )
                })? as usize;
                Ok(Datagram {
                    payload: buffer.get(..received).unwrap_or_default().to_vec(),
                    // SAFETY: the source is zeroed.
                    source: unsafe { Address::from_raw(&source, len) },
                })
            }

            Self::Recvmsg => {
                let mut slices = [IoSliceMut::new(&mut buffer)];
                let message = recvmsg::<SockaddrStorage>(fd, &mut slices, None, flags)?;
                let (received, source) = (message.bytes, Address(message.address));
                Ok(Datagram {
                    payload: buffer.get(..received).unwrap_or_default().to_vec(),
                    source,
                })
            }

            // The call has a single entry, because a blocking `recvmmsg` waits for all its entries.
            Self::Recvmmsg => Ok(receive_datagrams(socket, 1, flags, None)?
                .pop()
                .expect("a `recvmmsg` that succeeds receives at least one datagram")),
        }
    }

    /// Expects `socket` to be empty: the call must fail with `EAGAIN` immediately.
    pub fn expect_empty(self, what: &str, socket: &impl AsFd, flags: MsgFlags) {
        let start = Instant::now();
        let received = self.receive(socket, flags).map(|datagram| datagram.payload);
        let elapsed = start.elapsed();
        assert_eq!(
            received,
            Err(Errno::EAGAIN),
            "{what}: {self} should fail with EAGAIN"
        );
        assert!(
            elapsed <= Duration::from_secs(1),
            "{what}: {self} should fail with EAGAIN immediately, and took {elapsed:?}"
        );
    }

    /// Checks with one echo that the path to the remote works before the program's checks.
    pub fn warm_up(self, socket: &impl AsFd) {
        let payload = format!("warmup-{}", getpid());
        send_payload(socket, &payload);
        let received = self.receive(socket, MsgFlags::empty());
        expect_datagram("warmup", received, &payload, REMOTE_UDP_PORT);
    }
}

/// Disconnects `socket` with a connect to an `AF_UNSPEC` address.
pub fn disconnect(socket: &impl AsFd) {
    // SAFETY: a `sockaddr` of zeros is valid.
    let mut unspecified: libc::sockaddr = unsafe { mem::zeroed() };
    unspecified.sa_family = libc::AF_UNSPEC as libc::sa_family_t;
    // SAFETY: the address holds the length that the call gets.
    Errno::result(unsafe {
        libc::connect(
            socket.as_fd().as_raw_fd(),
            &unspecified,
            mem::size_of_val(&unspecified) as libc::socklen_t,
        )
    })
    .expect("connect(AF_UNSPEC)");
}

/// Checks that `getpeername` of `socket`, which `what` names, fails with `ENOTCONN`.
pub fn expect_not_connected(socket: &impl AsFd, what: &str) {
    let peer = Address::peer(socket).map(|peer| peer.to_string());
    assert_eq!(
        peer,
        Err(Errno::ENOTCONN),
        "{what}: getpeername should fail with ENOTCONN"
    );
}
