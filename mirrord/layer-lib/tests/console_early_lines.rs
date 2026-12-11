//! The Windows layer's console mode keeps the lines it logs before mirrord-console is reachable.
//!
//! A test binary of its own: it installs this process's global logger, which the unit tests in
//! `logging` leave to one test of theirs.
#![cfg(windows)]

use std::{
    env,
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::Duration,
};

use mirrord_console::protocol::{Hello, Record};
use mirrord_intproxy_protocol::codec::SyncDecoder;
use mirrord_layer_lib::logging::{init_console_logger, init_tracing_sinks};
use tempfile::tempdir;

const BEFORE: &str = "logged before the console is reachable";
const AFTER: &str = "logged after the console is reachable";

/// Longest wait for the console to read every record.
const READ_DEADLINE: Duration = Duration::from_secs(10);

/// Reads the hello, then the message of every record up to [`AFTER`], decoding each one as a
/// plain [`Record`], as a console that knows nothing of their time does.
fn read_messages(stream: TcpStream) -> Vec<String> {
    stream
        .set_read_timeout(Some(READ_DEADLINE))
        .expect("console read timeout");
    SyncDecoder::<Hello, _>::new(&stream)
        .receive()
        .expect("the hello decodes")
        .expect("the hello comes first");

    let mut messages = Vec::new();
    while messages.last().map(String::as_str) != Some(AFTER) {
        let record = SyncDecoder::<Record, _>::new(&stream)
            .receive()
            .expect("every frame decodes as a plain record")
            .expect("the layer closed before its last record");
        messages.push(record.message);
    }
    messages
}

/// A line the layer logs before it may open a socket, as in `DllMain`, reaches the console once
/// the console connects, ahead of the lines logged after.
#[test]
fn console_mode_keeps_lines_logged_before_the_console_connects() {
    let log_dir = tempdir().expect("temp dir");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind console listener");
    let console_addr = listener.local_addr().expect("console address").to_string();

    // SAFETY: no other thread of this test binary runs yet.
    unsafe {
        env::set_var("MIRRORD_CONSOLE_ADDR", &console_addr);
        env::set_var("MIRRORD_LAYER_LOG_PATH", log_dir.path());
    }

    let (messages_tx, messages_rx) = mpsc::channel();
    thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let _ = messages_tx.send(read_messages(stream));
    });

    init_tracing_sinks();
    tracing::info!(target: "mirrord_layer_lib::tests", "{BEFORE}");
    init_console_logger();
    tracing::info!(target: "mirrord_layer_lib::tests", "{AFTER}");

    let messages = messages_rx
        .recv_timeout(READ_DEADLINE)
        .expect("the console read the layer's records");
    // The layer's panic hook writes to the layer log; the test harness wants its own.
    drop(std::panic::take_hook());

    let ours = messages
        .iter()
        .map(String::as_str)
        .filter(|message| [BEFORE, AFTER].contains(message))
        .collect::<Vec<_>>();
    assert_eq!(
        ours,
        [BEFORE, AFTER],
        "the line logged before the console connected must arrive, and first; the console got \
         {messages:?}"
    );
}
