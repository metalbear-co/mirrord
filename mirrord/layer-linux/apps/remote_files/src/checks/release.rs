//! Checks that the supervisor closes each remote file in the intproxy once the program has
//! released it, which the test sees in its count of open remote descriptors, see [`Checkpoints`].
//! The program opens and closes remote files in many ways: `dup`, `dup2`, a forked or executed
//! child that holds a copy, `O_CLOEXEC`, mappings, directories, and a child that exits with a file
//! open. It uses the remote file `/remote/hello.txt` and the remote directories `/remote` and
//! `/remote/config`, which the test serves.
//!
//! The program takes the directory where the test acknowledges each step, `<syncdir>`, if the
//! test does. With `--child`, it's instead the holder that the check executes, see [`child`].

use core::assert_matches;
use std::{
    fs::{self, File},
    io::{PipeReader, PipeWriter, Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::Parser;
use layer_linux_apps_common::process::{Child, exec_self};
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl, open},
    sys::{
        mman::{MapFlags, ProtFlags},
        stat::Mode,
        wait::WaitStatus,
    },
    unistd::{dup, dup2_raw, pipe},
};

use super::{
    HELLO_CONTENT, checkpoints::Checkpoints, expect_hello, listing::getdents64, mapping::Mapping,
    open_remote,
};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The directory where the test acknowledges each step.
    syncdir: Option<PathBuf>,

    /// The descriptors of the holder that the check executes, which only that holder gets.
    #[command(flatten)]
    child: Option<ChildArgs>,
}

/// The descriptors that the check passes to the holder that it executes.
///
/// The program runs without them, so clap requires them only together, through the group.
#[derive(clap::Args)]
#[group(requires_all = ["fd", "commands", "replies"])]
struct ChildArgs {
    /// Runs as the holder that the check executes, which holds this descriptor, unless it's -1.
    #[arg(long = "child", required = false, allow_negative_numbers = true)]
    fd: RawFd,

    /// The read end of the pipe of the commands to the holder.
    #[arg(long, required = false)]
    commands: RawFd,

    /// The write end of the pipe of the holder's replies.
    #[arg(long, required = false)]
    replies: RawFd,
}

pub fn main() -> ExitCode {
    let args = Args::parse();
    match args.child {
        Some(ChildArgs {
            fd,
            commands,
            replies,
        }) => child(fd, commands, replies),

        None => {
            release(args.syncdir.as_deref());
            ExitCode::SUCCESS
        }
    }
}

/// The command that tells a [`Holder`] to close its file.
const CLOSE: u8 = b'c';

/// The command that tells a [`Holder`] to exit.
const EXIT: u8 = b'x';

/// The reply of a [`Holder`] that started.
const READY: u8 = b'r';

/// The reply of a [`Holder`] that closed its file.
const CLOSED: u8 = b'd';

/// The body of a holder: holds `file` until the first command on `commands`, which tells it to
/// close the file, or to exit, and replies on `replies`. Returns the exit code.
fn hold(file: Option<OwnedFd>, mut commands: PipeReader, mut replies: PipeWriter) -> i32 {
    let mut next_command = || {
        let mut command = [0];
        commands.read_exact(&mut command).ok().map(|()| command[0])
    };

    replies.write_all(&[READY]).expect("reply READY");
    let first_command = {
        let _file = file;
        next_command()
    };
    if first_command == Some(CLOSE) {
        replies.write_all(&[CLOSED]).expect("reply CLOSED");
        while next_command().is_some_and(|command| command != EXIT) {}
    }

    0
}

/// `release --child <fd> --commands <command fd> --replies <reply fd>`, the holder that the check
/// executes: holds `fd`, unless it's -1, see [`hold`].
fn child(fd: RawFd, commands: RawFd, replies: RawFd) -> ExitCode {
    // SAFETY: the parent passed the descriptors to this process, which owns them now.
    let (file, commands, replies) = unsafe {
        (
            (fd >= 0).then(|| OwnedFd::from_raw_fd(fd)),
            PipeReader::from_raw_fd(commands),
            PipeWriter::from_raw_fd(replies),
        )
    };

    ExitCode::from(hold(file, commands, replies) as u8)
}

/// A child process that holds a copy of a remote file's descriptor until the checks tell it to
/// close it.
struct Holder {
    child: Child,

    /// The write end of the pipe of the commands to the child.
    commands: PipeWriter,

    /// The read end of the pipe of the child's replies.
    replies: PipeReader,
}

impl Holder {
    /// Forks a holder of `file`.
    fn fork(file: Option<OwnedFd>) -> Self {
        Self::start(file, false)
    }

    /// Forks a child that executes the program again as a holder of `file`.
    fn exec(file: Option<OwnedFd>) -> Self {
        Self::start(file, true)
    }

    /// Starts a holder of `file`, and waits until it's ready. The parent's copy of `file` closes
    /// right after the fork, so that only the child holds the file.
    fn start(file: Option<OwnedFd>, exec: bool) -> Self {
        // The holder takes nix's `pipe` rather than std's, because std's sets `O_CLOEXEC`, and the
        // executed holder must inherit the child's ends.
        let (command_reader, command_writer) = pipe().expect("pipe");
        let (reply_reader, reply_writer) = pipe().expect("pipe");

        // SAFETY: the checks don't spawn threads.
        let child = unsafe {
            Child::fork(move || {
                if exec {
                    let fd = file.as_ref().map_or(-1, |file| file.as_raw_fd());
                    panic!(
                        "execute the program again: {}",
                        exec_self(
                            "release",
                            &[
                                "--child",
                                &fd.to_string(),
                                "--commands",
                                &command_reader.as_raw_fd().to_string(),
                                "--replies",
                                &reply_writer.as_raw_fd().to_string(),
                            ]
                        )
                    )
                } else {
                    hold(file, command_reader.into(), reply_writer.into())
                }
            })
        }
        .expect("fork the holder");

        let mut replies = PipeReader::from(reply_reader);
        let mut ready = [0];
        replies.read_exact(&mut ready).expect("the holder's READY");
        assert_eq!(ready[0], READY, "the holder should reply READY");

        Self {
            child,
            commands: command_writer.into(),
            replies,
        }
    }

    /// Tells the holder to close its file, and waits until it has closed it.
    fn close_file(&mut self) {
        self.commands.write_all(&[CLOSE]).expect("send CLOSE");
        let mut reply = [0];
        self.replies
            .read_exact(&mut reply)
            .expect("the holder's CLOSED");
        assert_eq!(reply[0], CLOSED, "the holder should reply CLOSED");
    }

    /// Tells the holder to exit, and waits until it has exited.
    fn stop(mut self) {
        self.commands.write_all(&[EXIT]).expect("stop the holder");
        assert_matches!(
            self.child.wait(),
            Ok(WaitStatus::Exited(_, 0)),
            "the holder should exit with 0"
        );
    }
}

fn release(syncdir: Option<&Path>) {
    let checkpoints = Checkpoints { syncdir };
    let hello = Path::new("/remote/hello.txt");
    let open_hello = || File::open(hello).expect("open hello.txt");
    // The descriptors that an executed holder inherits come from nix's `open` rather than std's,
    // because std's sets `O_CLOEXEC`.
    let open_inherited_hello =
        || open(hello, OFlag::O_RDONLY, Mode::empty()).expect("open hello.txt");
    checkpoints.reach("start", 0);

    {
        let file = open_hello();
        expect_hello("open", &file);
        checkpoints.reach("open", 1);
    }
    checkpoints.reach("closed", 0);

    // A copy that `dup` made keeps the file open.
    {
        let copy = dup(open_hello()).expect("dup");
        checkpoints.reach("dup", 1);
        expect_hello("the dup after the close of the original", &copy);
    }
    checkpoints.reach("dup-closed", 0);

    {
        let _copy_100 = {
            let file = open_hello();
            // SAFETY: nothing else in the program uses descriptor 100.
            let copy_100 = unsafe { dup2_raw(&file, 100) }.expect("dup2(fd, 100)");
            let copy_200 =
                fcntl(&file, FcntlArg::F_DUPFD_CLOEXEC(200)).expect("fcntl(F_DUPFD_CLOEXEC, 200)");
            // SAFETY: `fcntl` made the descriptor, which nothing else owns.
            let _copy_200 = unsafe { OwnedFd::from_raw_fd(copy_200) };
            copy_100
        };
        checkpoints.reach("dup2", 1);
    }
    checkpoints.reach("dup2-closed", 0);

    // The copy of a forked child keeps the file open.
    {
        let mut holder = Holder::fork(Some(open_inherited_hello()));
        checkpoints.reach("fork-parent-closed", 1);
        holder.close_file();
        checkpoints.reach("fork-child-closed", 0);
        holder.stop();
    }

    // The descriptor survives the execution.
    {
        let mut holder = Holder::exec(Some(open_inherited_hello()));
        checkpoints.reach("exec-parent-closed", 1);
        holder.close_file();
        checkpoints.reach("exec-child-closed", 0);
        holder.stop();
    }

    // The execution closes the child's copy of an `O_CLOEXEC` descriptor.
    let holder = {
        let _file = open_hello();
        Holder::exec(None)
    };
    checkpoints.reach("cloexec", 0);
    holder.stop();

    // A mapping keeps the file open until `munmap`.
    for (flags, name, unmapped) in [
        (MapFlags::MAP_PRIVATE, "mmap", "munmap"),
        (MapFlags::MAP_SHARED, "mmap-shared", "munmap-shared"),
    ] {
        {
            let mapping = Mapping::file(
                open_hello(),
                HELLO_CONTENT.len(),
                ProtFlags::PROT_READ,
                flags,
                0,
            )
            .unwrap_or_else(|error| panic!("mmap({flags:?}) of hello.txt: {error}"));
            checkpoints.reach(name, 1);
            assert_eq!(
                mapping.bytes(),
                HELLO_CONTENT,
                "the {flags:?} mapping should keep the content after the close"
            );
        }
        checkpoints.reach(unmapped, 0);
    }

    // A directory has two remote descriptors: its own, and its stream's.
    {
        let dir = open_remote(
            Path::new("/remote/config"),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        );
        let mut buffer = [0; 4096];
        assert_matches!(
            getdents64(&dir, &mut buffer),
            Ok(1..),
            "getdents64 of /remote/config should list `.` and `..`"
        );
        checkpoints.reach("dir", 2);
    }
    checkpoints.reach("dir-closed", 0);
    {
        let mut entries =
            fs::read_dir("/remote").unwrap_or_else(|error| panic!("opendir(/remote): {error}"));
        entries.by_ref().for_each(drop);
        checkpoints.reach("opendir", 2);
    }
    checkpoints.reach("closedir", 0);

    // SAFETY: the checks don't spawn threads.
    let child = unsafe {
        Child::fork(|| {
            let mut file = open_hello();
            file.read_exact(&mut [0]).expect("read hello.txt");
            // The child exits with the file open.
            std::mem::forget(file);
            0
        })
    };
    assert_matches!(
        child.expect("fork").wait(),
        Ok(WaitStatus::Exited(_, 0)),
        "a child that opens hello.txt and exits without closing it should exit with 0"
    );
    checkpoints.reach("child-exited", 0);
}
