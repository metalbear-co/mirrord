#![cfg(target_family = "unix")]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64",)
))]

use rstest::rstest;

use mirrord_layer_tests::*;
use mirrord_protocol::tcp::{LayerTcpSteal, StealType};

#[rstest]
#[tokio::test]
async fn test_dlopen_cgo(
    #[values(Layer::Preload, Layer::Seccomp)] layer: Layer,
    #[values(Application::DlopenCgo)] application: Application,
) {
    use mirrord_protocol::ClientMessage;

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("dlopen_cgo.json");
    let config = serde_json::json!({
        "feature": {
            "network": {
                "incoming": {
                    "mode": "steal"
                }
            }
        },
        "experimental": {
            "dlopen_cgo": true
        }
    });
    tokio::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap())
        .await
        .expect("failed to saving layer config to tmp file");

    let (mut test_process, mut intproxy) = application
        .start_process(
            layer,
            vec![("MIRRORD_LOG", "mirrord=warn")],
            Some(&config_path),
        )
        .await;

    let message = intproxy.recv().await;
    let steal_type = match message {
        ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(steal_type)) => steal_type,
        other => panic!("unexpected message received from the app: {other:?}"),
    };
    assert_eq!(steal_type, StealType::All(23333));

    test_process
        .child
        .kill()
        .await
        .expect("failed to kill the app");
}
