#![cfg(target_family = "unix")]

use std::path::Path;

use mirrord_protocol::{
    ClientMessage, DaemonMessage, ResponseError,
    outgoing::{
        DaemonConnectV2, LayerConnectV2, SocketAddress, UnixAddr,
        tcp::{DaemonTcpOutgoing, LayerTcpOutgoing},
    },
};
use rstest::rstest;

use mirrord_layer_tests::*;

/// Regression test for outgoing Unix pathname address lengths. The C app calls
/// `connect(2)` with an exact length, a padded `sockaddr_un`, and PHP's
/// `offsetof(sockaddr_un, sun_path) + strlen(path)` length. All three represent
/// the same pathname to the kernel but socket2 needs the terminating NUL in its
/// logical address length to retain the final path byte. The fourth uses libuv's
/// 255-byte length, which is larger than `sockaddr_storage` and used to overflow
/// the `LD_PRELOAD` layer's stack. The seccomp layer fails that connect with `EINVAL` without
/// sending it, as the kernel does.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn unix_connect_addrlen_normalizes_pathname(
    #[case] layer: Layer,
    #[values(Application::UnixConnectAddrlen)] application: Application,
    config_dir: &Path,
) {
    let config_path = config_dir.join("unix_streams.json");
    let (mut test_process, mut intproxy) = application
        .start_process(layer, vec![], Some(&config_path))
        .await;

    let expected_path = std::path::PathBuf::from("/tmp/mirrord_test_uds_addrlen.sock");

    let labels: &[&str] = match layer {
        Layer::Preload => &["exact", "padded", "php-style", "libuv-style"],
        #[cfg(target_os = "linux")]
        Layer::Seccomp => &["exact", "padded", "php-style"],
    };
    for label in labels {
        let msg = intproxy.recv().await;
        let ClientMessage::TcpOutgoing(LayerTcpOutgoing::ConnectV2(LayerConnectV2 {
            uid,
            remote_address: SocketAddress::Unix(UnixAddr::Pathname(path)),
        })) = msg
        else {
            panic!("[{label}] unexpected message: {msg:?}");
        };

        assert_eq!(
            path, expected_path,
            "[{label}] layer forwarded an incomplete or null-padded unix socket path"
        );

        intproxy
            .send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::ConnectV2(
                DaemonConnectV2 {
                    uid,
                    connect: Err(ResponseError::NotImplemented),
                },
            )))
            .await;
    }

    test_process.wait_assert_success().await;
}
