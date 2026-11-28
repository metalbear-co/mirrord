//! Checks `sendfile`, `copy_file_range` and `splice` between remote and local files, and to a pipe
//! or a socket, with and without offsets, and the copies that fail as they do in the kernel. The
//! check makes the copy syscalls itself with nix, rather than with `std::io::copy`, which picks the
//! syscall on its own, because they are the calls under test.

use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
};

use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, SpliceFFlags, copy_file_range, fcntl, open, splice},
    sys::{
        sendfile::sendfile,
        signal::{SigHandler, Signal, signal},
        stat::Mode,
    },
    unistd::{Whence, lseek},
};

use super::{
    Remote,
    content::{expect_file, random_bytes},
    fresh_path, unique_name,
};

/// A syscall that copies data between two descriptors.
#[derive(Clone, Copy)]
pub enum Method {
    Sendfile,

    CopyFileRange,

    /// `splice` into a pipe, and from the pipe.
    Splice,
}

impl Method {
    fn name(self) -> &'static str {
        match self {
            Self::Sendfile => "sendfile",
            Self::CopyFileRange => "copy_file_range",
            Self::Splice => "splice",
        }
    }

    /// Copies `len` bytes from `from` to `to`, at their offsets, in chunks of 64 KiB, and returns
    /// how many it copied before the end of `from`.
    pub fn copy(self, from: BorrowedFd, to: BorrowedFd, len: usize) -> nix::Result<usize> {
        match self {
            Self::Sendfile => copy_in_chunks(len, |chunk| sendfile(to, from, None, chunk)),
            Self::CopyFileRange => {
                copy_in_chunks(len, |chunk| copy_file_range(from, None, to, None, chunk))
            }
            Self::Splice => {
                let (reader, writer) = io::pipe().expect("pipe");
                copy_in_chunks(len, |chunk| {
                    let piped = splice(from, None, &writer, None, chunk, SpliceFFlags::empty())?;
                    let mut moved = 0;
                    while moved < piped {
                        match splice(
                            &reader,
                            None,
                            to,
                            None,
                            piped - moved,
                            SpliceFFlags::empty(),
                        )? {
                            0 => break,
                            len => moved += len,
                        }
                    }
                    Ok(moved)
                })
            }
        }
    }
}

/// Copies `len` bytes with `copy_chunk`, which copies at most the number of bytes that it gets,
/// and returns how many bytes it copied. Stops early when a copy returns 0, and repeats a copy that
/// fails with `EINTR`.
fn copy_in_chunks(
    len: usize,
    mut copy_chunk: impl FnMut(usize) -> nix::Result<usize>,
) -> nix::Result<usize> {
    const CHUNK: usize = 64 * 1024;

    let mut total = 0;
    while total < len {
        match copy_chunk((len - total).min(CHUNK)) {
            Ok(0) => break,
            Ok(copied) => total += copied,
            Err(Errno::EINTR) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(total)
}

/// The number of `SIGPIPE`s that [`count_sigpipe`] caught.
static SIGPIPES: AtomicU32 = AtomicU32::new(0);

extern "C" fn count_sigpipe(_: libc::c_int) {
    SIGPIPES.fetch_add(1, Ordering::Relaxed);
}

pub fn main() {
    const SIZE: usize = 300 * 1024 + 77;

    let remote = &Remote::start();

    let data = random_bytes(SIZE, 5);
    let remote_source = fresh_path("copy-src.bin");
    // A relative path, which stays local.
    let local_source = unique_name("copy-src.bin");
    remote.write_backing(&remote_source, &data);
    fs::write(&local_source, &data).expect("create the local source");

    copy_every_way(remote, &remote_source, &local_source, &data);

    let from = remote.open(&remote_source, OFlag::O_RDONLY);
    copy_at_offsets(remote, from.as_fd(), &data);
    copy_into_one_file(remote, &data);
    copy_into_a_full_pipe(remote);

    {
        let (mut reader, writer) = io::pipe().expect("pipe");
        let mut offset = 200;
        let spliced = splice(
            &from,
            Some(&mut offset),
            &writer,
            None,
            1000,
            SpliceFFlags::empty(),
        );
        assert_eq!(
            spliced,
            Ok(1000),
            "splice remote -> pipe with an offset should copy 1000 bytes"
        );
        assert_eq!(
            offset, 1200,
            "splice should advance the offset that it was given"
        );
        let mut buffer = [0; 1000];
        reader.read_exact(&mut buffer).expect("read the pipe");
        assert!(
            buffer == data[200..1200],
            "splice remote -> pipe with an offset should copy the file's content"
        );
        assert_eq!(
            lseek(&from, 0, Whence::SeekCur),
            Ok(0),
            "splice with an offset should keep the descriptor's offset"
        );
    }

    {
        let (sender, mut receiver) = UnixStream::pair().expect("socketpair");
        lseek(&from, 0, Whence::SeekSet).expect("lseek(0)");
        let mut sent = 0;
        while sent < 10_000 {
            match sendfile(&sender, &from, None, 10_000 - sent) {
                Ok(len @ 1..) => sent += len,
                result => panic!("sendfile remote -> socket after {sent} bytes: {result:?}"),
            }
        }
        let mut buffer = vec![0; 10_000];
        receiver
            .read_exact(&mut buffer)
            .expect("receive what sendfile sent");
        assert!(
            buffer == data[..10_000],
            "sendfile remote -> socket should copy the file's content"
        );
    }

    // As in the kernel, nothing copies to a local `O_APPEND` description: `copy_file_range`
    // fails with `EBADF`, and `sendfile` with `EINVAL`, before they copy anything. std's
    // `OpenOptions` doesn't truncate a file that it opens to append.
    let appended = unique_name("copy-append.bin");
    {
        let to = open(
            appended.as_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC | OFlag::O_APPEND | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o644),
        )
        .unwrap_or_else(|error| panic!("open({appended}, O_APPEND): {error}"));
        let copied = copy_file_range(&from, Some(&mut 0), &to, None, 1000);
        assert_eq!(
            copied,
            Err(Errno::EBADF),
            "copy_file_range remote -> local O_APPEND should fail with EBADF"
        );
        let sent = sendfile(&to, &from, Some(&mut 0), 1000);
        assert_eq!(
            sent,
            Err(Errno::EINVAL),
            "sendfile remote -> local O_APPEND should fail with EINVAL"
        );
    }
    expect_file(
        "after the failed copies to an O_APPEND description",
        Path::new(&appended),
        b"",
    );

    // `sendfile` to a pipe without a reader fails with `EPIPE`, and sends `SIGPIPE` to the thread.
    let (_, writer) = io::pipe().expect("a pipe without a reader");
    SIGPIPES.store(0, Ordering::Relaxed);
    // SAFETY: the handler only counts the signals.
    unsafe { signal(Signal::SIGPIPE, SigHandler::Handler(count_sigpipe)) }.expect("handle SIGPIPE");
    let sent = sendfile(&writer, &from, Some(&mut 0), 1000);
    // SAFETY: ignoring a signal runs no code.
    unsafe { signal(Signal::SIGPIPE, SigHandler::SigIgn) }.expect("ignore SIGPIPE");
    assert_eq!(
        sent,
        Err(Errno::EPIPE),
        "sendfile remote -> pipe without a reader should fail with EPIPE"
    );
    assert_eq!(
        SIGPIPES.load(Ordering::Relaxed),
        1,
        "sendfile remote -> pipe without a reader should send one SIGPIPE"
    );

    splice_into_a_full_pipe_without_a_reader(from.as_fd());
    sendfile_from_a_stream(remote);
}

/// A non-blocking `splice` into a full pipe without a reader fails with `EPIPE` and sends
/// `SIGPIPE`, as into a pipe with room, rather than fail with `EAGAIN`.
fn splice_into_a_full_pipe_without_a_reader(from: BorrowedFd) {
    // The reader is closed at the end of the block, once the pipe is full.
    let writer = {
        let (_reader, mut writer) = io::pipe().expect("pipe");
        fcntl(&writer, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).expect("make the pipe non-blocking");
        loop {
            match writer.write(&[0; 4096]) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill the pipe: {error}"),
            }
        }
        writer
    };

    SIGPIPES.store(0, Ordering::Relaxed);
    // SAFETY: the handler only counts the signals.
    unsafe { signal(Signal::SIGPIPE, SigHandler::Handler(count_sigpipe)) }.expect("handle SIGPIPE");
    let spliced = splice(
        from,
        None,
        &writer,
        None,
        1000,
        SpliceFFlags::SPLICE_F_NONBLOCK,
    );
    // SAFETY: ignoring a signal runs no code.
    unsafe { signal(Signal::SIGPIPE, SigHandler::SigIgn) }.expect("ignore SIGPIPE");
    assert_eq!(
        spliced,
        Err(Errno::EPIPE),
        "a non-blocking splice into a full pipe without a reader should fail with EPIPE"
    );
    assert_eq!(
        SIGPIPES.load(Ordering::Relaxed),
        1,
        "a non-blocking splice into a full pipe without a reader should send one SIGPIPE"
    );
}

/// `sendfile` into a remote file reads only from a regular file or a block device, as in the
/// kernel, so a pipe or a socket as the source fails with `EINVAL`, and with an offset, with
/// `ESPIPE`. The pipe and the socket hold data, so that a copy that wrongly succeeds shows.
fn sendfile_from_a_stream(remote: &Remote) {
    let to = remote.open(
        fresh_path("copy-from-stream.bin"),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC,
    );

    let (reader, mut writer) = io::pipe().expect("pipe");
    writer.write_all(b"data").expect("write to the pipe");
    assert_eq!(
        sendfile(&to, &reader, None, 4),
        Err(Errno::EINVAL),
        "sendfile pipe -> remote should fail with EINVAL"
    );
    assert_eq!(
        sendfile(&to, &reader, Some(&mut 0), 4),
        Err(Errno::ESPIPE),
        "sendfile pipe -> remote with an offset should fail with ESPIPE"
    );

    let (mut sender, receiver) = UnixStream::pair().expect("socketpair");
    sender.write_all(b"data").expect("send to the socket");
    assert_eq!(
        sendfile(&to, &receiver, None, 4),
        Err(Errno::EINVAL),
        "sendfile socket -> remote should fail with EINVAL"
    );
}

/// Copies the source with each method, from a remote or a local file, to a remote or a local
/// file.
fn copy_every_way(remote: &Remote, remote_source: &str, local_source: &str, data: &[u8]) {
    let cases = [
        (Method::Sendfile, true, false),
        (Method::Sendfile, false, true),
        (Method::Sendfile, true, true),
        (Method::CopyFileRange, true, false),
        (Method::CopyFileRange, false, true),
        (Method::CopyFileRange, true, true),
        (Method::Splice, true, false),
        (Method::Splice, false, true),
        (Method::Splice, true, true),
    ];
    for (index, (method, from_remote, to_remote)) in cases.into_iter().enumerate() {
        let side = |is_remote| if is_remote { "remote" } else { "local" };
        let name = format!(
            "{} {} -> {}",
            method.name(),
            side(from_remote),
            side(to_remote)
        );
        let destination_name = format!("copy-dst-{index}.bin");
        let destination_relative = fresh_path(&destination_name);
        let source = if from_remote {
            remote.path(remote_source)
        } else {
            local_source.into()
        };
        let destination = if to_remote {
            remote.path(&destination_relative)
        } else {
            unique_name(&destination_name).into()
        };

        {
            let mut from = File::open(&source)
                .unwrap_or_else(|error| panic!("{name}: open {}: {error}", source.display()));
            let mut to = File::create(&destination).unwrap_or_else(|error| {
                panic!("{name}: create {}: {error}", destination.display())
            });
            let copied = method.copy(from.as_fd(), to.as_fd(), data.len());
            assert_eq!(copied, Ok(data.len()), "{name} should copy the whole file");
            let size = data.len() as u64;
            assert_eq!(
                (from.stream_position().ok(), to.stream_position().ok()),
                (Some(size), Some(size)),
                "{name} should advance both offsets"
            );
        }
        if to_remote {
            remote.expect_backing(&name, &destination_relative, data);
        } else {
            expect_file(&name, &destination, data);
        }
    }
}

/// `sendfile` and `copy_file_range` with explicit offsets, which don't move the descriptors'
/// offsets.
fn copy_at_offsets(remote: &Remote, from: BorrowedFd, data: &[u8]) {
    let local = unique_name("copy-off.bin");
    {
        let to = File::create(&local).unwrap_or_else(|error| panic!("create {local}: {error}"));
        let mut offset = 1000;
        let mut sent = 0;
        while sent < 5000 {
            match sendfile(&to, from, Some(&mut offset), 5000 - sent) {
                Ok(len @ 1..) => sent += len,
                result => panic!("sendfile remote -> local after {sent} bytes: {result:?}"),
            }
        }
        assert_eq!(
            offset, 6000,
            "sendfile should advance the offset that it was given"
        );
        assert_eq!(
            lseek(from, 0, Whence::SeekCur),
            Ok(0),
            "sendfile with an offset should keep the descriptor's offset"
        );
    }
    expect_file(
        "after sendfile with an offset",
        Path::new(&local),
        &data[1000..6000],
    );

    let relative = fresh_path("copy-off.bin");
    {
        let to = remote.open(&relative, OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC);
        let (mut offset_in, mut offset_out) = (100, 0);
        let mut copied = 0;
        while copied < 4096 {
            match copy_file_range(
                from,
                Some(&mut offset_in),
                &to,
                Some(&mut offset_out),
                4096 - copied,
            ) {
                Ok(len @ 1..) => copied += len,
                result => {
                    panic!("copy_file_range remote -> remote after {copied} bytes: {result:?}")
                }
            }
        }
        assert_eq!(
            (offset_in, offset_out),
            (4196, 4096),
            "copy_file_range should advance the offsets that it was given"
        );
        assert_eq!(
            (
                lseek(from, 0, Whence::SeekCur),
                lseek(&to, 0, Whence::SeekCur)
            ),
            (Ok(0), Ok(0)),
            "copy_file_range with offsets should keep the descriptors' offsets"
        );
    }
    remote.expect_backing(
        "after copy_file_range with offsets",
        &relative,
        &data[100..4196],
    );
}

/// `copy_file_range` within one file fails with `EINVAL` when the ranges overlap, even through
/// two descriptions of the file, and copies ranges that don't.
fn copy_into_one_file(remote: &Remote, data: &[u8]) {
    let relative = fresh_path("copy-overlap.bin");
    remote.write_backing(&relative, &data[..4096]);
    let first = remote.open(&relative, OFlag::O_RDWR);
    let second = remote.open(&relative, OFlag::O_RDWR);

    let copied = copy_file_range(&first, Some(&mut 0), &first, Some(&mut 100), 1000);
    assert_eq!(
        copied,
        Err(Errno::EINVAL),
        "copy_file_range onto an overlapping range of the file should fail with EINVAL"
    );
    let copied = copy_file_range(&first, Some(&mut 100), &second, Some(&mut 0), 1000);
    assert_eq!(
        copied,
        Err(Errno::EINVAL),
        "copy_file_range onto an overlapping range through another description should fail \
         with EINVAL"
    );
    let copied = copy_file_range(&first, Some(&mut 0), &second, Some(&mut 2000), 1000);
    assert_eq!(
        copied,
        Ok(1000),
        "copy_file_range between separate ranges of the file should copy 1000 bytes"
    );
    let mut expected = data[..4096].to_vec();
    expected[2000..3000].copy_from_slice(&data[..1000]);
    remote.expect_backing(
        "after copy_file_range between separate ranges of the file",
        &relative,
        &expected,
    );
}

/// `sendfile` and `splice` from a remote file into a pipe that fills up return the bytes that fit,
/// as in the kernel, rather than waiting until the pipe is drained, which the program does only
/// after the copy. The pipes hold 64 KiB, less than the supervisor reads from the remote in one
/// request, and 1 MiB, which one of these requests fills.
fn copy_into_a_full_pipe(remote: &Remote) {
    const SIZE: usize = 3 * 1024 * 1024 + 77;

    let data = random_bytes(SIZE, 7);
    let relative = fresh_path("copy-pipe.bin");
    remote.write_backing(&relative, &data);

    for (method, pipe_size) in [
        (Method::Sendfile, 64 * 1024),
        (Method::Splice, 64 * 1024),
        (Method::Sendfile, 1024 * 1024),
        (Method::Splice, 1024 * 1024),
    ] {
        let name = format!("{} into a pipe of {pipe_size} bytes", method.name());
        let from = remote.open(&relative, OFlag::O_RDONLY);
        let (mut reader, writer) = io::pipe().expect("pipe");
        let capacity = fcntl(&writer, FcntlArg::F_SETPIPE_SZ(pipe_size))
            .unwrap_or_else(|error| panic!("{name}: F_SETPIPE_SZ: {error}"));

        let mut copied = vec![0; SIZE];
        let mut filled = 0;
        let mut largest = 0;
        while filled < SIZE {
            let left = SIZE - filled;
            let moved = match method {
                Method::Sendfile => sendfile(&writer, &from, None, left),
                Method::Splice => splice(&from, None, &writer, None, left, SpliceFFlags::empty()),
                Method::CopyFileRange => unreachable!("`copy_file_range` doesn't take a pipe"),
            };
            let moved =
                moved.unwrap_or_else(|error| panic!("{name}, after {filled} bytes: {error}"));
            assert_ne!(
                moved, 0,
                "{name} should copy the whole file, and ended after {filled} bytes"
            );
            largest = largest.max(moved);
            reader
                .read_exact(&mut copied[filled..filled + moved])
                .unwrap_or_else(|error| panic!("{name}: read the pipe: {error}"));
            filled += moved;
        }

        assert!(
            largest <= capacity as usize,
            "{name}: a call should copy at most the pipe's {capacity} bytes, and copied {largest}"
        );
        assert!(copied == data, "{name} should copy the file's content");
    }
}
