#![cfg(target_os = "linux")]
//! Runs the basic test programs (`apps/basic`) and simple commands under the CLI's
//! `mirrord layer-linux wrapper`. The tests that run a test program run each of its builds (see
//! [`Flavor`]), because the layer must support programs linked dynamically against glibc,
//! programs linked statically against musl, and Go programs, which make their syscalls without
//! libc.

use std::{
    ffi::OsStr,
    fs,
    io::Write,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Output},
};

use mirrord_command::resolve_command;
use mirrord_layer_tests::{Flavor, program};
use rstest::rstest;

/// The path of the given build of the test program `name` of the package `apps/<package>` in the
/// test's runfiles.
fn app(package: &str, name: &str, flavor: Flavor) -> PathBuf {
    program(&format!("layer-linux/apps/{package}"), name, flavor)
}

/// `mirrord layer-linux wrapper -- <command>`.
fn wrapper<S: AsRef<OsStr>>(command: &[S]) -> Command {
    let mut wrapper = resolve_command(mirrord_runfiles::runfile_program("cli/mirrord"));
    wrapper.args(["layer-linux", "wrapper", "--"]).args(command);
    wrapper
}

/// Runs the command to its end, and prints its output for the test's log.
fn run(mut command: Command) -> Output {
    let output = command.output().expect("the wrapper runs");
    println!("{output:?}");
    output
}

/// The wrapper exits with the program's exit code.
#[rstest]
fn exit_code_is_the_program_s(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let program = app("basic", "exit-code", flavor);
    let output = run(wrapper(&[program.as_os_str(), "42".as_ref()]));
    assert_eq!(output.status.code(), Some(42));
}

/// The supervisor tells the kernel to execute a trapped syscall that stays local, like the `open`
/// of a local file.
#[rstest]
fn trapped_syscalls_continue(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"local content\n").unwrap();

    let program = app("basic", "cat", flavor);
    let output = run(wrapper(&[program.as_os_str(), file.path().as_os_str()]));
    assert!(output.status.success());
    assert_eq!(output.stdout, b"local content\n");
}

/// When the wrapper can't execute the program, it exits with 127 and says why, as a shell does.
#[test]
fn missing_program_exits_with_127() {
    let output = run(wrapper(&["/nonexistent/program"]));
    assert_eq!(output.status.code(), Some(127));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("failed to execute /nonexistent/program"),
    );
}

/// The program is killed by the signal, so a shell reports `128 + signal`.
#[test]
fn killed_program_exits_with_128_plus_the_signal() {
    let output = run(wrapper(&["sh", "-c", "kill -TERM $$"]));
    assert_eq!(output.status.code(), Some(128 + libc::SIGTERM));
}

/// The program starts with the `SIGPIPE` disposition that the wrapper started with, although the
/// wrapper and the supervisor are Rust programs, which ignore `SIGPIPE`.
#[rstest]
fn sigpipe_disposition_is_kept(#[values(true, false)] ignored: bool) {
    let mut command = wrapper(&["sh", "-c", "grep SigIgn /proc/self/status"]);
    if ignored {
        // SAFETY: the hook only makes an async-signal-safe call.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                Ok(())
            });
        }
    }

    let output = run(command);
    assert!(output.status.success());
    let ignored_signals = String::from_utf8_lossy(&output.stdout);
    let mask = u64::from_str_radix(
        ignored_signals.trim().trim_start_matches("SigIgn:").trim(),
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

    let output = run(wrapper(&["cat", "/proc/self/status"]));
    assert!(output.status.success());
    let program_filters = filter_count(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(program_filters, test_filters + 1);
}
