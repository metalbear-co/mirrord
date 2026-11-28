#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use std::{env::temp_dir, os::unix::fs};

use rstest::rstest;

use mirrord_layer_tests::*;

/// Creates a new [`Application`], which is a symlink to the existing executable.
/// The link is created in the temporary directory and its name is randomized.
fn symlink_app(app: &Application) -> Application {
    let path = temp_dir().join(format!("test-dynamic-app-{}", rand::random::<u128>()));
    println!("{}", app.get_executable());

    fs::symlink(app.get_executable(), &path).expect("failed to create executable symlink");

    Application::DynamicApp(path.to_str().unwrap().to_owned(), vec![])
}

// This doesn't work on macOS, probably different way it determines executable.
#[cfg(not(target_os = "macos"))]
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn skip_based_on_exec_name(#[case] layer: Layer) {
    let app = Application::OpenFile;
    let symlinked_app = symlink_app(&app);

    let ignore = app.get_executable().rsplit('/').next().unwrap().to_owned();

    let (mut test_process, _intproxy) = symlinked_app
        .start_process(layer, vec![("MIRRORD_SKIP_PROCESSES", &ignore)], None)
        .await;

    test_process.wait_assert_success().await;
}

#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn skip_based_on_invocation_name(#[case] layer: Layer) {
    let app = Application::OpenFile;
    let symlinked_app = symlink_app(&app);

    let ignore = symlinked_app
        .get_executable()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();

    let (mut test_process, _intproxy) = symlinked_app
        .start_process(layer, vec![("MIRRORD_SKIP_PROCESSES", &ignore)], None)
        .await;

    test_process.wait_assert_success().await;
}

/// This is just a sanity test. Tests whether the application actually uses the layer.
///
/// The app opens `/etc/hosts`, which the default configuration reads remotely, and which the
/// machine has for the runs that skip the app. `/etc/resolv.conf` would do too, except that the
/// seccomp layer never reads it remotely: it gives the app a `resolv.conf` of its own for the remote
/// DNS, and the machine's otherwise.
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn dont_skip(#[case] layer: Layer) {
    let app = Application::OpenFile;
    let symlinked_app = symlink_app(&app);

    let (mut test_process, mut intproxy) = symlinked_app.start_process(layer, vec![], None).await;

    intproxy.expect_file_open_for_reading("/etc/hosts", 5).await;

    test_process.wait_assert_success().await;
}
