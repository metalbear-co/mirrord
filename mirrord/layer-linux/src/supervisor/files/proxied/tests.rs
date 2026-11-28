use rstest::rstest;

use super::*;

/// The protocol's options of an open with the flags of `open(2)`.
#[rstest]
// Linux truncates with `O_RDONLY` too, which needs write access, see `open_options`.
#[case::truncating_read_only(
    libc::O_RDONLY | libc::O_TRUNC,
    OpenOptionsInternal { read: true, write: true, truncate: true, ..Default::default() }
)]
// The remote rejects truncating while appending, see `RemotePath::open`.
#[case::truncating_append(
    libc::O_WRONLY | libc::O_TRUNC | libc::O_APPEND,
    OpenOptionsInternal { write: true, append: true, ..Default::default() }
)]
#[case::read_write(
    libc::O_RDWR,
    OpenOptionsInternal { read: true, write: true, ..Default::default() }
)]
fn open_flags_translate_to_open_options(#[case] flags: i32, #[case] expected: OpenOptionsInternal) {
    assert_eq!(open_options(flags), expected);
}
