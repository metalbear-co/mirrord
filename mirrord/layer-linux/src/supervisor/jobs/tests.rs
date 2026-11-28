use std::{
    io::{BufRead, BufReader},
    os::unix::process::ExitStatusExt,
    process::Stdio,
    time::Instant,
};

use mirrord_command::resolve_command;
use nix::sys::{
    prctl,
    resource::{Resource, getrlimit, setrlimit},
    wait::{Id, WaitPidFlag, WaitStatus, waitid},
};

use super::*;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

/// The supervisor exits once the program's processes are dead, rather than after the whole grace
/// period, and only once the processes that their deaths gave to the supervisor are dead too.
#[test]
fn terminate_before_exit_ends_with_the_last_process() {
    prctl::set_child_subreaper(true).unwrap();
    // `sh` dies from `SIGTERM` while it waits for `sleep`, which the supervisor then adopts.
    let mut sh = resolve_command("sh")
        .args(["-c", "sleep 30 & echo $!; wait"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(sh.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let sleep: libc::pid_t = line.trim().parse().unwrap();

    let started = Instant::now();
    runtime().block_on(terminate_before_exit());
    let elapsed = started.elapsed();

    assert_eq!(
        sh.try_wait().unwrap().and_then(|status| status.signal()),
        Some(libc::SIGTERM)
    );
    assert_eq!(
        // The supervisor adopted `sleep`, so it can reap it.
        waitid(
            Id::Pid(Pid::from_raw(sleep)),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG
        )
        .unwrap(),
        WaitStatus::Signaled(Pid::from_raw(sleep), Signal::SIGTERM, false)
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "the termination took {elapsed:?}"
    );
}

/// When `terminate_before_exit` fails to list the children, for example with `EMFILE`, it lists
/// them again later rather than ending the termination, so the program's processes still get
/// `SIGKILL` once the supervisor can list them again after the grace period.
#[test]
fn terminate_before_exit_retries_a_failed_list() {
    let mut sleep = resolve_command("sleep").arg("30").spawn().unwrap();
    let runtime = runtime();

    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
    // Every new descriptor fails with `EMFILE` until the limit is restored.
    setrlimit(Resource::RLIMIT_NOFILE, 0, hard).unwrap();
    runtime.block_on(async {
        let restore_limit = async {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            setrlimit(Resource::RLIMIT_NOFILE, soft, hard).unwrap();
        };
        tokio::join!(terminate_before_exit(), restore_limit);
    });

    assert_eq!(
        sleep.try_wait().unwrap().and_then(|status| status.signal()),
        Some(libc::SIGKILL)
    );
}
