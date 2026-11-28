//! The helper programs of the tests, which make a few calls and print what the calls return, each
//! as a line `<call> OK`, or `<call> ERR <errno name>`.

pub mod append_write;
pub mod chmod_fd;
pub mod dir_writes;
pub mod open_path;
pub mod open_trunc_append;
pub mod openat_during_close;
pub mod uname_child;
pub mod xattr_sizes;

/// Prints `<call> OK` when `result` is a success, and `<call> ERR <errno name>` otherwise, and
/// returns whether it's a success.
fn print_outcome<T>(call: &str, result: nix::Result<T>) -> bool {
    match result {
        Ok(_) => println!("{call} OK"),
        Err(errno) => println!("{call} ERR {errno:?}"),
    }

    result.is_ok()
}
