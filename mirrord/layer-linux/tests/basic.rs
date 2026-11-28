#![cfg(target_os = "linux")]
//! Runs the basic test programs (`apps/basic`) and simple commands under the CLI's
//! `mirrord layer-linux wrapper`. The tests that run a test program run each of its builds (see
//! [`Flavor`]), because the layer must support programs linked dynamically against glibc,
//! programs linked statically against musl, and Go programs, which make their syscalls without
//! libc.

mod common;

use std::{fs, io::Write, os::unix::process::CommandExt};

use common::{Flavor, RunDir, app};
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

/// The program starts with the `SIGPIPE` disposition that the wrapper started with, although the
/// wrapper and the supervisor are Rust programs, which ignore `SIGPIPE`.
#[rstest]
fn sigpipe_disposition_is_kept(#[values(true, false)] ignored: bool) {
    let dir = RunDir::new();
    let mut command = dir.command(["sh", "-c", "grep SigIgn /proc/self/status"]);
    if ignored {
        // SAFETY: the hook only makes an async-signal-safe call.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                Ok(())
            });
        }
    }

    let outcome = dir.run(command);
    outcome.expect_code(0);
    let mask = u64::from_str_radix(
        outcome.stdout.trim().trim_start_matches("SigIgn:").trim(),
        16,
    )
    .unwrap();
    assert_eq!(mask & (1 << (libc::SIGPIPE - 1)) != 0, ignored);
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
