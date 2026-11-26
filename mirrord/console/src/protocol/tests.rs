use std::os::unix::ffi::OsStringExt;

use super::*;

/// The handshake of a program whose arguments and environment aren't UTF-8 replaces the bytes
/// that aren't UTF-8 with U+FFFD, rather than failing as `env::args` and `env::vars` would.
#[test]
fn hello_takes_what_isnt_utf8() {
    let not_utf8 = || OsString::from_vec(b"a\xff".to_vec());

    let hello = Hello::new(
        [OsString::from("program"), not_utf8()],
        [(not_utf8(), not_utf8())],
    );
    assert_eq!(hello.process_info.args, ["program", "a\u{fffd}"]);
    assert_eq!(hello.process_info.env, ["a\u{fffd}=a\u{fffd}"]);
}
