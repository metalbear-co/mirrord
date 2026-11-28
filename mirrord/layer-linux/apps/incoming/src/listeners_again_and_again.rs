//! Makes listeners again and again in a thread for each port, while the supervisor learns of the
//! closed listeners in the background.
//!
//! `listeners-again-and-again <iterations> <linger ms> <port>...`: a thread for each port makes a
//! listener on 0.0.0.0:`<port>` `<iterations>` times, and a connection to it, which carries a
//! token. It accepts the connection, whose peer must be the real one, and closes the listener and
//! the connection. Then the program prints `DONE`, and sleeps `<linger ms>`, so that the test can
//! check the subscriptions while the program runs.

use std::{net::Ipv4Addr, thread, time::Duration};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, accept_token, connect_with_token, local_port, tcp_listener},
    net::expect_address,
    signals::with_signals_blocked,
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    iterations: usize,

    linger: u64,

    #[arg(required = true)]
    ports: Vec<u16>,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args {
        iterations,
        linger,
        ports,
    } = Args::parse();

    thread::scope(|scope| {
        for &port in &ports {
            with_signals_blocked(|| {
                scope.spawn(move || {
                    listeners_again_and_again(port, iterations)
                        .unwrap_or_else(|error| panic!("{error:#}"));
                })
            });
        }
    });
    println!("DONE");
    thread::sleep(Duration::from_millis(linger));

    Ok(())
}

/// Makes a listener on 0.0.0.0:`port` `iterations` times, with a connection to it, which it
/// accepts with its real peer, and closes them.
fn listeners_again_and_again(port: u16, iterations: usize) -> anyhow::Result<()> {
    for iteration in 0..iterations {
        let listener = tcp_listener(port, BACKLOG)?;
        let token = format!("again-{port}-{iteration}");
        let client = connect_with_token((Ipv4Addr::LOCALHOST, port), &token)
            .with_context(|| format!("port {port}: connect"))?;
        let accepted = accept_token(&listener).with_context(|| format!("port {port}: accept"))?;
        assert_eq!(
            accepted.token, token,
            "port {port}: the listener should accept the connection of iteration {iteration}"
        );
        expect_address(
            &format!("port {port}: the peer"),
            Ok(accepted.peer),
            Ipv4Addr::LOCALHOST,
            local_port(&client),
        );
    }

    Ok(())
}
