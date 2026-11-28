//! Wakes one of the accepts that wait on a listener for a connection that the supervisor couldn't
//! deliver. The supervisor waits for these accepts without threads of its own.
//!
//! `undelivered-wakes-one-accept <port>` makes the supervisor wait for a slow metadata request:
//! the main thread blocks in an accept with an address that isn't mapped, on a TCP listener on
//! 0.0.0.0:`<port>`, and the program's connection comes. While the supervisor waits for its
//! metadata, 3 threads block in accept. The main thread's accept must fail with `EFAULT`, and one
//! of the threads must get the connection. While the threads wait, the test checks that no thread
//! of the supervisor waits in an accept, see [`supervisor`].

use core::assert_matches;
use std::{
    mem,
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use clap::Parser;
use itertools::Itertools;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{
        ACCEPT, BACKLOG, READY_TIMEOUT, UNMAPPED, accept_into, accept_token, connect_with_token,
        tcp_listener,
    },
    signals::with_signals_blocked,
    task::{BLOCK_TIMEOUT, Task},
};
use nix::{errno::Errno, unistd::gettid};

use crate::{WATCHDOG_SECONDS, supervisor};

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    /// The threads that block in accept while the supervisor waits for the metadata.
    const WAITERS: usize = 3;

    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let listener = &tcp_listener(port, BACKLOG)?;
    let task = Task::open(gettid())?;
    let requeued_accepts = &AtomicUsize::new(0);

    thread::scope(|scope| {
        with_signals_blocked(|| {
            scope.spawn(move || {
                assert!(
                    task.wait_until_sleeping_in(&ACCEPT),
                    "the main thread should block in accept within {BLOCK_TIMEOUT:?}"
                );
                let _client = connect_with_token((Ipv4Addr::LOCALHOST, port), "requeued")
                    .unwrap_or_else(|error| panic!("connect to 127.0.0.1:{port}: {error}"));

                // The waiters inherit this thread's mask, which blocks every signal.
                let (tid_tx, tid_rx) = mpsc::channel();
                let waiters = (0..WAITERS)
                    .map(|_| {
                        let tid_tx = tid_tx.clone();
                        scope.spawn(move || {
                            let tid = gettid();
                            let _ = tid_tx.send(tid);
                            loop {
                                let token = accept_token(listener)
                                    .unwrap_or_else(|error| {
                                        panic!("accept thread {tid}: accept: {error}")
                                    })
                                    .token;
                                if token == "requeued" {
                                    requeued_accepts.fetch_add(1, Ordering::SeqCst);
                                    return;
                                }
                                if token == "quit" {
                                    return;
                                }
                            }
                        })
                    })
                    .collect_vec();
                for tid in tid_rx.iter().take(WAITERS) {
                    let task = Task::open(tid).unwrap_or_else(|error| panic!("{error:#}"));
                    assert!(
                        task.wait_until_sleeping_in(&ACCEPT),
                        "accept thread {tid} should block in accept within {BLOCK_TIMEOUT:?}"
                    );
                }
                supervisor::wait_for_the_check("the blocked accepts");

                let deadline = Instant::now() + READY_TIMEOUT;
                while requeued_accepts.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                let got = requeued_accepts.load(Ordering::SeqCst);
                assert_eq!(
                    got, 1,
                    "one accept thread should get the requeued connection, and {got} got it"
                );

                for _ in 1..WAITERS {
                    // A waiter that accepts this connection exits, whether the program still has
                    // the connection or not.
                    let _ = connect_with_token((Ipv4Addr::LOCALHOST, port), "quit");
                }
                for waiter in waiters {
                    waiter.join().expect("an accept thread doesn't panic");
                }
            })
        });

        let mut len = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        assert_matches!(
            // SAFETY: the kernel can't write to the address.
            unsafe { accept_into(listener, UNMAPPED, &mut len) },
            Err(Errno::EFAULT),
            "the accept with an invalid address should fail with EFAULT"
        );
    });

    Ok(())
}
