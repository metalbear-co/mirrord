//! Sends and receives two datagrams with `sendmmsg` and `recvmmsg` on an unconnected UDP socket,
//! with the remote's echo server at 192.0.2.1:9191, whose second `mmsghdr` is read-only. Each call
//! must transfer both datagrams, fail to write the second result, and return 1, as without the
//! layer.

use std::{
    io::{IoSlice, IoSliceMut},
    mem::{self, MaybeUninit},
    num::NonZeroUsize,
    os::fd::AsRawFd,
    ptr, thread,
    time::Duration,
};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, set_timeouts},
    outgoing::{Datagram, REMOTE_UDP_PORT, expect_datagram, remote, udp_socket},
};
use nix::{
    errno::Errno,
    sys::{
        mman::{MapFlags, ProtFlags, mmap_anonymous, mprotect},
        socket::SockaddrLike,
    },
    unistd::getpid,
};

use crate::net::message_header;

pub fn main() -> anyhow::Result<()> {
    let page = rustix::param::page_size();

    let len = NonZeroUsize::new(2 * page).expect("a page isn't empty");
    // The mapping lives until the program exits.
    // SAFETY: the mapping is new, so it changes no memory that the program uses.
    let pages = unsafe {
        mmap_anonymous(
            None,
            len,
            ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
            MapFlags::MAP_PRIVATE,
        )
    }
    .context("mmap")?;

    // The first entry ends the writable page, and the second one starts the page that the program
    // makes read-only.
    // SAFETY: the offsets are inside the mapping.
    let (second_page, entries) = unsafe {
        let second_page = pages.byte_add(page);
        let entries = second_page.byte_sub(mem::size_of::<libc::mmsghdr>());
        (second_page, entries.cast::<libc::mmsghdr>().as_ptr())
    };

    let protect = |protection| {
        // SAFETY: only this function uses the mapping.
        unsafe { mprotect(second_page, page, protection) }.expect("the page is mapped")
    };

    let socket = udp_socket()?;
    set_timeouts(&socket);
    let fd = socket.as_raw_fd();
    let remote = remote(REMOTE_UDP_PORT);
    let pid = getpid();
    let (first, second) = (format!("partial-1 {pid}"), format!("partial-2 {pid}"));
    let slices = [
        IoSlice::new(first.as_bytes()),
        IoSlice::new(second.as_bytes()),
    ];
    for (index, slice) in slices.iter().enumerate() {
        let header = message_header(remote.as_ptr(), remote.len(), ptr::from_ref(slice).cast());
        // SAFETY: the entries are inside the mapping, which is writable here.
        unsafe { entries.add(index).write(header) };
    }

    protect(ProtFlags::PROT_READ);
    // The program makes the syscalls itself rather than call libc's wrappers, because musl's
    // wrappers write the results of the entries themselves, which faults on the read-only entry.
    // SAFETY: the entries point to the slices and the address, which outlive the call.
    let sent = Errno::result(unsafe { libc::syscall(libc::SYS_sendmmsg, fd, entries, 2, 0) });
    assert_eq!(
        sent,
        Ok(1),
        "sendmmsg should return 1, the entry whose result it could write"
    );

    // The program waits for both echoes, so that `recvmmsg` takes them without waiting for the
    // second one.
    thread::sleep(Duration::from_millis(200));

    let [mut first_buffer, mut second_buffer] = [[0u8; 256]; 2];
    let slices = [
        IoSliceMut::new(&mut first_buffer),
        IoSliceMut::new(&mut second_buffer),
    ];
    let mut sources = [MaybeUninit::<libc::sockaddr_storage>::zeroed(); 2];

    protect(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE);
    for (index, (slice, source)) in slices.iter().zip(&mut sources).enumerate() {
        let header = message_header(
            source.as_mut_ptr().cast(),
            mem::size_of_val(source) as libc::socklen_t,
            ptr::from_ref(slice).cast(),
        );
        // SAFETY: the entries are inside the mapping, which is writable here.
        unsafe { entries.add(index).write(header) };
    }

    protect(ProtFlags::PROT_READ);
    // SAFETY: the entries point to the slices and the sources, which outlive the call.
    let received = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_recvmmsg,
            fd,
            entries,
            2,
            0,
            ptr::null_mut::<libc::timespec>(),
        )
    });
    assert_eq!(
        received,
        Ok(1),
        "recvmmsg should return 1, the entry whose result it could write"
    );

    // SAFETY: the first entry is in the writable page.
    let entry = unsafe { entries.read() };
    let ([first_slice, _], [first_source, _]) = (&slices, &sources);
    let datagram = Datagram {
        payload: first_slice
            .get(..entry.msg_len as usize)
            .unwrap_or_default()
            .to_vec(),
        // SAFETY: the source is zeroed.
        source: unsafe { Address::from_raw(first_source, entry.msg_hdr.msg_namelen) },
    };
    expect_datagram(
        "first recvmmsg entry",
        Ok(datagram),
        &first,
        REMOTE_UDP_PORT,
    );

    Ok(())
}
