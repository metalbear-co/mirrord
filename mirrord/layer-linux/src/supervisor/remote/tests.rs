use std::os::fd::AsRawFd;

use super::*;

/// The path of a descriptor leads to the descriptor's file, and the path of the longest pid and
/// descriptor fits.
#[test]
fn proc_fd_path_leads_to_the_descriptor() {
    let file = tempfile::tempfile().unwrap();
    let through_path =
        nix::sys::stat::stat(ProcFdPath::new("self", file.as_raw_fd()).as_cstr()).unwrap();
    let direct = nix::sys::stat::fstat(&file).unwrap();
    assert_eq!(
        (through_path.st_dev, through_path.st_ino),
        (direct.st_dev, direct.st_ino)
    );

    ProcFdPath::new(i32::MIN, i32::MIN);
}
