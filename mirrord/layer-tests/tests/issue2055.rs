#![cfg(target_family = "unix")]

use rstest::rstest;

use mirrord_layer_tests::*;

/// Verify that issue [#2055](https://github.com/metalbear-co/mirrord/issues/2055) is fixed.
/// "DNS Issue on Elixir macOS"
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn issue_2055(#[case] layer: Layer) {
    let application = Application::CIssue2055;
    let env = match layer {
        Layer::Preload => vec![("MIRRORD_REMOTE_DNS", "true")],
        // glibc would try the host's search domains after the mock returns no address.
        #[cfg(target_os = "linux")]
        Layer::Seccomp => vec![("MIRRORD_REMOTE_DNS", "true"), ("LOCALDOMAIN", "")],
    };
    let (mut test_process, mut intproxy) = application.start_process(layer, env, None).await;

    intproxy.answer_names([("metalbear.co/mirrord/", "93.184.216.34".parse().unwrap())]);
    assert_eq!(intproxy.try_recv().await, None);
    // Under the seccomp layer, the app resolves names with libc's resolver, which doesn't query a
    // name with a `/`, because no hostname has one. The `LD_PRELOAD` layer resolves such a name
    // remotely too.
    let resolved: &[&str] = match layer {
        Layer::Preload => &["metalbear.co/mirrord/", "www.invalid.dev"],
        #[cfg(target_os = "linux")]
        Layer::Seccomp => &["www.invalid.dev"],
    };
    assert_eq!(intproxy.resolved_names(), resolved);

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 2055: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 2055: SUCCESS")
        .await;
}
