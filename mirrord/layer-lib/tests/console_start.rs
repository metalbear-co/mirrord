//! A process that exits right after the Windows layer starts still delivers its lines to
//! mirrord-console.
//!
//! The test runs its own binary again as the short-lived process, so that process can exit for
//! real, with whatever the layer still keeps in memory.
#![cfg(windows)]

use std::{
    env,
    net::{TcpListener, TcpStream},
    process::{self, Command},
    sync::mpsc,
    thread,
    time::Duration,
};

use mirrord_console::protocol::{
    CONTEXT_OFFER_TARGET, CONTEXT_VERSION, ContextAccepted, ContextRecord, Hello,
};
use mirrord_intproxy_protocol::codec::{SyncDecoder, SyncEncoder};
use mirrord_layer_lib::logging::{ConsoleStart, init_tracing_sinks, start_console_logger};
use tempfile::tempdir;

/// Set in the environment of the short-lived process.
const SHORT_LIVED_ENV: &str = "MIRRORD_LAYER_LIB_TEST_SHORT_LIVED";

const LAST: &str = "logged right before the process exits";

/// Longest wait for a record on the console's connection.
const DEADLINE: Duration = Duration::from_secs(20);

/// How long the console gets, once the process has exited, to hand over what it read.
const DRAIN: Duration = Duration::from_secs(5);

/// The short-lived process: starts the layer's logging the way the Windows layer does, logs one
/// line, and exits at once.
fn run_short_lived() -> ! {
    init_tracing_sinks();
    let started = start_console_logger();
    tracing::info!(target: "mirrord_layer_lib::tests", "{LAST}");
    process::exit(if started == ConsoleStart::Settled {
        0
    } else {
        1
    })
}

/// A console that accepts the record context: reads the hello, answers the offer, then collects
/// every message until the process closes the connection.
fn read_messages(stream: TcpStream) -> Vec<String> {
    stream
        .set_read_timeout(Some(DEADLINE))
        .expect("console read timeout");
    SyncDecoder::<Hello, _>::new(&stream)
        .receive()
        .expect("the hello decodes")
        .expect("the hello comes first");

    let mut messages = Vec::new();
    // Ends when the process exits and its connection closes, or resets.
    while let Ok(Some(received)) = SyncDecoder::<ContextRecord, _>::new(&stream).receive() {
        if received.record.metadata.target == CONTEXT_OFFER_TARGET {
            SyncEncoder::<ContextAccepted, _>::new(&stream)
                .send(&ContextAccepted {
                    version: CONTEXT_VERSION,
                })
                .expect("answer the offer");
            continue;
        }
        messages.push(received.record.message);
    }
    messages
}

/// The last line of a process that exits right after the layer started reaches the console: by
/// then the console logger sends each line on the thread that logs it, instead of keeping it in
/// memory for a replay the exit would cut short.
#[test]
fn a_process_that_exits_right_after_starting_keeps_its_last_line() {
    if env::var_os(SHORT_LIVED_ENV).is_some() {
        run_short_lived();
    }

    let log_dir = tempdir().expect("temp dir");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind console listener");
    let console_addr = listener.local_addr().expect("console address").to_string();

    let (messages_tx, messages_rx) = mpsc::channel();
    thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let _ = messages_tx.send(read_messages(stream));
    });

    let test_binary = env::current_exe().expect("this test's binary");
    #[allow(
        clippy::disallowed_methods,
        reason = "the test's own binary, by its full path: no `.cmd` shim to resolve"
    )]
    let status = Command::new(test_binary)
        .args([
            "--exact",
            "a_process_that_exits_right_after_starting_keeps_its_last_line",
            "--nocapture",
        ])
        .env(SHORT_LIVED_ENV, "1")
        .env("MIRRORD_CONSOLE_ADDR", &console_addr)
        .env("MIRRORD_LAYER_LOG_PATH", log_dir.path())
        .status()
        .expect("run the short-lived process");

    // Nothing at all means the process exited before its console logger even connected.
    let messages = messages_rx.recv_timeout(DRAIN).unwrap_or_default();

    assert!(
        messages.iter().any(|message| message == LAST),
        "the line logged right before the exit must reach the console; it got {messages:?}"
    );
    assert!(
        status.success(),
        "a reachable console must have settled before the layer reports ready, got {status}"
    );
}
