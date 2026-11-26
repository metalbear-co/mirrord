use std::mem::MaybeUninit;

use mirrord_protocol::file::{MetadataInternal, Timespec};
use rstest::rstest;

use super::{fill_stat, futimens_time, stat64};

/// `fill_stat` splits each time into the seconds since the epoch, rounded down, and the
/// nanoseconds after them, as `stat` does. So a time before the epoch gets negative seconds and
/// positive nanoseconds.
#[rstest]
#[case::before_the_epoch(-1, -1, 999_999_999)]
#[case::after_the_epoch(1_500_000_000, 1, 500_000_000)]
#[case::only_the_nanoseconds_from_an_older_agent(123, 0, 123)]
fn fill_stat_splits_the_times(#[case] nanos: i64, #[case] secs: i64, #[case] subsec_nanos: i64) {
    let metadata = MetadataInternal {
        access_time: nanos,
        modification_time: nanos,
        creation_time: nanos,
        ..Default::default()
    };
    let mut out = MaybeUninit::<stat64>::uninit();

    // SAFETY: `fill_stat` initializes the whole struct.
    let out = unsafe {
        fill_stat(out.as_mut_ptr(), &metadata);
        out.assume_init()
    };

    assert_eq!((out.st_atime, out.st_atime_nsec), (secs, subsec_nanos));
    assert_eq!((out.st_mtime, out.st_mtime_nsec), (secs, subsec_nanos));
    assert_eq!((out.st_ctime, out.st_ctime_nsec), (secs, subsec_nanos));
}

/// `futimens_time` gives the agent, which runs on Linux, Linux's values of `UTIME_NOW` and
/// `UTIME_OMIT`, which differ from macOS's, and keeps other times as they are.
#[rstest]
#[case::now(libc::UTIME_NOW, (1 << 30) - 1)]
#[case::omit(libc::UTIME_OMIT, (1 << 30) - 2)]
#[case::time(5, 5)]
fn futimens_time_sends_linux_special_times(#[case] nsec: libc::c_long, #[case] expected: i64) {
    let time = libc::timespec {
        tv_sec: 7,
        tv_nsec: nsec,
    };

    assert_eq!(
        futimens_time(&time),
        Timespec {
            tv_sec: 7,
            tv_nsec: expected
        }
    );
}
