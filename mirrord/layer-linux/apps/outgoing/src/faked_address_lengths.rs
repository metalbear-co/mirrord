//! Connects a TCP socket to the remote's HTTP server at 192.0.2.1:80, whose addresses the
//! supervisor fakes. `getpeername` and `getsockname` of the socket must fail as without the
//! layer: with `EFAULT` for a NULL length, and with `EINVAL` for a negative one. Into no buffer,
//! they must report the full length.

use std::{mem, net::TcpStream, os::fd::AsRawFd, ptr};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{set_timeouts, tcp_socket},
    outgoing::{REMOTE_HTTP_PORT, REMOTE_IP, remote},
};
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, connect},
};

pub fn main() -> anyhow::Result<()> {
    let stream = TcpStream::from(tcp_socket(AddressFamily::Inet)?);
    set_timeouts(&stream);
    connect(stream.as_raw_fd(), &remote(REMOTE_HTTP_PORT))
        .with_context(|| format!("connect({REMOTE_IP}:{REMOTE_HTTP_PORT})"))?;
    let fd = stream.as_raw_fd();

    for (name, syscall) in [
        ("getpeername", libc::SYS_getpeername),
        ("getsockname", libc::SYS_getsockname),
    ] {
        let mut address = mem::MaybeUninit::<libc::sockaddr_storage>::uninit();
        // SAFETY: the kernel can't write without a length.
        let result = Errno::result(unsafe {
            libc::syscall(
                syscall,
                fd,
                address.as_mut_ptr(),
                ptr::null_mut::<libc::socklen_t>(),
            )
        });
        assert_eq!(
            result,
            Err(Errno::EFAULT),
            "{name} with a NULL length should fail with EFAULT"
        );

        let mut negative: libc::c_int = -1;
        // SAFETY: the kernel doesn't write with a negative length.
        let result = Errno::result(unsafe {
            libc::syscall(syscall, fd, address.as_mut_ptr(), &mut negative)
        });
        assert_eq!(
            result,
            Err(Errno::EINVAL),
            "{name} with a negative length should fail with EINVAL"
        );

        let mut empty: libc::socklen_t = 0;
        // SAFETY: the kernel writes only the length.
        Errno::result(unsafe {
            libc::syscall(syscall, fd, ptr::null_mut::<libc::sockaddr>(), &mut empty)
        })
        .with_context(|| format!("{name} into no buffer"))?;
        assert_eq!(
            empty as usize,
            mem::size_of::<libc::sockaddr_in>(),
            "{name} into no buffer should report the full length"
        );
    }

    Ok(())
}
