//! Accepts on one listener from many threads, whose accepts the supervisor emulates without
//! threads of its own, while signals interrupt them all the time.
//!
//! `accept-threads <threads> <connections> <port>`: `<threads>` threads block in accept on one
//! listener on 0.0.0.0:`<port>`, while a helper sends them `SA_RESTART` signals every 100 µs. Then
//! `<connections>` clients connect, each with a token of its own, and `<threads>` more send `quit`,
//! which makes a thread exit. Each token must be accepted exactly once, and the threads skip the
//! remote connections, which carry no token. While the accepts are blocked, the test checks that no
//! thread of the supervisor waits in an accept, see [`supervisor`].

use std::{
    net::Ipv4Addr,
    num::NonZeroUsize,
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use anyhow::{Context, bail};
use clap::Parser;
use itertools::Itertools;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{ACCEPT, accept_token, connect_with_token, tcp_listener},
    signals::{count_signal, handle_sigusr1, signal_thread, with_signals_blocked},
    task::{BLOCK_TIMEOUT, Task},
};
use nix::{
    sys::signal::{SaFlags, Signal},
    unistd::{Pid, gettid},
};

use crate::{WATCHDOG_SECONDS, supervisor};

#[derive(Parser)]
struct Args {
    threads: NonZeroUsize,

    connections: usize,

    port: u16,
}

/// What the accept threads share.
struct AcceptThreads {
    listener: OwnedFd,

    /// How many times the threads accepted the connection of each client.
    seen: Vec<AtomicUsize>,
}

impl AcceptThreads {
    /// Accepts on the listener until a connection carries `quit`, and counts the clients'
    /// connections that it accepts.
    fn accept_until_quit(&self, tid: Pid) {
        loop {
            // The accepts have `SA_RESTART` and no socket timeout, so they never fail with `EINTR`.
            let token = accept_token(&self.listener)
                .unwrap_or_else(|error| panic!("accept thread {tid}: accept: {error}"))
                .token;
            if token == "quit" {
                return;
            }
            if !token.is_empty() {
                let seen = token
                    .strip_prefix("c-")
                    .and_then(|index| index.parse::<usize>().ok())
                    .and_then(|index| self.seen.get(index))
                    .unwrap_or_else(|| panic!("accept thread {tid} should accept only the test's tokens, and accepted \"{token}\""));
                seen.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

pub fn main() -> anyhow::Result<()> {
    /// How often the helper sends the signals.
    const SIGNAL_PERIOD: Duration = Duration::from_micros(100);

    arm_watchdog(WATCHDOG_SECONDS);
    let Args {
        threads,
        connections,
        port,
    } = Args::parse();
    let threads = threads.get();

    let state = Arc::new(AcceptThreads {
        listener: tcp_listener(port, 1024)?,
        seen: (0..connections).map(|_| AtomicUsize::new(0)).collect(),
    });

    handle_sigusr1(count_signal, SaFlags::SA_RESTART)?;

    // Unlike the helper threads, the accept threads take the signals.
    let (tid_tx, tid_rx) = mpsc::channel();
    let workers = (0..threads)
        .map(|_| {
            let state = state.clone();
            let tid_tx = tid_tx.clone();
            thread::spawn(move || {
                let tid = gettid();
                let _ = tid_tx.send(tid);
                state.accept_until_quit(tid);
            })
        })
        .collect_vec();
    let tids = tid_rx.iter().take(threads).collect_vec();
    for &tid in &tids {
        if !Task::open(tid)?.wait_until_sleeping_in(&ACCEPT) {
            bail!("accept thread {tid} didn't block in accept within {BLOCK_TIMEOUT:?}");
        }
    }
    supervisor::wait_for_the_check("the blocked accepts");

    let stop_signals = Arc::new(AtomicBool::new(false));
    let signaller = with_signals_blocked(|| {
        let stop_signals = stop_signals.clone();
        thread::spawn(move || {
            for &tid in tids.iter().cycle() {
                if stop_signals.load(Ordering::SeqCst) {
                    break;
                }
                // A signal to a thread that has already exited fails with `ESRCH`, which doesn't
                // matter.
                let _ = signal_thread(tid, Signal::SIGUSR1);
                thread::sleep(SIGNAL_PERIOD);
            }
        })
    });

    // The clients stay open until the program ends, so that their tokens can arrive.
    let _clients = (0..connections)
        .map(|index| format!("c-{index}"))
        .chain((0..threads).map(|_| "quit".to_owned()))
        .enumerate()
        .map(|(index, token)| {
            connect_with_token((Ipv4Addr::LOCALHOST, port), &token)
                .with_context(|| format!("connect client {index}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    for worker in workers {
        worker.join().expect("an accept thread doesn't panic");
    }
    stop_signals.store(true, Ordering::SeqCst);
    signaller
        .join()
        .expect("the signalling thread doesn't panic");

    let lost = state
        .seen
        .iter()
        .filter(|seen| seen.load(Ordering::Relaxed) == 0)
        .count();
    let twice = state
        .seen
        .iter()
        .filter(|seen| seen.load(Ordering::Relaxed) > 1)
        .count();
    assert_eq!(
        (lost, twice),
        (0, 0),
        "each of {connections} connections should be accepted once, and {lost} were lost, and \
         {twice} were accepted more than once"
    );

    Ok(())
}
