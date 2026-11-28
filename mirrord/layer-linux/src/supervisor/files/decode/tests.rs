use rstest::rstest;

use super::*;

/// The opens that may modify the file are writes, even with `O_RDONLY` and `O_APPEND` or
/// `O_TRUNC`, as the `LD_PRELOAD` layer routes them.
#[rstest]
#[case::read_only(libc::O_RDONLY, false)]
#[case::read_only_directory(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, false)]
#[case::appending(libc::O_RDONLY | libc::O_APPEND, true)]
#[case::truncating(libc::O_RDONLY | libc::O_TRUNC, true)]
#[case::creating(libc::O_RDONLY | libc::O_CREAT, true)]
#[case::write_only(libc::O_WRONLY, true)]
#[case::read_write(libc::O_RDWR, true)]
#[case::tmpfile(libc::O_TMPFILE | libc::O_RDWR, true)]
fn opens_that_may_modify_are_writes(#[case] flags: i32, #[case] write: bool) {
    let open = Op::Open {
        flags,
        mode: 0,
        how: None,
    };

    assert_eq!(open.access().write, write);
}

/// `O_TMPFILE` includes the bit of `O_DIRECTORY`, which alone doesn't make a temporary file.
#[rstest]
#[case::tmpfile(libc::O_TMPFILE | libc::O_RDWR, true)]
#[case::directory(libc::O_DIRECTORY, false)]
fn tmpfile_needs_all_its_bits(#[case] flags: i32, #[case] tmpfile: bool) {
    assert_eq!(is_tmpfile(flags), tmpfile);
}
