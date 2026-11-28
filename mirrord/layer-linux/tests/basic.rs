#![cfg(target_os = "linux")]
//! Runs the basic test programs (`apps/basic`) and simple commands under the CLI's
//! `mirrord layer-linux wrapper`. The tests that run a test program run each of its builds (see
//! [`Flavor`]), because the layer must support programs linked dynamically against glibc,
//! programs linked statically against musl, and Go programs, which make their syscalls without
//! libc.

mod common;

use std::{fs, io::Write};

use common::{Flavor, RunDir, app};
use mirrord_config::LayerConfig;
use rstest::rstest;

/// The wrapper exits with the program's exit code.
#[rstest]
fn exit_code_is_the_program_s(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let dir = RunDir::new();
    let program = app("basic", "exit-code", flavor);
    dir.run(dir.command([program.as_os_str(), "42".as_ref()]))
        .expect_code(42);
}

/// The supervisor tells the kernel to execute a trapped syscall that stays local, like the `open`
/// of a local file.
#[rstest]
fn trapped_syscalls_continue(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"local content\n").unwrap();

    let dir = RunDir::new();
    let program = app("basic", "cat", flavor);
    dir.run(dir.command([program.as_os_str(), file.path().as_os_str()]))
        .expect_code(0)
        .expect_stdout("local content\n");
}

/// When the wrapper can't execute the program, it exits with 127 and says why, as a shell does.
#[test]
fn missing_program_exits_with_127() {
    let dir = RunDir::new();
    let outcome = dir.run(dir.command(["/nonexistent/program"]));
    outcome.expect_code(127);
    assert!(
        outcome
            .stderr()
            .contains("failed to execute /nonexistent/program"),
        "the wrapper should say why it failed\n{outcome}"
    );
}

/// The program runs under the supervisor's seccomp filter, on top of the filters that the test
/// inherits, like those of a container runtime.
#[test]
fn program_runs_under_a_filter() {
    let filter_count = |status: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix("Seccomp_filters:"))
            .expect("the status has `Seccomp_filters`")
            .trim()
            .parse::<u32>()
            .expect("`Seccomp_filters` is a number")
    };
    let test_filters = filter_count(&fs::read_to_string("/proc/self/status").unwrap());

    let dir = RunDir::new();
    let outcome = dir.run(dir.command(["cat", "/proc/self/status"]));
    outcome.expect_code(0);
    assert_eq!(filter_count(&outcome.stdout), test_filters + 1);
}

/// Without the configuration that the CLI resolves, the supervisor fails the run before the
/// program runs.
#[test]
fn missing_configuration_fails_the_run() {
    let dir = RunDir::new();
    let mut command = dir.command(["echo", "ran"]);
    command.env_remove(LayerConfig::RESOLVED_CONFIG_ENV);
    let outcome = dir.run(command);
    outcome.expect_code(1).expect_stdout("");
    assert!(
        outcome.stderr().contains("invalid mirrord configuration"),
        "the wrapper should say that the configuration is invalid\n{outcome}"
    );
}
