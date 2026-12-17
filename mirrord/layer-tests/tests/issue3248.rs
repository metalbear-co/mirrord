#![cfg(target_family = "unix")]
#![cfg(target_os = "macos")]
#![warn(clippy::indexing_slicing)]

use std::{io::Write, os::unix::fs::PermissionsExt, path::Path};

use mirrord_sip::MIRRORD_TEMP_BIN_DIR_PATH_BUF;
use rstest::rstest;

use mirrord_layer_tests::*;

#[rstest]
#[tokio::test]
async fn skip_sip() {
    let signed_ls = sign_binary("/bin/ls");
    let signed_ls_path = signed_ls.path().to_str().unwrap();

    let signed_bash = sign_binary("/bin/bash");
    let signed_bash_path = signed_bash.path().to_str().unwrap();

    let script = create_empty_script(signed_bash_path);
    let script_path = script.path().to_str().unwrap();

    let application = Application::RustIssue3248;
    let (mut test_process, _intproxy) = application
        .start_process(
            vec![
                ("MIRRORD_LOG", "mirrord=info"),
                (
                    "MIRRORD_SKIP_SIP",
                    format!("{};{}", signed_bash_path, signed_ls_path).as_str(),
                ),
                ("TEST_SCRIPT_PATH", script_path),
                ("TEST_BINARY_PATH", signed_ls_path),
            ],
            None,
        )
        .await;

    test_process.wait_assert_success().await;

    assert_not_patched(signed_ls.path());
    assert_not_patched(signed_bash.path());
}

fn sign_binary(path: &str) -> tempfile::NamedTempFile {
    let signed_temp_file =
        tempfile::NamedTempFile::new().expect("failed to create temp file for signed binary");

    let mut settings = mirrord_apple_codesign::SigningSettings::default();
    settings.set_code_signature_flags(
        mirrord_apple_codesign::CodeSignatureFlags::ADHOC
            | mirrord_apple_codesign::CodeSignatureFlags::RESTRICT,
    );
    settings.set_binary_identifier(
        signed_temp_file
            .path()
            .file_name()
            .expect("temp file path should have a file name")
            .to_string_lossy(),
    );
    settings
        .sign_path(path, signed_temp_file.path())
        .expect("failed to sign binary");

    signed_temp_file
}

fn create_empty_script(interpreter: &str) -> tempfile::NamedTempFile {
    let mut script =
        tempfile::NamedTempFile::new().expect("failed to create temp file for test script");
    script
        .write_all(format!("#!{}\n", interpreter).as_bytes())
        .expect("failed to write test script");
    let permissions = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("failed to set test script permissions");
    script
}

fn assert_not_patched(path: &Path) {
    let patched = MIRRORD_TEMP_BIN_DIR_PATH_BUF.join(path.strip_prefix("/").unwrap_or(path));
    assert!(!patched.exists());
}
