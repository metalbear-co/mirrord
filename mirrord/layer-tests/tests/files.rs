#![cfg(target_os = "linux")]
//! The tests of remote files that hold for both layers: what the programs read from remote files
//! and directories, and which paths the configuration keeps local.
//!
//! The test plays an agent with a few remote files, see [`TestIntProxy::serve_files`]. The
//! programs of `apps/files` check what they read themselves.

use std::fs;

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
/// hostname when it starts, and the `LD_PRELOAD` layer then reads the remote file.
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
