//! Receives two datagrams with one `recvmmsg` on a UDP socket connected to the remote's echo
//! server at 192.0.2.1:9191, as without the layer. The second datagram comes 300 ms after the
//! first. Without `MSG_WAITFORONE`, the call must return both. With a timeout shorter than that,
//! and three entries, the call must return the two once it has the second, with no time left. With
//! `MSG_WAITFORONE`, it must return the first one alone.

use std::{
    thread,
    time::{Duration, Instant},
};

use layer_linux_apps_common::{
    net::set_timeouts,
    outgoing::{REMOTE_UDP_PORT, connected_udp_socket, expect_datagram, send_payload},
    signals::with_signals_blocked,
};
use nix::{sys::socket::MsgFlags, unistd::getpid};

use crate::net::{Call, receive_datagrams};

pub fn main() -> anyhow::Result<()> {
    /// How long the program waits before it sends its second datagram.
    const LATE: Duration = Duration::from_millis(300);

    let socket = connected_udp_socket()?;
    set_timeouts(&socket);
    let pid = getpid();

    // Sends `first` right away and `second` after `LATE`, and receives them with one `recvmmsg`
    // of `count` entries, with `flags` and `timeout`. Returns what it received, and how long it
    // took.
    let receive_with_late =
        |first: &str, second: &str, count, flags, timeout: Option<&mut libc::timespec>| {
            send_payload(&socket, first);
            thread::scope(|scope| {
                with_signals_blocked(|| {
                    scope.spawn(|| {
                        thread::sleep(LATE);
                        send_payload(&socket, second);
                    })
                });
                let start = Instant::now();
                let received = receive_datagrams(&socket, count, flags, timeout)
                    .expect("recvmmsg of the early and the late datagram");
                (received, start.elapsed())
            })
        };

    // Without `MSG_WAITFORONE`, a blocking `recvmmsg` waits for all its entries.
    let (first, second) = (format!("wait-1 {pid}"), format!("wait-2 {pid}"));
    let (datagrams, elapsed) = receive_with_late(&first, &second, 2, MsgFlags::empty(), None);
    assert_eq!(
        datagrams.len(),
        2,
        "recvmmsg without MSG_WAITFORONE should receive both datagrams, and returned after \
         {elapsed:?}"
    );
    let expected = [("first entry", &first), ("second entry", &second)];
    for (datagram, (what, payload)) in datagrams.into_iter().zip(expected) {
        expect_datagram(what, Ok(datagram), payload, REMOTE_UDP_PORT);
    }

    // The kernel checks the timeout only after each datagram: the second one comes after the
    // timeout, and the call returns once it has it, without waiting for the third one, with no
    // time left.
    let (first, second) = (format!("timeout-1 {pid}"), format!("timeout-2 {pid}"));
    let mut timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: (LATE / 3).as_nanos() as _,
    };
    let (datagrams, elapsed) =
        receive_with_late(&first, &second, 3, MsgFlags::empty(), Some(&mut timeout));
    assert_eq!(
        datagrams.len(),
        2,
        "recvmmsg with a timeout should receive both datagrams, and returned after {elapsed:?}"
    );
    assert_eq!(
        (timeout.tv_sec, timeout.tv_nsec),
        (0, 0),
        "recvmmsg should leave none of its timeout"
    );

    // With `MSG_WAITFORONE`, `recvmmsg` returns the first datagram alone.
    let (first, second) = (format!("one-1 {pid}"), format!("one-2 {pid}"));
    let (mut datagrams, elapsed) =
        receive_with_late(&first, &second, 2, MsgFlags::MSG_WAITFORONE, None);
    assert_eq!(
        datagrams.len(),
        1,
        "recvmmsg with MSG_WAITFORONE should receive one datagram"
    );
    assert!(
        elapsed < LATE,
        "recvmmsg with MSG_WAITFORONE should return the first datagram immediately, and took \
         {elapsed:?}"
    );
    let datagram = datagrams.pop().expect("there is one datagram");
    expect_datagram(
        "MSG_WAITFORONE entry",
        Ok(datagram),
        &first,
        REMOTE_UDP_PORT,
    );
    let received = Call::Recvfrom.receive(&socket, MsgFlags::empty());
    expect_datagram("late datagram", received, &second, REMOTE_UDP_PORT);

    Ok(())
}
