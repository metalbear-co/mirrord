//! Connects Unix stream sockets to the path in its argument, which the test's `unix_streams`
//! selects, with the lengths that the kernel rejects: one longer than a `sockaddr_un`, and a
//! negative one. Each connect must fail with `EINVAL`, as without the layer, without reaching the
//! remote.

use std::{mem, os::fd::AsRawFd, path::PathBuf, ptr};

use anyhow::Context;
use clap::Parser;
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, SockFlag, SockType, SockaddrLike, UnixAddr, socket},
};

#[derive(Parser)]
struct Args {
    /// The path that the program connects to.
    path: PathBuf,
}

pub fn main() -> anyhow::Result<()> {
    let Args { path } = Args::parse();
    let address = UnixAddr::new(&path)?;
    // SAFETY: zeroed bytes are a valid `sockaddr_storage`.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    // SAFETY: a `sockaddr_storage` is longer than the `sockaddr_un` of `address`.
    unsafe {
        ptr::copy_nonoverlapping(
            SockaddrLike::as_ptr(&address).cast::<u8>(),
            (&raw mut storage).cast::<u8>(),
            address.len() as usize,
        )
    };

    let too_long = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // The kernel takes the length as an `int`.
    let negative = libc::socklen_t::MAX;
    for len in [too_long, negative] {
        let socket = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .context("socket")?;
        // SAFETY: the storage is `too_long` bytes long, and the kernel reads nothing for a
        // negative length.
        let result = Errno::result(unsafe {
            libc::connect(socket.as_raw_fd(), (&raw const storage).cast(), len)
        });
        assert_eq!(
            result,
            Err(Errno::EINVAL),
            "a connect with the length {len} should fail"
        );
    }

    Ok(())
}
