#[expect(
    clippy::disallowed_methods,
    reason = "exercises the layer's exec hooks with the exact paths the test hands over"
)]
fn main() {
    let script_path = std::env::var("TEST_SCRIPT_PATH").expect("TEST_SCRIPT_PATH should be set");
    let binary_path = std::env::var("TEST_BINARY_PATH").expect("TEST_BINARY_PATH should be set");
    let _output = std::process::Command::new(script_path)
        .output()
        .expect("failed to execute test script");

    let _output = std::process::Command::new(binary_path)
        .output()
        .expect("failed to execute test binary");
}
