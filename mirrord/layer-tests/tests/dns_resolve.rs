#![warn(clippy::indexing_slicing)]

use rstest::rstest;

use mirrord_layer_tests::*;

#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_dns_resolve(
    #[case] layer: Layer,
    #[values(Application::RustDnsResolve)] application: Application,
) {
    let (mut test_process, mut intproxy) = application
        .start_process(layer, vec![("MIRRORD_REMOTE_DNS", "true")], None)
        .await;

    intproxy.answer_names([("github.com", "93.184.216.34".parse().unwrap())]);
    assert_eq!(intproxy.try_recv().await, None);
    assert_eq!(
        intproxy.resolved_names(),
        ["github.com", "nonexistent-domain"]
    );

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
