#![cfg(target_os = "linux")]
//! `mirrord ext`, which prints the environment with which an IDE extension runs the program.

use std::{io::Write, process::Stdio};

use mirrord_command::resolve_command;
use mirrord_test_utils::runfile_program;
use serde_json::{Value, json};

/// Under `experimental.seccomp_layer`, the environment still loads the `LD_PRELOAD` layer into the
/// program, because the IDE runs the program itself, where the seccomp layer's wrapper can't run
/// it.
#[test]
fn environment_loads_the_ld_preload_layer_under_the_seccomp_layer() {
    let config = json!({"experimental": {"seccomp_layer": true}});
    let mut ext = resolve_command(runfile_program("cli/mirrord"))
        .args(["ext", "-f", "-"])
        // The CLI connects to no agent and starts no intproxy with this variable.
        .env("MIRRORD_TEST_INTPROXY_ADDR", "127.0.0.1:1")
        .env("MIRRORD_PROGRESS_MODE", "json")
        .env("MIRRORD_CHECK_VERSION", "false")
        .env_remove("LD_PRELOAD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The stdin closes at the end of the statement, so the CLI reads the end of the configuration.
    ext.stdin
        .take()
        .unwrap()
        .write_all(config.to_string().as_bytes())
        .unwrap();

    let output = ext.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");

    // The last line finishes the main task with the execution, whose `environment` the IDE gives
    // the program.
    let stdout = String::from_utf8(output.stdout).unwrap();
    let finished: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    let message = finished.get("message").and_then(Value::as_str).unwrap();
    let execution: Value = serde_json::from_str(message).unwrap();
    let preload = execution
        .pointer("/environment/LD_PRELOAD")
        .and_then(Value::as_str);
    assert!(
        preload.is_some_and(|preload| preload.ends_with("libmirrord_layer.so")),
        "{execution}"
    );
}
