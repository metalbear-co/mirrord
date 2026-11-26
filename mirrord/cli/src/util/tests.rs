use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use super::remove_proxy_env;

/// [`remove_proxy_env`] clears the proxy variables even in an environment with a variable whose
/// name and value aren't UTF-8, which `mirrord exec` passes on to the program.
#[test]
fn remove_proxy_env_with_a_variable_that_isnt_utf8() {
    let not_utf8 = OsStr::from_bytes(b"MIRRORD_TEST_\xff");

    // SAFETY: nextest runs each test in a process of its own, so no other thread reads the
    // environment.
    unsafe {
        std::env::set_var(not_utf8, not_utf8);
        std::env::set_var("Http_Proxy", "http://proxy.example");
    }
    remove_proxy_env();

    assert_eq!(std::env::var_os("Http_Proxy").unwrap(), "");
    assert_eq!(std::env::var_os(not_utf8).unwrap(), not_utf8);
}
