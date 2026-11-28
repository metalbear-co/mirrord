use std::{fs::File, os::fd::AsRawFd, time::Duration};

use mirrord_config::{LayerConfig, config::ConfigContext};
use nix::sys::resource::{Resource, getrlimit, setrlimit};
use rustix::process::{PidfdFlags, pidfd_open};

use super::*;

/// When the reaper fails to list the children, for example with `EMFILE`, it lists them again
/// later rather than ending the run, which would terminate the program.
#[test]
fn reaper_retries_a_failed_list() {
    // SAFETY: the test hasn't started any thread.
    let (launched, starter, listener) = unsafe { launch::tests::launch_ready(&["true"]) };
    let (_wrapper_end, status) = crate::status::pair().unwrap();
    let wrapper = pidfd_open(rustix::process::getpid(), PidfdFlags::empty()).unwrap();
    let config = LayerConfig::resolve(&mut ConfigContext::default()).unwrap();
    let skipped = Skipped::new(Box::leak(Box::new(config))).unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        let listener = Listener::new(listener).unwrap();
        let mut sigchld = signal(SignalKind::child()).unwrap();
        let reaper = Reaper {
            program: &launched,
            status: &status,
            wrapper: wrapper.as_fd(),
            skipped: &skipped,
        };

        let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
        // Every new descriptor fails with `EMFILE` until the limit is restored, while `poll`,
        // which fails when it gets more descriptors than the limit, still works. The program
        // restores the limit that it inherited, see `Restore`.
        let lowest_free = File::open("/dev/null").unwrap().as_raw_fd();
        setrlimit(Resource::RLIMIT_NOFILE, lowest_free as libc::rlim_t, hard).unwrap();
        starter.start().unwrap();

        let serve = async {
            while let Some(notif) = listener.recv().await.unwrap() {
                // The thread may be gone already.
                let _ = listener.respond(notif.id, Response::Continue);
            }
            std::future::pending().await
        };
        let restore_limit = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            setrlimit(Resource::RLIMIT_NOFILE, soft, hard).unwrap();
            std::future::pending().await
        };
        tokio::select! {
            result = reaper.run(&mut sigchld) => result,
            () = serve => unreachable!(),
            () = restore_limit => unreachable!(),
        }
    });

    result.unwrap();
}
