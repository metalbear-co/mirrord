#[cfg(target_family = "unix")]
use std::ffi::{CStr, CString};

/// Lists the remote `/tmp` with `readdir` and `readdir64`, and checks that its entries are `file1`
/// and `file2`.
///
/// The app skips `.` and `..`, which the seccomp layer returns from a remote directory, as the
/// kernel does, and which the `LD_PRELOAD` layer leaves out.
#[cfg(target_family = "unix")]
fn main() {
    println!("test issue 2001: START");

    let dir_path = CString::new("/tmp").unwrap();

    unsafe {
        let dir = libc::opendir(dir_path.into_raw() as *const _);
        assert!(!dir.is_null());

        let name = loop {
            let dirent = libc::readdir(dir);
            assert!(!dirent.is_null());
            let name = CStr::from_ptr((*dirent).d_name.as_ptr()).to_str().unwrap();
            if name != "." && name != ".." {
                break name;
            }
        };
        assert_eq!(name, "file1");

        let name = loop {
            #[cfg(not(target_os = "macos"))]
            let dirent = libc::readdir64(dir);
            #[cfg(target_os = "macos")]
            let dirent = libc::readdir(dir);
            assert!(!dirent.is_null());
            let name = CStr::from_ptr((*dirent).d_name.as_ptr()).to_str().unwrap();
            if name != "." && name != ".." {
                break name;
            }
        };
        assert_eq!(name, "file2");
    }

    println!("test issue 2001: SUCCESS");
}

#[cfg(not(target_family = "unix"))]
fn main() {
    eprintln!("ERROR: test issue 2001 is not supported on non-Unix platforms");
    std::process::exit(1);
}
