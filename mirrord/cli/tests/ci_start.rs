#![cfg(unix)]
//! `mirrord ci start` with the program's output in files, where the CLI spawns the program rather
//! than becoming it.

use std::{fs, io::Write, process::Stdio};

use mirrord_command::resolve_command;
use mirrord_test_utils::runfile_program;
use serde_json::json;

/// The program doesn't get the inherited variables that `feature.env.unset` names, whatever the
/// case of their names, as under `mirrord exec`. This holds even when the program doesn't load the
/// layer, which would otherwise remove the variables itself: here `skip_processes` skips the
/// program.
#[test]
fn program_doesnt_get_the_unset_variables() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");

    let config = json!({
        "skip_processes": ["sh"],
        "feature": {"env": {"unset": ["AWS_PROFILE"]}},
        "ci": {"output_dir": dir.path()},
    });
    let script = format!("echo ${{aws_profile-unset}} > {}", profile.display());
    let mut ci_start = resolve_command(runfile_program("cli/mirrord"))
        .args(["ci", "start", "--foreground", "--config-file", "-", "--"])
        .args(["sh", "-c", &script])
        // A skipped program still opens a session in the intproxy unless the layer runs in its
        // trace-only mode, so the test turns that mode on, and no intproxy listens at this address.
        .env("MIRRORD_TEST_INTPROXY_ADDR", "127.0.0.1:1")
        .env("MIRRORD_LAYER_TRACE_ONLY", "true")
        .env("MIRRORD_IMPERSONATED_TARGET", "pod/mock-target")
        .env("MIRRORD_PROGRESS_MODE", "off")
        .env("MIRRORD_CHECK_VERSION", "false")
        .env("TMPDIR", dir.path())
        .env("aws_profile", "production")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // The stdin closes at the end of the statement, so the CLI reads the end of the configuration.
    ci_start
        .stdin
        .take()
        .unwrap()
        .write_all(config.to_string().as_bytes())
        .unwrap();

    assert!(ci_start.wait().unwrap().success());
    assert_eq!(fs::read_to_string(&profile).unwrap(), "unset\n");
}
