#![cfg(target_family = "unix")]

use std::path::Path;

use nix::unistd::gethostname;
use rstest::rstest;

use mirrord_layer_tests::*;

/// Without `feature.hostname`, the program gets the local hostname, and the layer reads nothing
/// from the remote. The bash test checks the remote hostname that the program gets with it.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn hostname_stays_local_without_feature_hostname(#[case] layer: Layer, config_dir: &Path) {
    let program = Application::DynamicApp(
        python(),
        vec![
            "-c".to_owned(),
            "import socket; print(socket.gethostname())".to_owned(),
        ],
    );
    let (mut process, mut intproxy) = program
        .start_process(layer, vec![], Some(&config_dir.join("hostname_off.json")))
        .await;

    // Under the seccomp layer, `try_recv` would answer a read of the remote `/etc/hostname`
    // itself, and the program would print the remote hostname. The intproxy is gone once the
    // program has exited.
    assert_eq!(intproxy.try_recv().await, None);
    process.wait_assert_success().await;
    let local = gethostname().unwrap().into_string().unwrap();
    assert_eq!(process.get_stdout().await, format!("{local}\n"));
}
