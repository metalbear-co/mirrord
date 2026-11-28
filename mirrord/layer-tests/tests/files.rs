#![cfg(target_os = "linux")]
//! The tests of remote files that hold for both layers: what the programs read from remote files
//! and directories, and which paths the configuration keeps local, for the program itself and for
//! the processes that it starts.
//!
//! The test plays an agent with a few remote files, see [`TestIntProxy::serve_files`]. The
//! programs of `apps/files` check what they read themselves.

use std::{fs, path::Path};

use mirrord_layer_tests::*;
use mirrord_protocol::file::DirEntryInternal;
use rstest::rstest;

/// The content of the remote file that the tests serve.
const REMOTE_CONTENT: &str = "Hello from the remote filesystem!\n";

/// The configuration of the tests that keep the files local, except for the files under
/// `/remote`, which go to the remote.
const REMOTE_DIR_ENV: [(&str, &str); 2] = [
    ("MIRRORD_FILE_MODE", "localwithoverrides"),
    ("MIRRORD_FILE_READ_WRITE_PATTERN", "^/remote(/|$)"),
];

/// Starts the given build of the program `name` of `apps/files` under `layer`, with `args` and
/// the extra environment `env`.
async fn start<'a>(
    layer: Layer,
    flavor: Flavor,
    name: &str,
    args: impl IntoIterator<Item = &'a str>,
    env: Vec<(&str, &str)>,
) -> (TestProcess, TestIntProxy) {
    let program = program("layer-tests/apps/files", name, flavor);

    Application::DynamicApp(
        program.to_string_lossy().into_owned(),
        args.into_iter().map(str::to_owned).collect(),
    )
    .start_process(layer, env, None)
    .await
}

/// The remote `/etc/hostname`, which the tests that run a shell serve too: the shell asks for the
/// hostname when it starts, and the `LD_PRELOAD` layer then reads the remote file. The seccomp
/// layer reads it too, but [`TestIntProxy::try_recv`] answers that read by itself.
const HOSTNAME: (&str, &[u8]) = ("/etc/hostname", b"remote-hostname\n");

/// Starts `sh -c <script> sh <args>` under `layer`, with the extra environment `env`.
async fn start_shell(
    layer: Layer,
    script: &str,
    args: &[&str],
    env: Vec<(&str, &str)>,
) -> (TestProcess, TestIntProxy) {
    let args = ["-c", script, "sh"]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();

    Application::DynamicApp("sh".to_owned(), args)
        .start_process(layer, env, None)
        .await
}

/// The program reads a remote file with `read`, `pread`, `readv`, `preadv` and `lseek`, and gets
/// the file's content at the offsets that it asks for.
#[rstest]
#[case::preload(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[case::seccomp_go(Layer::Seccomp, Flavor::Go)]
#[tokio::test]
async fn read_remote_file(#[case] layer: Layer, #[case] flavor: Flavor) {
    let path = "/remote/hello.txt";
    let (mut process, mut intproxy) = start(
        layer,
        flavor,
        "read-file",
        [path, REMOTE_CONTENT],
        REMOTE_DIR_ENV.to_vec(),
    )
    .await;

    let status = intproxy
        .serve_files(&[(path, REMOTE_CONTENT.as_bytes())], process.wait())
        .await;
    assert!(status.success(), "the program failed: {status}");
}

/// The program lists a remote directory, and gets the directory's entries.
#[rstest]
#[case::preload(Layer::Preload, Flavor::Glibc)]
#[case::seccomp_glibc(Layer::Seccomp, Flavor::Glibc)]
#[case::seccomp_musl(Layer::Seccomp, Flavor::Musl)]
#[tokio::test]
async fn list_remote_dir(#[case] layer: Layer, #[case] flavor: Flavor) {
    let (mut process, mut intproxy) = start(
        layer,
        flavor,
        "list-dir",
        ["/remote", "config", "data", "hello.txt"],
        REMOTE_DIR_ENV.to_vec(),
    )
    .await;

    let entry = |name: &str, kind: u8| DirEntryInternal {
        inode: 1,
        position: 0,
        name: name.to_owned(),
        file_type: kind,
    };
    let entries = vec![
        entry(".", libc::DT_DIR),
        entry("..", libc::DT_DIR),
        entry("config", libc::DT_DIR),
        entry("data", libc::DT_DIR),
        entry("hello.txt", libc::DT_REG),
    ];
    intproxy.expect_dir_listing("/remote", 0x7e, entries).await;
    process.wait_assert_success().await;
}

/// The paths that the configuration doesn't send to the remote stay local, even when they lead
/// to `/remote` lexically, because the layers match the path as the program gives it. The local
/// `/remote/hello.txt` doesn't exist, so the last `cat` fails.
#[rstest]
#[case::preload(Layer::Preload)]
#[case::seccomp(Layer::Seccomp)]
#[tokio::test]
async fn configuration_decides_what_is_remote(#[case] layer: Layer) {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("local.txt");
    fs::write(&local, "local\n").unwrap();
    let script = r#"cat "$1"; cat /remote/hello.txt; cat /tmp/../remote/hello.txt"#;
    let (mut process, mut intproxy) = start_shell(
        layer,
        script,
        &[local.to_str().unwrap()],
        REMOTE_DIR_ENV.to_vec(),
    )
    .await;

    let status = intproxy
        .serve_files(
            &[("/remote/hello.txt", REMOTE_CONTENT.as_bytes()), HOSTNAME],
            process.wait(),
        )
        .await;
    assert!(!status.success(), "the program should fail");
    assert_eq!(
        process.get_stdout().await,
        format!("local\n{REMOTE_CONTENT}")
    );
}

/// A script in which `cat` prints the file, and then the shell prints the line that it read from
/// the file itself.
const CAT_THEN_SHELL: &str = r#"cat "$1" && read -r line < "$1" && echo "sh: $line""#;

/// A script in which the shell prints the line that it read from the file itself, and then turns
/// into `cat` in the same process, and `cat` prints the file.
const SHELL_THEN_EXEC_CAT: &str = r#"read -r line < "$1" && echo "sh: $line" && exec cat "$1""#;

/// A skipped process reads the local file, and a process that isn't skipped reads the remote file
/// at the same path. This also holds when one process turns into the other with `exec`, because
/// the layers decide again whether to skip the new program.
#[rstest]
#[case::parent_skipped(CAT_THEN_SHELL, "sh", "remote\nsh: local\n")]
#[case::program_skipped(CAT_THEN_SHELL, "cat", "local\nsh: remote\n")]
#[case::exec_into_a_skipped_program(SHELL_THEN_EXEC_CAT, "cat", "sh: remote\nlocal\n")]
#[case::exec_out_of_a_skipped_program(SHELL_THEN_EXEC_CAT, "sh", "sh: local\nremote\n")]
#[tokio::test]
async fn skipped_processes_see_local_files(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[case] script: &str,
    #[case] skipped: &str,
    #[case] expected: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("same.txt");
    fs::write(&path, "local\n").unwrap();
    let path = path.to_str().unwrap();
    let pattern = format!("^{path}$");
    let env = vec![
        ("MIRRORD_FILE_MODE", "localwithoverrides"),
        ("MIRRORD_FILE_READ_WRITE_PATTERN", pattern.as_str()),
        ("MIRRORD_SKIP_PROCESSES", skipped),
    ];
    let (mut process, mut intproxy) = start_shell(layer, script, &[path], env).await;

    let status = intproxy
        .serve_files(&[(path, b"remote\n"), HOSTNAME], process.wait())
        .await;
    assert!(status.success(), "the program failed: {status}");
    assert_eq!(process.get_stdout().await, expected);
}

/// The paths in the home directory that the layers report as not found, such as `~/.kube`, are
/// the ones in the `HOME` that the process was executed with, so `cat` fails although the file
/// exists locally, and nothing reaches the remote.
#[rstest]
#[case::preload(Layer::Preload)]
#[case::seccomp(Layer::Seccomp)]
#[tokio::test]
async fn processes_get_their_own_home_directory(#[case] layer: Layer) {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".kube")).unwrap();
    fs::write(home.path().join(".kube/config"), "local\n").unwrap();
    let (mut process, mut intproxy) = start_shell(
        layer,
        r#"HOME="$1" exec cat "$1/.kube/config""#,
        &[home.path().to_str().unwrap()],
        vec![],
    )
    .await;

    let status = intproxy.serve_files(&[HOSTNAME], process.wait()).await;
    assert!(!status.success(), "`cat` should fail");
    process
        .assert_stderr_contains("No such file or directory")
        .await;
}

/// The temporary directory that the layers keep local is the one in the `TMPDIR` that the process
/// was executed with, although the fs mode `read` sends the other paths to the remote. The file
/// doesn't exist locally, so `cat` fails, and nothing reaches the remote.
#[rstest]
#[case::preload(Layer::Preload)]
#[case::seccomp(Layer::Seccomp)]
#[tokio::test]
async fn processes_get_their_own_temporary_directory(#[case] layer: Layer) {
    let tmpdir = Path::new("/mirrord-tmpdir");
    assert!(!tmpdir.exists(), "/mirrord-tmpdir should not exist");
    let (mut process, mut intproxy) = start_shell(
        layer,
        r#"TMPDIR="$1" exec cat "$1/object""#,
        &[tmpdir.to_str().unwrap()],
        vec![("MIRRORD_FILE_MODE", "read")],
    )
    .await;

    let status = intproxy.serve_files(&[HOSTNAME], process.wait()).await;
    assert!(!status.success(), "`cat` should fail");
    process
        .assert_stderr_contains("No such file or directory")
        .await;
}
