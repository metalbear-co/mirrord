//! The download of the operator manifest, which `mirrord operator install` and `mirrord operator
//! uninstall` share, on a network where connections stall.

use std::{ops::Not, process::Stdio};

use mirrord_command::resolve_tokio_command;
use serde_json::json;
use tokio::net::TcpListener;

/// Runs `mirrord operator uninstall`, which downloads the manifest before it calls the cluster,
/// behind a proxy that takes the first connection and never answers it, and that closes the later
/// ones.
///
/// Without a limit on the wait for the first connection, the command never ends.
#[tokio::test]
async fn stalled_download_is_tried_again_and_then_fails() {
    let directory = tempfile::tempdir().unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());

    // The command creates a client for this cluster, but never gets to call it.
    let kubeconfig = directory.path().join("kubeconfig.json");
    std::fs::write(
        &kubeconfig,
        serde_json::to_vec(&json!({
            "apiVersion": "v1",
            "kind": "Config",
            "clusters": [{"name": "fixture", "cluster": {"server": "http://127.0.0.1:1"}}],
            "users": [{"name": "fixture", "user": {}}],
            "contexts": [{"name": "fixture", "context": {"cluster": "fixture", "user": "fixture"}}],
            "current-context": "fixture"
        }))
        .unwrap(),
    )
    .unwrap();

    let command = resolve_tokio_command(mirrord_runfiles::runfile_program("cli/mirrord"))
        .current_dir(directory.path())
        .env("KUBECONFIG", &kubeconfig)
        .env("HTTPS_PROXY", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env("MIRRORD_PROGRESS_MODE", "off")
        .env("MIRRORD_TELEMETRY", "false")
        .env("MIRRORD_CHECK_VERSION", "false")
        .args(["operator", "uninstall", "--yes", "--context", "fixture"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::pin!(command);

    let mut stalled = None;
    let mut retries = 0;
    let output = loop {
        tokio::select! {
            output = &mut command => break output.unwrap(),
            connection = proxy.accept() => {
                let (connection, _) = connection.unwrap();
                if stalled.is_none() {
                    stalled = Some(connection);
                } else {
                    retries += 1;
                }
            }
        }
    };

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success().not(), "{stderr}");
    assert!(
        stderr.contains("https://metalbear-co.github.io/charts/index.yaml"),
        "the error names the download that failed: {stderr}"
    );
    assert_eq!(retries, 2, "{stderr}");
}
