//! The check of the supervisor's threads that a test makes while the program's calls are blocked.

use std::{
    env,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use layer_linux_apps_common::task::BLOCK_TIMEOUT;

/// Waits while the test checks that no thread of the supervisor waits in the program's blocked
/// calls, which `what` names. The supervisor should wait for the program's sockets on its runtime
/// instead.
///
/// Prints `BLOCKED <what>`, and then waits until the test creates the file that
/// `SUPERVISOR_CHECKED` names, so that the calls stay blocked while the test checks. Only prints
/// the line when no test checks, without `SUPERVISOR_CHECKED`.
pub fn wait_for_the_check(what: &str) {
    println!("BLOCKED {what}");
    let Some(checked) = env::var_os("SUPERVISOR_CHECKED") else {
        return;
    };
    let deadline = Instant::now() + BLOCK_TIMEOUT;
    while !Path::new(&checked).exists() {
        assert!(
            Instant::now() < deadline,
            "the test should check the supervisor's threads within {BLOCK_TIMEOUT:?}"
        );
        thread::sleep(Duration::from_millis(1));
    }
}
