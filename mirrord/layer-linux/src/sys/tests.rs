use nix::{sys::prctl, unistd::gettid};

use super::*;

/// The thread group id of a thread whose name isn't UTF-8 is its process's pid, rather than the
/// thread's own tid.
#[test]
fn task_tgid_of_a_thread_whose_name_isnt_utf8() {
    let tgid = std::thread::spawn(|| {
        prctl::set_name(c"name\xff").unwrap();

        task_tgid(gettid().as_raw())
    })
    .join()
    .unwrap();

    assert_eq!(tgid, std::process::id() as libc::pid_t);
}
