//! The layer never writes to its process's standard handles.
//!
//! A parent that reads a child's piped stderr only once `CreateProcess` returns would leave a
//! layer write there blocked on a full pipe, inside `DllMain`, until mirrord's injection timeout.
//! So every line the layer has goes to its log instead: trace events, notices, panics, and the
//! directives `MIRRORD_LOG` holds that do not parse.

use std::path::{Path, PathBuf};

use mirrord_layer_lib::logging::{MIRRORD_LAYER_LOG_PATH, init_tracing_sinks, report_notice};
use mirrord_utils_win::layer_log::{
    LaunchIdentity, LogName, MIRRORD_LAYER_LAUNCH_ID, MIRRORD_LAYER_SESSION_ID,
};

use super::startup::{ISOLATED, spawn_isolated};

/// The session and launch the parent half hands the layer's half, as a launcher would.
const SESSION: &str = "00000000075bcd15";
const LAUNCH: &str = "0000000000003039";

/// A `MIRRORD_LOG` directive that does not parse.
const BAD_DIRECTIVE: &str = "not a=directive=at all";

/// With trace logging on and a bad directive in `MIRRORD_LOG`, the layer's trace events, its
/// notices, a panic inside it and the bad directive all reach its log, named after the identity
/// its creator gave it, and not one byte reaches its stderr.
#[test]
fn the_layer_writes_nothing_to_its_own_stderr() {
    let directory = tempfile::tempdir().expect("temp dir");
    let child = spawn_isolated(
        "tests::stdio::isolated_layer_output",
        &[
            (
                MIRRORD_LAYER_LOG_PATH,
                directory.path().to_string_lossy().into_owned(),
            ),
            ("MIRRORD_LOG", format!("mirrord=trace,{BAD_DIRECTIVE}")),
            (MIRRORD_LAYER_SESSION_ID, SESSION.to_owned()),
            (MIRRORD_LAYER_LAUNCH_ID, LAUNCH.to_owned()),
        ],
    );
    let pid = child.id();
    let output = child.wait_with_output().expect("child");

    assert!(
        output.status.success(),
        "the layer's half passed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "",
        "the layer wrote to its process's stderr"
    );

    let logs = std::fs::read_dir(directory.path())
        .expect("the log directory")
        .map(|entry| entry.expect("an entry").path())
        .collect::<Vec<PathBuf>>();
    let [log] = logs.as_slice() else {
        panic!("one log for one process, found {logs:?}");
    };
    let name = log
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(LogName::parse)
        .unwrap_or_else(|| panic!("a layer log's name: {log:?}"));
    assert_eq!(name.pid, pid, "named after its process");
    assert_eq!(
        name.identity,
        LaunchIdentity::from_values(Some(SESSION), Some(LAUNCH)),
        "named after the identity its creator gave it"
    );

    let contents = std::fs::read_to_string(log).expect("read the log");
    for expected in [
        "HEADER mirrord layer log, relay=everything",
        "the layer's trace event",
        "NOTICE the layer's notice",
        "NOTICE mirrord-layer panicked at",
        "the layer's panic",
        &format!("NOTICE mirrord-layer is ignoring `{BAD_DIRECTIVE}` in MIRRORD_LOG"),
    ] {
        assert!(
            contents.contains(expected),
            "{expected:?} is missing from the log:\n{contents}"
        );
    }
}

#[test]
#[ignore = "the layer's half of the_layer_writes_nothing_to_its_own_stderr"]
fn isolated_layer_output() {
    assert!(
        std::env::var_os(ISOLATED).is_some(),
        "runs only in the copy `spawn_isolated` starts"
    );

    init_tracing_sinks();
    tracing::trace!("the layer's trace event");
    report_notice(format_args!("the layer's notice"));
    let panicked = std::panic::catch_unwind(|| panic!("the layer's panic"));
    assert!(panicked.is_err());
}

/// What may name a standard handle in the Windows layer's crates, and why it never writes to the
/// layer's process's own stdio. Each entry is a file, relative to `mirrord/`, and the line's text.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "layer-lib/src/logging.rs",
        r#"eprintln!("{message}");"#,
        "Unix only: `report_notice` outside Windows",
    ),
    (
        "layer-lib/src/logging.rs",
        ".with_writer(std::io::stderr)",
        "Unix only: the stderr sink outside Windows",
    ),
    (
        "layer-lib/src/process/windows/console.rs",
        "let handle = GetStdHandle(STD_OUTPUT_HANDLE);",
        "reads the console mode, writes nothing",
    ),
    (
        "layer-lib/src/process/windows/execution/mod.rs",
        "hStdInput: Self::ensure_handle_inheritable(unsafe { GetStdHandle(STD_INPUT_HANDLE) })?,",
        "the CLI's launcher hands its own handles to the program it starts",
    ),
    (
        "layer-lib/src/process/windows/execution/mod.rs",
        "GetStdHandle(STD_OUTPUT_HANDLE)",
        "the CLI's launcher hands its own handles to the program it starts",
    ),
    (
        "layer-lib/src/process/windows/execution/mod.rs",
        "hStdError: Self::ensure_handle_inheritable(unsafe { GetStdHandle(STD_ERROR_HANDLE) })?,",
        "the CLI's launcher hands its own handles to the program it starts",
    ),
    (
        "layer-lib/src/process/windows/execution/mod.rs",
        "let mut stdout = std::io::stdout();",
        "the CLI's launcher announces a debug hold on its own stdout",
    ),
    (
        "utils-win/src/diagnostics/stack.rs",
        "let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };",
        "the CLI's own stack-overflow report",
    ),
];

/// What writes to, or reaches, a process's standard handles.
const STD_HANDLE_CALLS: &[&str] = &[
    "GetStdHandle(",
    "print!(",
    "println!(",
    "dbg!(",
    "io::stderr",
    "io::stdout",
];

/// No code in the Windows layer's crates writes to its process's standard handles, except the
/// sites [`ALLOWED`] names, each with the reason it never runs in the layer.
///
/// Clippy rejects the Rust macros there already; this also catches a raw `GetStdHandle`, and the
/// crash handler's crate, which the CLI shares.
#[test]
fn no_std_handle_writes_in_the_windows_layer_crates() {
    // Read when the test runs: Cargo and Bazel's nextest runner both set it to the package's folder,
    // and under Bazel the sources are this test's runfiles.
    let package = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .expect("CARGO_MANIFEST_DIR, set for every test run");
    let crates = package.parent().expect("the crates' folder");

    let mut found = Vec::new();
    for source in ["layer-win/src", "layer-lib/src", "utils-win/src"] {
        collect_std_handle_calls(crates, &crates.join(source), &mut found);
    }

    let unexplained = found
        .iter()
        .filter(|(file, line)| {
            !ALLOWED
                .iter()
                .any(|(allowed_file, allowed_line, _)| file == allowed_file && line == allowed_line)
        })
        .collect::<Vec<_>>();
    assert!(
        unexplained.is_empty(),
        "these may write to the layer's process's stdio; route them through report_notice or \
         the layer log, or add them to ALLOWED with the reason they never run in the layer:\n\
         {unexplained:#?}"
    );

    let stale = ALLOWED
        .iter()
        .filter(|(allowed_file, allowed_line, _)| {
            !found
                .iter()
                .any(|(file, line)| file == allowed_file && line == allowed_line)
        })
        .collect::<Vec<_>>();
    assert!(
        stale.is_empty(),
        "ALLOWED names lines that are gone: {stale:#?}"
    );
}

/// Adds every code line under `directory` that calls one of [`STD_HANDLE_CALLS`] to `found`, as
/// its file relative to `crates` and its trimmed text.
///
/// Comments, lint reasons and the layer's own test folders are skipped: none of them runs in the
/// layer.
fn collect_std_handle_calls(crates: &Path, directory: &Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(directory).expect("a source folder") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "tests") {
                continue;
            }
            collect_std_handle_calls(crates, &path, found);
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }

        let file = path
            .strip_prefix(crates)
            .expect("under the crates' folder")
            .to_string_lossy()
            .replace('\\', "/");
        let source = std::fs::read_to_string(&path).expect("read a source file");
        for line in source.lines().map(str::trim) {
            let skipped = line.starts_with("//") || line.starts_with("reason =");
            if !skipped && STD_HANDLE_CALLS.iter().any(|call| line.contains(call)) {
                found.push((file.clone(), line.to_owned()));
            }
        }
    }
}
