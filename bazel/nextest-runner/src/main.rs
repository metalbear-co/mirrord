//! The program that runs the Rust test binaries that Bazel built under cargo-nextest. It's the
//! executable of every `rust_nextest_test`, which runs one binary, and of every
//! `rust_nextest_suite`, which runs the binaries of several tests in one run.
//!
//! Our tests need nextest rather than libtest, which rules_rust's `rust_test` runs directly:
//!
//! - libtest runs all of a crate's tests on threads of one process, and some of our tests change
//!   the process's environment or working directory, which would race with the other tests.
//!   nextest runs each test in a process of its own.
//! - Our tests rely on the retries and timeouts in `.config/nextest.toml`.
//! - nextest's JUnit report gives Bazel a result for each test, rather than a single one for the
//!   whole target.
//!
//! nextest only supports Cargo builds, and its maintainer declined to add Bazel support
//! (<https://github.com/nextest-rs/nextest/issues/842>). They said that an integrated solution
//! would be a lot of work, and pointed to the `--cargo-metadata` and `--binaries-metadata` options
//! of `cargo nextest run` instead (<https://github.com/nextest-rs/nextest/discussions/2421>).
//!
//! The two options take the output of `cargo metadata` and the list of test binaries that a Cargo
//! build would write (<https://nexte.st/docs/ci-features/archiving/>). `@cargo_packages` writes
//! the first file for the whole workspace, and the runner writes the second for the target's test
//! binaries. It then maps Bazel's test protocol (<https://bazel.build/reference/test-encyclopedia>)
//! to nextest's options and runs `cargo nextest run`. The runner's arguments go to nextest
//! unchanged, so `--test_arg=--help` prints nextest's help.
//!
//! The runner is a Rust program rather than a shell script because Windows machines don't always
//! have a shell.

// The workspace's `clippy.toml` bans `std::process::Command` in favor of `mirrord-command`, which
// finds the `.cmd` and `.bat` shims of bare program names on Windows. The runner starts programs
// by their paths, so it doesn't need that.
//
// Every test depends on the runner, so depending on `mirrord-command` would also rerun every test
// whenever that crate changed.
#![expect(
    clippy::disallowed_methods,
    reason = "runner invokes resolved tool paths directly and avoids depending on mirrord-command"
)]

#[cfg(unix)]
use std::ffi::c_int;
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use anyhow::Context;
use nextest_metadata::{
    BinaryListSummary, BuildPlatform, BuildPlatformsSummary, HostPlatformSummary,
    PlatformLibdirSummary, RustBinaryId, RustBuildMetaSummary, RustTestBinaryKind,
    RustTestBinarySummary,
};
#[cfg(unix)]
use nix::sys::signal::{self, SigHandler, Signal};
use serde::Deserialize;
use target_spec::summaries::PlatformSummary;
use walkdir::WalkDir;

/// The prefix of the environment variables that `rust_nextest_test` and `rust_nextest_suite` pass
/// the runner's settings in, like `BAZEL_NEXTEST_BINARIES`. The settings aren't command-line
/// options, because every argument goes to nextest, and an option of the runner could have the same
/// name as one of nextest's, like `--config`.
const SETTINGS_PREFIX: &str = "BAZEL_NEXTEST_";

/// Returns the file at the runfiles path `path`, like `_main/Cargo.toml`.
///
/// Windows doesn't always accept `/` in a path that also has `\`, so each component of `path` is
/// joined on its own.
fn runfile(runfiles: &Path, path: &str) -> PathBuf {
    runfiles.join(path.split('/').collect::<PathBuf>())
}

/// Returns `program` in a form that Windows can start even when its path is long, as the paths in
/// the runfiles often are. Windows only starts a program with a long path when the path is
/// verbatim (`\\?\`), and the standard library adds that prefix when it opens a file but not when
/// it starts a program.
///
/// A short path stays unchanged, because a program may not expect a verbatim path as its own.
fn startable_program(program: PathBuf) -> PathBuf {
    /// The length from which a program's path counts as long: `MAX_PATH`, 260, less the 4
    /// characters of the verbatim prefix, as Bazel counts it
    /// (<https://github.com/bazelbuild/bazel/issues/12310>).
    const LONG_PATH_LENGTH: usize = 256;

    if !cfg!(windows) {
        return program;
    }

    // Windows reads `/` and `..` literally in a verbatim path, so `absolute` normalizes it first.
    let Ok(absolute) = std::path::absolute(&program) else {
        return program;
    };

    let path = absolute.as_os_str();

    // A path that starts with `\\` is either verbatim already or a network share, which takes the
    // `\\?\UNC\` prefix instead.
    if path.len() < LONG_PATH_LENGTH || path.as_encoded_bytes().starts_with(br"\\") {
        return program;
    }

    let mut verbatim = OsString::from(r"\\?\");
    verbatim.push(path);

    PathBuf::from(verbatim)
}

/// Keeps this program running when Bazel stops the test, so that it can still copy nextest's JUnit
/// report. When a test times out, Bazel sends SIGTERM to the test's process group, and nextest then
/// stops the tests and writes its report.
#[cfg(unix)]
fn outlive_termination_signals() -> nix::Result<()> {
    // `execve` keeps ignored signals ignored but resets handlers to the default, so with a handler
    // rather than `SIG_IGN`, nextest and the tests still react to these signals.
    extern "C" fn do_nothing(_signal: c_int) {}

    for termination in [Signal::SIGHUP, Signal::SIGINT, Signal::SIGTERM] {
        // SAFETY: `do_nothing` is a valid signal handler, and doing nothing is async-signal-safe.
        unsafe { signal::signal(termination, SigHandler::Handler(do_nothing)) }?;
    }

    Ok(())
}

/// Returns nextest's `global-timeout` in seconds, which ends the run shortly before Bazel's timeout
/// for the target, or `None` outside `bazel test`.
///
/// When the global timeout runs out, nextest stops the tests that are still running and writes a
/// JUnit report that names them. Bazel's timeout alone would lose that report on Windows, because
/// Bazel kills a test there without a signal that nextest could react to.
fn global_timeout() -> Option<u64> {
    /// The most seconds that nextest gets to stop the tests and write the report. Stopping a test
    /// waits for the profile's `slow-timeout.grace-period`, 10 seconds by default.
    const MARGIN: u64 = 15;

    let timeout: u64 = env::var("TEST_TIMEOUT").ok()?.parse().ok()?;

    Some(timeout - MARGIN.min(timeout / 4))
}

/// A test binary of the run, as `NextestInfo` in `nextest.bzl` describes it.
#[derive(Deserialize)]
struct TestBinary {
    /// The binary's ID in nextest, like `mirrord-layer-tests::c_stat`.
    id: RustBinaryId,

    /// The kind of the binary's Cargo target, like `test` or `lib`.
    kind: RustTestBinaryKind,

    /// The name of the binary's Cargo target.
    name: String,

    /// The `package_id` of the binary's Cargo package in the workspace's metadata.
    package_id: String,

    /// The binary's path in the runfiles.
    path: String,
}

fn setting(name: &str) -> anyhow::Result<String> {
    let variable = format!("{SETTINGS_PREFIX}{name}");

    env::var(&variable).with_context(|| {
        format!("{variable} isn't set, which the rule of a test sets for the `test` mode")
    })
}

fn main() -> anyhow::Result<ExitCode> {
    // `Runfiles::create` would look files up in the runfiles' `MANIFEST`, whose paths lead out of
    // the runfiles directory. But nextest runs the tests in the workspace's root, which must be in
    // the directory, next to the tests' data.
    let runfiles = runfiles::find_runfiles_dir().context("can't find the test's runfiles")?;
    let nextest = runfile(&runfiles, &setting("NEXTEST")?);
    let config = runfile(&runfiles, &setting("CONFIG")?);
    let cargo_metadata = runfile(&runfiles, &setting("CARGO_METADATA")?);
    let workspace_manifest = runfile(&runfiles, &setting("WORKSPACE_MANIFEST")?);
    let workspace_root = workspace_manifest
        .parent()
        .context("the workspace's manifest has no directory")?;

    // nextest's files go to a directory in the test's temporary directory (`TEST_TMPDIR`), or in
    // the system's one when the test runs outside `bazel test`. The directory lives until the end
    // of `main`, which copies nextest's report out of it.
    let temp_directory = env::var_os("TEST_TMPDIR").map_or_else(env::temp_dir, PathBuf::from);
    let work_directory = tempfile::Builder::new()
        .prefix("nextest-")
        .tempdir_in(&temp_directory)
        .with_context(|| format!("can't create a directory in {}", temp_directory.display()))?;
    let work = work_directory.path();

    let binaries: Vec<TestBinary> = serde_json::from_str(&setting("BINARIES")?)
        .with_context(|| format!("{SETTINGS_PREFIX}BINARIES isn't a list of test binaries"))?;

    // nextest adds the toolchain's library directory to the tests' library path, and warns when
    // it's missing. Bazel links the standard library statically, so an empty directory is enough.
    let libdir = work.join("libdir");
    fs::create_dir_all(&libdir).with_context(|| format!("can't create {}", libdir.display()))?;

    let platform = PlatformSummary::new(setting("TRIPLE")?);

    // What `cargo nextest list --list-type binaries-only` would write after a build.
    let binary_list = BinaryListSummary {
        rust_build_meta: RustBuildMetaSummary {
            target_directory: work.join("target").try_into()?,
            platforms: Some(BuildPlatformsSummary {
                host: HostPlatformSummary {
                    platform: platform.clone(),
                    libdir: PlatformLibdirSummary::Available {
                        path: libdir.try_into()?,
                    },
                },
                targets: Vec::new(),
            }),
            target_platforms: vec![platform],
            ..RustBuildMetaSummary::default()
        },
        rust_binaries: binaries
            .into_iter()
            .map(|binary| {
                let summary = RustTestBinarySummary {
                    binary_id: binary.id,
                    binary_name: binary.name,
                    package_id: binary.package_id,
                    kind: binary.kind,
                    binary_path: runfile(&runfiles, &binary.path).try_into()?,
                    build_platform: BuildPlatform::Target,
                };

                anyhow::Ok((summary.binary_id.clone(), summary))
            })
            .collect::<anyhow::Result<_>>()?,
    };

    let binaries_metadata = work.join("binaries-metadata.json");
    fs::write(&binaries_metadata, serde_json::to_string(&binary_list)?)
        .with_context(|| format!("can't write {}", binaries_metadata.display()))?;

    // nextest's store, which holds the JUnit report, defaults to a directory under the workspace's
    // root, in the runfiles. A test shouldn't write to its runfiles
    // (<https://bazel.build/reference/test-encyclopedia>), so the store goes to the work directory.
    let store = work.join("store");

    let global_timeout =
        global_timeout().map_or_default(|seconds| format!(r#"global-timeout = "{seconds}s""#));

    // Defaults that `.config/nextest.toml` can override. The store's path is a TOML string that
    // `toml` escapes, since a path can hold any character, like the `\` of a Windows path or the `'`
    // of a user's name.
    let tool_config = work.join("bazel.toml");
    fs::write(
        &tool_config,
        format!(
            r#"
            [store]
            dir = {store}

            [profile.default]
            test-threads = {test_threads}
            {global_timeout}

            [profile.default.junit]
            path = "junit.xml"
            "#,
            store = toml::Value::String(store.display().to_string()),
            test_threads = setting("TEST_THREADS")?,
        ),
    )
    .with_context(|| format!("can't write {}", tool_config.display()))?;

    let mut command = Command::new(startable_program(nextest.clone()));

    // Scenario coverage checks list the tests using the same binaries and metadata as a run.
    let list = env::var_os("NEXTEST_LIST").is_some();
    command
        .args(["nextest", if list { "list" } else { "run" }])
        .arg("--cargo-metadata")
        .arg(&cargo_metadata)
        .arg("--binaries-metadata")
        .arg(&binaries_metadata)
        .arg("--workspace-remap")
        .arg(workspace_root)
        .arg("--config-file")
        .arg(config)
        .arg("--tool-config-file")
        .arg(format!("bazel:{}", tool_config.display()));

    // Bazel's test setup puts `.` first in `PATH`, and nextest runs each test in its package's
    // directory, where a test binary like the layer tests' `bash` would shadow the real program.
    if let Some(path) = env::var_os("PATH") {
        let path = env::split_paths(&path).filter(|directory| directory != Path::new("."));
        command.env("PATH", env::join_paths(path)?);
    }

    if let (Ok(total), Ok(index)) = (env::var("TEST_TOTAL_SHARDS"), env::var("TEST_SHARD_INDEX")) {
        // Touching the status file tells Bazel that the test supports sharding, and Bazel fails a
        // shard that doesn't touch it.
        if let Some(status_file) = env::var_os("TEST_SHARD_STATUS_FILE") {
            fs::write(&status_file, "")
                .with_context(|| format!("can't write {}", Path::new(&status_file).display()))?;
        }

        let index: u32 = index.parse().context("TEST_SHARD_INDEX isn't a number")?;

        // `slice:` splits the tests evenly between the shards, and `hash:` would leave the shards
        // of a binary with few tests uneven.
        command
            .arg("--partition")
            .arg(format!("slice:{}/{total}", index + 1));
    }

    // Without Bazel's `--test_runner_fail_fast`, nextest's default applies, which also fails fast.
    if !list && env::var("TESTBRIDGE_TEST_RUNNER_FAIL_FAST").as_deref() == Ok("1") {
        command.arg("--fail-fast");
    }

    // Bazel's `--test_filter` becomes nextest's filter, which must come before the arguments from
    // `--test_arg`, because they may end with `--` and arguments for the test binary.
    if let Ok(filter) = env::var("TESTBRIDGE_TEST_ONLY") {
        command.arg(filter);
    }

    command.args(env::args_os().skip(1));

    // nextest fails a run without tests, but a target, shard or `--test_filter` without tests
    // should pass, as a libtest binary without tests does.
    if env::var_os("NEXTEST_NO_TESTS").is_none() {
        command.env("NEXTEST_NO_TESTS", "pass");
    }

    // The tests find their data in the runfiles (`mirrord-runfiles`). nextest runs
    // each test in its package's directory rather than in the runfiles' root, so the tests can't
    // find the runfiles on their own.
    command.env("RUNFILES_DIR", &runfiles);

    for (name, _) in env::vars_os() {
        if name
            .as_encoded_bytes()
            .starts_with(SETTINGS_PREFIX.as_bytes())
        {
            command.env_remove(name);
        }
    }

    #[cfg(unix)]
    outlive_termination_signals().context("can't handle the termination signals")?;

    // nextest runs from the work directory, so that it doesn't read the workspace's
    // `.cargo/config.toml`, which is for Cargo builds.
    let status = command
        .current_dir(work)
        .status()
        .with_context(|| format!("can't run {}", nextest.display()))?;

    // Bazel keeps the file at `XML_OUTPUT_FILE` as the target's `test.xml`, and otherwise writes
    // one with a single test case for the whole target.
    if !list
        && let Some(xml_output) = env::var_os("XML_OUTPUT_FILE")
        // The store holds no other XML file, so this finds nextest's report under any name.
        && let Some(report) = WalkDir::new(&store)
            .into_iter()
            .filter_map(Result::ok)
            .find(|entry| {
                entry.file_type().is_file()
                    && entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "xml")
            })
    {
        fs::copy(report.path(), &xml_output).with_context(|| {
            format!(
                "can't copy {} to {}",
                report.path().display(),
                Path::new(&xml_output).display()
            )
        })?;
    }

    Ok(match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}
