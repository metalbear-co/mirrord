//! Sends a datagram to a local socket and then one to the remote's echo server at 192.0.2.1:9191
//! with one `sendmmsg` on an unconnected UDP socket. A hostname filter of the test tells the two
//! destinations apart only once it has resolved the hostname. Each datagram must reach its
//! destination.

use std::{io::IoSlice, os::fd::AsRawFd, ptr};

use anyhow::Context;
use layer_linux_apps_common::{
    net::set_timeouts,
    outgoing::{REMOTE_UDP_PORT, expect_datagram, expect_payload, remote, udp_socket},
};
use nix::{
    errno::Errno,
    sys::socket::{MsgFlags, SockaddrIn, SockaddrLike, bind, getsockname, recv},
    unistd::getpid,
};

use crate::net::{Call, message_header};

pub fn main() -> anyhow::Result<()> {
    let local = udp_socket()?;
    let local_address = bind(local.as_raw_fd(), &SockaddrIn::new(127, 0, 0, 1, 0))
        .and_then(|()| getsockname::<SockaddrIn>(local.as_raw_fd()))
        .context("the local socket")?;
    set_timeouts(&local);
    let socket = udp_socket()?;
    set_timeouts(&socket);

    let remote = remote(REMOTE_UDP_PORT);
    let pid = getpid();
    let (first, second) = (format!("mixed-local {pid}"), format!("mixed-remote {pid}"));
    let [first_slice, second_slice] = [
        IoSlice::new(first.as_bytes()),
        IoSlice::new(second.as_bytes()),
    ];
    let mut headers = [
        message_header(
            local_address.as_ptr(),
            local_address.len(),
            ptr::from_ref(&first_slice).cast(),
        ),
        message_header(
            remote.as_ptr(),
            remote.len(),
            ptr::from_ref(&second_slice).cast(),
        ),
    ];
    // The program makes the syscall itself rather than call libc's wrapper, because musl's wrapper
    // sends the datagrams one by one.
    // SAFETY: the headers point to the slices and the addresses, which outlive the call.
    let sent = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_sendmmsg,
            socket.as_raw_fd(),
            headers.as_mut_ptr(),
            2,
            0,
        )
    });
    assert_eq!(sent, Ok(2), "sendmmsg should send both datagrams");

    let mut buffer = [0; 256];
    let received = recv(local.as_raw_fd(), &mut buffer, MsgFlags::empty())
        .map(|len| buffer.get(..len).unwrap_or_default());
    expect_payload("the local datagram", received, &first);
    let received = Call::Recvfrom.receive(&socket, MsgFlags::empty());
    expect_datagram("remote echo", received, &second, REMOTE_UDP_PORT);

    Ok(())
}
