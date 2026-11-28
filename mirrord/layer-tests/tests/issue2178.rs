#![cfg(target_family = "unix")]

use rstest::rstest;

use mirrord_layer_tests::*;

#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn test_issue2178(
    #[case] layer: Layer,
    #[values(Application::CIssue2178)] application: Application,
) {
    let (mut test_process, mut intproxy) = application
        .start_process(layer, Default::default(), None)
        .await;

    println!("waiting for file request.");

    intproxy
        .expect_file_open_with_read_flag("/app/test.txt", 3)
        .await;
    assert_eq!(intproxy.expect_only_file_read(3).await, 12);
    let file_data = "abcdefgh".as_bytes().to_vec();
    intproxy.answer_file_read(file_data).await;
    intproxy.expect_file_close(3).await;

    test_process.wait_assert_success().await;
    test_process
        .assert_stdout_contains("test issue 2178: START")
        .await;
    test_process
        .assert_stdout_contains("test issue 2178: SUCCESS")
        .await;
}
