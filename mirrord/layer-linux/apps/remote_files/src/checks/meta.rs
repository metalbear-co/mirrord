//! Checks that `fchmod`, `fchown`, `futimens` and, on x86-64, `futimesat` with a NULL path change
//! the metadata of a remote file, and that `fallocate` and the `f*xattr` calls fail, because the
//! remote doesn't support them.
//!
//! The program takes the path of a remote file. The test records the changes that reach the
//! remote, answers the stats of the file with the changed metadata, and fails `fallocate` and the
//! `f*xattr` calls if they reach the remote.

use std::{
    fs::{File, FileTimes, Permissions},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt, fchown},
    },
    path::PathBuf,
    ptr,
    time::{Duration, UNIX_EPOCH},
};

use clap::Parser;
use nix::{
    errno::Errno,
    fcntl::{FallocateFlags, OFlag, fallocate},
    sys::{stat::futimens, time::TimeSpec},
    unistd::{getgid, getuid},
};
use rustix::fs::{XattrFlags, fgetxattr, flistxattr, fsetxattr};

use super::open_remote;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file.
    file: PathBuf,
}

pub fn main() {
    let file = File::from(open_remote(&Args::parse().file, OFlag::O_RDWR));

    file.set_permissions(Permissions::from_mode(0o600))
        .expect("fchmod(0600)");
    assert_eq!(
        file.metadata().expect("fstat").mode() & 0o7777,
        0o600,
        "fstat should return the new mode"
    );
    file.set_permissions(Permissions::from_mode(0o644))
        .expect("fchmod(0644)");
    fchown(&file, Some(getuid().as_raw()), Some(getgid().as_raw())).expect("fchown(fd, self)");
    fchown(&file, None, None).expect("fchown(fd, -1, -1)");

    let at = |secs, nanos| UNIX_EPOCH + Duration::new(secs, nanos);
    file.set_times(
        FileTimes::new()
            .set_accessed(at(1_000_000_000, 500_000_000))
            .set_modified(at(1_100_000_000, 250_000_000)),
    )
    .expect("futimens(explicit times)");
    assert_eq!(
        file.metadata().expect("fstat").mtime(),
        1_100_000_000,
        "fstat should return the new mtime"
    );

    // The check passes `UTIME_OMIT` and `UTIME_NOW` themselves, which std's `set_times` doesn't.
    futimens(&file, &TimeSpec::UTIME_OMIT, &TimeSpec::UTIME_NOW)
        .expect("futimens(UTIME_OMIT, UTIME_NOW)");
    file.set_times(FileTimes::new().set_modified(at(1_200_000_000, 250_000_000)))
        .expect("futimens(UTIME_OMIT, explicit mtime)");
    // SAFETY: without times, `futimens` sets both to now.
    Errno::result(unsafe { libc::futimens(file.as_raw_fd(), ptr::null()) })
        .expect("futimens(NULL)");

    // `futimesat` with a NULL path, which only x86-64 has, sets the times of its descriptor.
    #[cfg(target_arch = "x86_64")]
    {
        let times = [
            libc::timeval {
                tv_sec: 1_300_000_000,
                tv_usec: 0,
            },
            libc::timeval {
                tv_sec: 1_300_000_001,
                tv_usec: 500_000,
            },
        ];
        // SAFETY: the kernel only reads the two `timeval`s, which outlive the call.
        Errno::result(unsafe {
            libc::syscall(
                libc::SYS_futimesat,
                file.as_raw_fd(),
                ptr::null::<libc::c_char>(),
                times.as_ptr(),
            )
        })
        .expect("futimesat(fd, NULL)");
    }
    file.sync_all().expect("fsync");
    file.sync_data().expect("fdatasync");

    let allocated = fallocate(&file, FallocateFlags::FALLOC_FL_KEEP_SIZE, 0, 4096);
    assert_eq!(
        allocated,
        Err(Errno::EOPNOTSUPP),
        "fallocate should fail with EOPNOTSUPP"
    );

    let mut buffer = [0u8; 64];
    let value = fgetxattr(&file, "user.rf", &mut buffer).map(drop);
    let set = fsetxattr(&file, "user.rf", b"v", XattrFlags::empty());
    let names = flistxattr(&file, &mut buffer).map(drop);
    assert_eq!(
        value,
        Err(rustix::io::Errno::NOTSUP),
        "fgetxattr should fail with ENOTSUP"
    );
    assert_eq!(
        set,
        Err(rustix::io::Errno::NOTSUP),
        "fsetxattr should fail with ENOTSUP"
    );
    assert_eq!(
        names,
        Err(rustix::io::Errno::NOTSUP),
        "flistxattr should fail with ENOTSUP"
    );
}
