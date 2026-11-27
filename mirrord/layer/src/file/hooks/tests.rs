use mirrord_protocol::file::Timespec;
use rstest::rstest;

use super::futimens_time;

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
