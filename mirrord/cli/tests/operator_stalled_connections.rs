//! The `mirrord operator` commands on a network where connections open but then stall.
//!
//! Without a limit on the wait for a response, none of these commands ever ends.

use std::{
    ops::Not,
    path::Path,
    process::{Output, Stdio},
    time::{Duration, Instant},
};

use mirrord_command::resolve_tokio_command;
use serde_json::json;
use tokio::{net::TcpListener, process::Command};

/// Listens on a free local port and returns the listener with its URL. The system completes the
/// connections, but nothing ever answers them.
async fn silent_server() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    (listener, url)
}

/// `mirrord operator` with the given arguments, and `cluster` as the API server of its kubecontext.
fn mirrord_operator(directory: &Path, cluster: &str, arguments: &[&str]) -> Command {
    let kubeconfig = directory.join("kubeconfig.json");
    std::fs::write(
        &kubeconfig,
        serde_json::to_vec(&json!({
            "apiVersion": "v1",
            "kind": "Config",
            "clusters": [{"name": "fixture", "cluster": {"server": cluster}}],
            "users": [{"name": "fixture", "user": {}}],
            "contexts": [{"name": "fixture", "context": {"cluster": "fixture", "user": "fixture"}}],
            "current-context": "fixture"
        }))
        .unwrap(),
    )
    .unwrap();

    let mut command = resolve_tokio_command(mirrord_runfiles::runfile_program("cli/mirrord"));
    command
        .current_dir(directory)
        // The user's own global config can select another kubecontext.
        .env("HOME", directory)
        .env("USERPROFILE", directory)
        .env("KUBECONFIG", kubeconfig)
        .env("MIRRORD_PROGRESS_MODE", "off")
        .env("MIRRORD_TELEMETRY", "false")
        .env("MIRRORD_CHECK_VERSION", "false")
        .arg("operator")
        .args(arguments)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
        command.env_remove(proxy).env_remove(proxy.to_lowercase());
    }

    command
}

fn assert_failed_with(output: &Output, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success().not(), "{stderr}");
    assert!(stderr.contains(message), "{stderr}");
}

/// Runs `mirrord operator uninstall`, which downloads the manifest before it calls the cluster,
/// behind a proxy that never answers the first connection and closes the later ones.
///
/// The first retry has to come within 20 seconds, since the limit on opening a connection ends the
/// first try before the 30 seconds without a response do.
#[tokio::test]
async fn stalled_download_is_tried_again_and_then_fails() {
    let directory = tempfile::tempdir().unwrap();
    let (proxy, proxy_url) = silent_server().await;
    let command = mirrord_operator(
        directory.path(),
        "http://127.0.0.1:1",
        &["uninstall", "--yes"],
    )
    .env("HTTPS_PROXY", proxy_url)
    .output();
    tokio::pin!(command);

    let mut stalled = None;
    let mut first_retry_after = None;
    let mut retries = 0;
    let output = loop {
        tokio::select! {
            output = &mut command => break output.unwrap(),
            connection = proxy.accept() => {
                let (connection, _) = connection.unwrap();
                if let Some((_, since)) = &stalled {
                    first_retry_after.get_or_insert_with(|| Instant::elapsed(since));
                    retries += 1;
                } else {
                    stalled = Some((connection, Instant::now()));
                }
            }
        }
    };

    assert_failed_with(&output, "https://metalbear-co.github.io/charts/index.yaml");
    assert_eq!(retries, 2);
    let first_retry_after = first_retry_after.unwrap();
    assert!(
        first_retry_after < Duration::from_secs(20),
        "{first_retry_after:?}"
    );
}

#[tokio::test]
async fn signup_fails_when_the_app_never_answers() {
    let directory = tempfile::tempdir().unwrap();
    let (_app, app_url) = silent_server().await;

    let output = mirrord_operator(
        directory.path(),
        "http://127.0.0.1:1",
        &["signup", "--no-hint", "--app-url", &app_url],
    )
    .output()
    .await
    .unwrap();

    assert_failed_with(&output, "failed to start a trial");
}

#[tokio::test]
async fn install_fails_when_the_cluster_never_answers() {
    let directory = tempfile::tempdir().unwrap();
    let (_cluster, cluster_url) = silent_server().await;

    let output = mirrord_operator(
        directory.path(),
        &cluster_url,
        &["install", "--yes", "--api-key", "fixture"],
    )
    .output()
    .await
    .unwrap();

    assert_failed_with(
        &output,
        "failed to check the cluster for an existing mirrord operator",
    );
}
