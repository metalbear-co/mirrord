#![cfg(target_os = "linux")]
//! Tests of the seccomp layer's own binary (`src/main.rs`), which runs the roles. The binary is
//! linked statically against musl, and `mirrord container` makes it the entrypoint of the user's
//! container under `experimental.seccomp_layer`.

mod common;

use std::{
    ffi::{CStr, CString},
    fs, io,
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use common::*;
use mirrord_command::resolve_command;
use mirrord_config::{
    MIRRORD_LAYER_INTPROXY_ADDR, MIRRORD_SECCOMP_LAYER_ENTRYPOINT, util::VecOrSingle,
};
use mirrord_layer_tests::{Layer, TestIntProxy};
use nix::{
    errno::Errno,
    fcntl::{OFlag, open},
    mount::{MsFlags, mount},
    sched::{CloneFlags, unshare},
    sys::stat::Mode,
    unistd::{chdir, chroot, getgid, getuid, write},
};
use procfs::{FromRead, process::Status};
use tokio::net::TcpListener;

/// The path of the seccomp layer's binary linked statically against musl, in the test's runfiles.
fn entrypoint() -> PathBuf {
    mirrord_runfiles::runfile_program("layer-linux/musl/mirrord-layer-linux")
}

/// Makes the command run with `root` as its root directory. The root holds only the machine's
/// `/proc`, `/dev/null` and `/etc/resolv.conf`, like a container of an image without glibc, such
/// as `scratch`. The command runs in a new user namespace, so that it can change its root without
/// privileges, and it still runs as the test's user.
fn in_root(command: &mut Command, root: &Path) {
    // The paths are `CStr`s, which nix passes to the syscalls without allocating.
    fn write_file(path: &CStr, content: &str) -> io::Result<()> {
        let file = open(path, OFlag::O_WRONLY | OFlag::O_CLOEXEC, Mode::empty())?;
        write(file, content.as_bytes())?;

        Ok(())
    }
    fn bind(source: &CStr, target: &CStr) -> io::Result<()> {
        let flags = MsFlags::MS_BIND | MsFlags::MS_REC;
        mount(Some(source), target, None::<&CStr>, flags, None::<&CStr>)?;

        Ok(())
    }

    for dir in ["proc", "dev", "etc"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    fs::write(root.join("dev/null"), "").unwrap();
    fs::copy("/etc/resolv.conf", root.join("etc/resolv.conf")).unwrap();

    // The test makes these values before the fork, because the child of a test with threads
    // mustn't allocate.
    let uid_map = format!("{0} {0} 1", getuid());
    let gid_map = format!("{0} {0} 1", getgid());
    let c_path = |path: &Path| CString::new(path.as_os_str().as_bytes()).unwrap();
    let root_proc = c_path(&root.join("proc"));
    let root_null = c_path(&root.join("dev/null"));
    let root = c_path(root);
    // SAFETY: the hook only makes syscalls, with values made before the fork.
    unsafe {
        command.pre_exec(move || {
            unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS)?;
            write_file(c"/proc/self/setgroups", "deny")?;
            write_file(c"/proc/self/uid_map", &uid_map)?;
            write_file(c"/proc/self/gid_map", &gid_map)?;
            bind(c"/proc", &root_proc)?;
            bind(c"/dev/null", &root_null)?;
            chroot(root.as_c_str())?;
            chdir(c"/")?;
            Ok(())
        });
    }
}

/// The binary works as the entrypoint in a root directory without libraries, like the root of an
/// image without glibc. It runs a static program under the layer, and the program reads a remote
/// file.
#[tokio::test(flavor = "multi_thread")]
async fn runs_the_program_without_glibc() {
    const CONTENT: &[u8] = b"Hello from the remote filesystem!\n";
    /// The remote descriptor of the file.
    const FD: u64 = 1;

    let root = tempfile::tempdir().unwrap();
    fs::copy(entrypoint(), root.path().join("entrypoint")).unwrap();
    fs::copy(app("basic", "cat", Flavor::Musl), root.path().join("cat")).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut command = resolve_command("/entrypoint");
    command
        .args(["/cat", "/remote/hello.txt"])
        .env_clear()
        .env(MIRRORD_SECCOMP_LAYER_ENTRYPOINT, "1")
        .env(
            MIRRORD_LAYER_INTPROXY_ADDR,
            listener.local_addr().unwrap().to_string(),
        );
    set_config(&mut command, &config());
    in_root(&mut command, root.path());
    let output = tokio::task::spawn_blocking(move || command.output());

    let mut intproxy = TestIntProxy::for_layer(listener, None, Layer::Seccomp).await;
    intproxy
        .expect_file_open_for_reading("/remote/hello.txt", FD)
        .await;
    intproxy.serve_file_until_close(FD, CONTENT).await;

    let output = output.await.unwrap().expect("the entrypoint runs");
    println!("{output:?}");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, CONTENT);
}

/// The entrypoint unsets the variables of `feature.env.unset` whatever their case, as the
/// `LD_PRELOAD` layer does. The entrypoint has to unset them itself, because the container runtime
/// can't unset the variables that the image sets.
#[test]
fn unsets_variables() {
    let intproxy = SessionIntproxy::start();
    let mut config = config();
    config.feature.env.unset = Some(VecOrSingle::Single("Mirrord_Unset_Test".to_owned()));

    let mut command = resolve_command(entrypoint());
    command
        .args(["sh", "-c", "echo ${MIRRORD_UNSET_TEST-unset}"])
        .env(MIRRORD_SECCOMP_LAYER_ENTRYPOINT, "1")
        .env("MIRRORD_UNSET_TEST", "from the image")
        .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string());
    set_config(&mut command, &config);
    let output = command.output().unwrap();
    println!("{output:?}");

    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "unset\n");
}

/// The entrypoint fails without a command to run, because it replaces the image's entrypoint and
/// so can't take the command from the image.
#[test]
fn needs_a_command() {
    let output = resolve_command(entrypoint())
        .env(MIRRORD_SECCOMP_LAYER_ENTRYPOINT, "1")
        .output()
        .unwrap();
    println!("{output:?}");

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("must follow the container's image"));
}

/// The entrypoint writes to the container's output why the container can't run the layer, and what
/// the container usually lacks. Here a seccomp filter denies `pidfd_getfd`, as Docker's does
/// without `SYS_PTRACE`.
#[test]
fn says_why_the_container_cant_run_the_layer() {
    let mut command = resolve_command(entrypoint());
    command
        .arg("true")
        .env(MIRRORD_SECCOMP_LAYER_ENTRYPOINT, "1");
    filter_syscall(&mut command, libc::SYS_pidfd_getfd, DENY);
    let output = command.output().unwrap();
    println!("{output:?}");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.contains("failed to take the listener with `pidfd_getfd`"),
        "{stderr}"
    );
    assert!(stderr.contains("SYS_PTRACE"), "{stderr}");
}

/// The entrypoint forwards the signal 34 to the program rather than dying by it. musl, which the
/// entrypoint is built with, keeps the signal 34 for its threads, but a program built with glibc
/// or Go handles it like any other real-time signal.
#[test]
fn forwards_signal_34() {
    let intproxy = SessionIntproxy::start();
    let dir = tempfile::tempdir().unwrap();
    let mut command = resolve_command(entrypoint());
    command
        .args([
            "sh",
            "-c",
            // `sleep` must not keep the stdout open after `sh` exits.
            "trap 'echo stopping; exit 7' 34; echo ready > ready; sleep 5 > /dev/null & wait",
        ])
        .current_dir(dir.path())
        .stdout(Stdio::piped())
        .env(MIRRORD_SECCOMP_LAYER_ENTRYPOINT, "1")
        .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string());
    set_config(&mut command, &config());
    let entrypoint = command.spawn().unwrap();
    wait_until(Duration::from_secs(10), || {
        dir.path().join("ready").exists().then_some(())
    })
    .expect("the program didn't start");

    Errno::result(unsafe { libc::kill(entrypoint.id() as libc::pid_t, 34) })
        .expect("send the signal");
    let output = entrypoint.wait_with_output().unwrap();
    println!("{output:?}");

    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "stopping\n");
}

/// The program starts with the signal mask that the entrypoint was executed with, including a
/// blocked signal 34. musl, which the entrypoint is built with, leaves the signals 32 to 34 out of
/// the previous mask that its `sigprocmask` returns.
#[test]
fn keeps_signal_34_blocked() {
    /// The bit of the signal 34 in the masks of `/proc/<pid>/status`, whose bit `n - 1` stands for
    /// the signal `n`.
    const SIGNAL_34: u64 = 1 << 33;

    let intproxy = SessionIntproxy::start();
    let mut command = resolve_command(entrypoint());
    command
        .args(["cat", "/proc/self/status"])
        .env(MIRRORD_SECCOMP_LAYER_ENTRYPOINT, "1")
        .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string());
    set_config(&mut command, &config());
    // SAFETY: the hook makes only async-signal-safe calls.
    unsafe {
        command.pre_exec(|| {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, 34);
            Errno::result(libc::sigprocmask(
                libc::SIG_BLOCK,
                &set,
                std::ptr::null_mut(),
            ))?;
            Ok(())
        });
    }
    let output = command.output().unwrap();
    println!("{output:?}");

    assert!(output.status.success(), "{output:?}");
    let blocked = Status::from_read(output.stdout.as_slice())
        .expect("the program should print its status")
        .sigblk;
    assert_eq!(
        blocked & SIGNAL_34,
        SIGNAL_34,
        "the signal 34 should be blocked in the program, whose mask is {blocked:#x}"
    );
}
