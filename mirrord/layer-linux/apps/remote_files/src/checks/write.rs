//! Checks `write`, `pwrite`, `writev`, `pwritev` and `pwritev2` with its `RWF_*` flags, holes,
//! `O_TRUNC` (including with `O_RDONLY`, of a file opened as a directory, which fails, and with
//! `O_APPEND`), `O_APPEND` (including from two processes, with separate and shared descriptions),
//! the mode of a file that `O_CREAT` creates through a dangling symlink, and `ftruncate` that grows
//! and shrinks a file. The checks compare the backing files with what they wrote.

use core::assert_matches;
use std::{
    fs::{self, File},
    io::{IoSlice, Write},
    os::fd::{AsFd, AsRawFd},
    path::Path,
};

use itertools::Itertools;
use layer_linux_apps_common::process::Child;
use nix::{
    errno::Errno,
    fcntl::{AT_FDCWD, FcntlArg, OFlag, fcntl, open},
    sys::{
        stat::{Mode, fstat, stat, umask},
        uio::{pread, pwrite, pwritev, writev},
        wait::WaitStatus,
    },
    unistd::{Whence, ftruncate, lseek, symlinkat, write},
};

use super::{Remote, content::random_bytes, fresh_path, unique_name};

/// `pwritev2(2)` of one buffer, at `offset`, or at the file's offset when it's -1, with the
/// `RWF_*` flags `flags`.
fn pwritev2(fd: impl AsFd, data: &[u8], offset: i64, flags: libc::c_int) -> nix::Result<usize> {
    let iov = [libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    }];
    // SAFETY: the vector describes `data`, which outlives the call, and which the kernel only
    // reads.
    let len = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_pwritev2,
            fd.as_fd().as_raw_fd(),
            iov.as_ptr(),
            1,
            offset,
            0,
            flags,
        )
    })?;

    Ok(len as usize)
}

pub fn main() {
    let remote = &Remote::start();

    write_calls(remote);
    big_write(remote);
    truncating_opens(remote);
    pwritev2_flags(remote);
    appends(remote);
    create_through_a_dangling_symlink(remote);
    append_from_two_processes(remote, &fresh_path("append2-separate.txt"), false);
    append_from_two_processes(remote, &fresh_path("append2-shared.txt"), true);
    grow_and_shrink(remote);
}

/// `write`, `writev`, `pwrite`, `pwritev` and `pwritev2`, and a write past the end, which leaves a
/// hole of zeros.
fn write_calls(remote: &Remote) {
    let relative = fresh_path("write.txt");
    let file = remote.open(&relative, OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL);

    assert_eq!(
        write(&file, b"hello "),
        Ok(6),
        "a write of 6 bytes should write them all"
    );
    let iov = [
        IoSlice::new(b"wor"),
        IoSlice::new(b""),
        IoSlice::new(b"ld\n"),
    ];
    assert_eq!(
        writev(&file, &iov),
        Ok(6),
        "a writev of 3 + 0 + 3 bytes should write them all"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(12),
        "write and writev should advance the offset"
    );

    assert_eq!(
        pwrite(&file, b"HELLO", 0),
        Ok(5),
        "a pwrite of 5 bytes at 0 should write them all"
    );
    assert_eq!(
        pwritev(&file, &[IoSlice::new(b"W"), IoSlice::new(b"O")], 6),
        Ok(2),
        "a pwritev of 1 + 1 bytes at 6 should write them all"
    );
    assert_eq!(
        pwritev2(&file, b"R", 8, 0),
        Ok(1),
        "a pwritev2 of 1 byte at 8 should write it"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(12),
        "pwrite, pwritev and pwritev2 with an offset should not move the offset"
    );

    assert_eq!(
        pwritev2(&file, b"!", -1, 0),
        Ok(1),
        "a pwritev2 of 1 byte at the offset -1 should write it"
    );
    assert_eq!(
        lseek(&file, 0, Whence::SeekCur),
        Ok(13),
        "pwritev2 at the offset -1 should write at the file's offset, and advance it"
    );
    remote.expect_backing(
        "after write, pwrite, writev, pwritev and pwritev2",
        &relative,
        b"HELLO WORld\n!",
    );

    let mut buffer = [0; 64];
    assert_eq!(
        pread(&file, &mut buffer, 0),
        Ok(13),
        "a pread through the same descriptor should read the 13 bytes written"
    );
    assert_eq!(
        &buffer[..13],
        b"HELLO WORld\n!",
        "a pread through the same descriptor should read what was written"
    );

    assert_eq!(
        lseek(&file, 20, Whence::SeekSet),
        Ok(20),
        "lseek past the end should succeed"
    );
    assert_eq!(
        write(&file, b"X"),
        Ok(1),
        "a write past the end should write 1 byte"
    );
    remote.expect_backing(
        "after a write past the end",
        &relative,
        b"HELLO WORld\n!\0\0\0\0\0\0\0X",
    );
    assert_eq!(
        fstat(&file).map(|stat| stat.st_size),
        Ok(21),
        "fstat after the write past the end should return the new size"
    );
}

fn big_write(remote: &Remote) {
    const SIZE: usize = (1 << 20) + 13;

    let data = random_bytes(SIZE, 2);
    let relative = fresh_path("write-big.bin");
    {
        let mut file =
            File::from(remote.open(&relative, OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC));
        file.write_all(&data).expect("a write of 1 MiB + 13 bytes");
        assert_eq!(
            lseek(&file, 0, Whence::SeekCur),
            Ok(SIZE as i64),
            "the offset after the write should be at the end"
        );
    }
    remote.expect_backing("after a big write", &relative, &data);
}

/// `O_TRUNC` truncates at the open, even with `O_RDONLY`, and `O_DIRECTORY`, or a trailing slash,
/// fails on a regular file before `O_TRUNC` truncates it.
fn truncating_opens(remote: &Remote) {
    let relative = fresh_path("trunc.txt");
    remote.write_backing(&relative, b"old content");
    {
        let file = remote.open(&relative, OFlag::O_WRONLY | OFlag::O_TRUNC);
        assert_eq!(
            stat(&remote.backing_path(&relative)).map(|stat| stat.st_size),
            Ok(0),
            "O_TRUNC: the backing file should be empty right after the open"
        );
        assert_eq!(
            write(&file, b"new"),
            Ok(3),
            "a write after O_TRUNC should write 3 bytes"
        );
    }
    remote.expect_backing("after an O_TRUNC open and a write", &relative, b"new");

    // Linux truncates with `O_RDONLY` too, and the descriptor stays read-only.
    let relative = fresh_path("trunc-rdonly.txt");
    remote.write_backing(&relative, b"old content");
    {
        let file = remote.open(&relative, OFlag::O_RDONLY | OFlag::O_TRUNC);
        assert_eq!(
            stat(&remote.backing_path(&relative)).map(|stat| stat.st_size),
            Ok(0),
            "O_RDONLY | O_TRUNC: the backing file should be empty right after the open"
        );
        assert_eq!(
            write(&file, b"new"),
            Err(Errno::EBADF),
            "a write after O_RDONLY | O_TRUNC should fail with EBADF"
        );
    }

    let relative = fresh_path("notdir.txt");
    remote.write_backing(&relative, b"keep");
    let path = remote.path(&relative);
    let opened = open(
        &path,
        OFlag::O_WRONLY | OFlag::O_DIRECTORY | OFlag::O_TRUNC | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    assert_matches!(
        opened,
        Err(Errno::ENOTDIR),
        "open(O_WRONLY | O_DIRECTORY | O_TRUNC) of a file should fail with ENOTDIR"
    );

    let mut slashed = path.into_os_string();
    slashed.push("/");
    let opened = open(
        Path::new(&slashed),
        OFlag::O_WRONLY | OFlag::O_TRUNC | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    assert_matches!(
        opened,
        Err(Errno::ENOTDIR),
        "open(\"file/\", O_WRONLY | O_TRUNC) should fail with ENOTDIR"
    );
    remote.expect_backing(
        "after the failed O_TRUNC opens of a file as a directory",
        &relative,
        b"keep",
    );
}

/// `RWF_APPEND` appends at any offset, `RWF_DSYNC` writes, and an unknown flag fails with
/// `EOPNOTSUPP` before it writes anything.
fn pwritev2_flags(remote: &Remote) {
    const RWF_UNKNOWN: libc::c_int = 0x4000_0000;

    let relative = fresh_path("rwf.txt");
    remote.write_backing(&relative, b"abc");
    {
        let file = remote.open(&relative, OFlag::O_RDWR);
        assert_eq!(
            pwritev2(&file, b"de", 0, libc::RWF_APPEND),
            Ok(2),
            "pwritev2(RWF_APPEND) of 2 bytes at 0 should write them"
        );
        assert_eq!(
            lseek(&file, 0, Whence::SeekCur),
            Ok(0),
            "pwritev2(RWF_APPEND) with an offset should not move the offset"
        );
        assert_eq!(
            pwritev2(&file, b"X", 0, libc::RWF_DSYNC),
            Ok(1),
            "pwritev2(RWF_DSYNC) of 1 byte at 0 should write it"
        );
        assert_eq!(
            pwritev2(&file, b"Y", 0, RWF_UNKNOWN),
            Err(Errno::EOPNOTSUPP),
            "pwritev2 with an unknown flag should fail with EOPNOTSUPP"
        );
    }
    remote.expect_backing(
        "after pwritev2 with RWF_APPEND, RWF_DSYNC and an unknown flag",
        &relative,
        b"Xbcde",
    );
}

/// `O_APPEND` appends regardless of the offset, even when `O_TRUNC` has truncated the file at the
/// open, or when `F_SETFL` added it to a description that was opened without it.
fn appends(remote: &Remote) {
    let relative = fresh_path("append1.txt");
    remote.write_backing(&relative, b"abc");
    {
        let file = remote.open(&relative, OFlag::O_RDWR | OFlag::O_APPEND);
        let _ = lseek(&file, 0, Whence::SeekSet);
        assert_eq!(
            write(&file, b"def"),
            Ok(3),
            "a write after lseek(0) on O_APPEND should write 3 bytes"
        );
        assert_eq!(
            lseek(&file, 0, Whence::SeekCur),
            Ok(6),
            "O_APPEND: the offset should be at the new end"
        );

        let mut buffer = [0; 3];
        assert_eq!(
            pread(&file, &mut buffer, 0),
            Ok(3),
            "a pread on O_APPEND should read 3 bytes"
        );
        assert_eq!(
            &buffer, b"abc",
            "a pread on O_APPEND should read at its offset"
        );

        let _ = lseek(&file, 1, Whence::SeekSet);
        assert_eq!(
            writev(&file, &[IoSlice::new(b"g"), IoSlice::new(b"h")]),
            Ok(2),
            "a writev on O_APPEND should write 2 bytes"
        );
    }
    remote.expect_backing(
        "after the writes on O_APPEND at other offsets",
        &relative,
        b"abcdefgh",
    );

    let relative = fresh_path("trunc-append.txt");
    remote.write_backing(&relative, b"old content");
    {
        let file = remote.open(
            &relative,
            OFlag::O_WRONLY | OFlag::O_TRUNC | OFlag::O_APPEND,
        );
        assert_eq!(
            write(&file, b"ab"),
            Ok(2),
            "a write after O_TRUNC | O_APPEND should write 2 bytes"
        );
        let _ = lseek(&file, 0, Whence::SeekSet);
        assert_eq!(
            write(&file, b"cd"),
            Ok(2),
            "a write after lseek(0) on O_TRUNC | O_APPEND should write 2 bytes"
        );
    }
    remote.expect_backing("after the writes on O_TRUNC | O_APPEND", &relative, b"abcd");

    let relative = fresh_path("setfl.txt");
    remote.write_backing(&relative, b"abc");
    {
        let file = remote.open(&relative, OFlag::O_RDWR);
        fcntl(&file, FcntlArg::F_SETFL(OFlag::O_APPEND)).expect("fcntl(F_SETFL, O_APPEND)");
        let flags = fcntl(&file, FcntlArg::F_GETFL).map(OFlag::from_bits_truncate);
        assert_matches!(
            flags,
            Ok(flags) if flags.contains(OFlag::O_APPEND),
            "F_GETFL should show O_APPEND after F_SETFL"
        );
        assert_eq!(
            write(&file, b"de"),
            Ok(2),
            "a write after F_SETFL(O_APPEND) should write 2 bytes"
        );
    }
    remote.expect_backing("after a write after F_SETFL(O_APPEND)", &relative, b"abcde");
}

/// `O_CREAT` through a dangling symlink creates its target, with the mode that the open asks for,
/// which no umask of the remote gives.
fn create_through_a_dangling_symlink(remote: &Remote) {
    let link = fresh_path("dangling");
    let target = fresh_path("dangling-target");
    let link_backing = remote.backing_path(&link);
    symlinkat(
        unique_name("dangling-target").as_str(),
        AT_FDCWD,
        &link_backing,
    )
    .unwrap_or_else(|error| panic!("symlink({}): {error}", link_backing.display()));

    let old_umask = umask(Mode::empty());
    let created = open(
        &remote.path(&link),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o604),
    );
    umask(old_umask);
    created.expect("open(O_CREAT) through a dangling symlink");

    let mode = stat(&remote.backing_path(&target)).map(|stat| stat.st_mode & 0o7777);
    assert_eq!(
        mode,
        Ok(0o604),
        "the symlink's target should have the mode 0604 of the open, and has {:?}",
        mode.map(|mode| format!("{mode:o}"))
    );
}

/// Two processes append records to the file at `relative`, through separate descriptions or a
/// `shared` one, and none of the records is lost or torn.
fn append_from_two_processes(remote: &Remote, relative: &str, shared: bool) {
    const RECORDS: usize = 200;
    const RECORD_LEN: usize = 32;

    let how = if shared {
        "a shared description"
    } else {
        "separate descriptions"
    };
    let backing = remote.backing_path(relative);
    fs::write(&backing, b"")
        .unwrap_or_else(|error| panic!("append ({how}): create {}: {error}", backing.display()));

    let path = remote.path(relative);
    let open_appending = || {
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap_or_else(|error| panic!("append ({how}): open {}: {error}", path.display()))
    };
    // A failed write ends the writer with a panic, which its parent sees as its failure.
    let write_records = |mut file: &File, writer: u8| {
        for index in 0..RECORDS {
            let record = format!(
                "{} {index:05} {:<23}\n",
                char::from(b'A' + writer),
                "record"
            );
            file.write_all(record.as_bytes()).expect("write a record");
        }
        0
    };

    let writers = {
        let shared_file = shared.then(open_appending);
        (0..2)
            .map(|writer| {
                // SAFETY: the checks don't spawn threads.
                unsafe {
                    Child::fork(|| match &shared_file {
                        Some(file) => write_records(file, writer),
                        None => write_records(&open_appending(), writer),
                    })
                }
            })
            .collect_vec()
    };
    for (writer, child) in writers.into_iter().enumerate() {
        assert_matches!(
            child.and_then(Child::wait),
            Ok(WaitStatus::Exited(_, 0)),
            "append ({how}): writer {writer} should exit with 0"
        );
    }

    let content = fs::read(&backing)
        .unwrap_or_else(|error| panic!("append ({how}): read {}: {error}", backing.display()));
    assert_eq!(
        content.len(),
        2 * RECORDS * RECORD_LEN,
        "append ({how}): the backing file should hold all the records"
    );
    let mut next_index = [0; 2];
    for (index, record) in content.chunks(RECORD_LEN).enumerate() {
        let record_index = std::str::from_utf8(&record[2..7])
            .ok()
            .and_then(|digits| digits.parse::<usize>().ok());
        let writer = usize::from(record[0].wrapping_sub(b'A'));
        match next_index.get_mut(writer) {
            Some(next) if record[RECORD_LEN - 1] == b'\n' && record_index == Some(*next) => {
                *next += 1
            }
            _ => panic!(
                "append ({how}): the record at {} should be the next record of a writer, and is \
                 {:?}",
                index * RECORD_LEN,
                String::from_utf8_lossy(&record[..RECORD_LEN - 1])
            ),
        }
    }
    assert_eq!(
        next_index, [RECORDS; 2],
        "O_APPEND from 2 processes with {how}: the file should hold all the records of each \
         process"
    );
}

/// `ftruncate` grows a file with zeros and shrinks it, and fails on an `O_RDONLY` descriptor.
fn grow_and_shrink(remote: &Remote) {
    let relative = fresh_path("ftruncate.bin");
    let data = random_bytes(1000, 3);
    remote.write_backing(&relative, &data);

    {
        let file = remote.open(&relative, OFlag::O_RDWR);
        ftruncate(&file, 5000).expect("ftruncate(5000)");
        let mut grown = data.clone();
        grown.resize(5000, 0);
        remote.expect_backing(
            "after ftruncate grows the file from 1000 to 5000 bytes",
            &relative,
            &grown,
        );
        assert_eq!(
            fstat(&file).map(|stat| stat.st_size),
            Ok(5000),
            "fstat after the grow should return the new size"
        );

        ftruncate(&file, 10).expect("ftruncate(10)");
        remote.expect_backing(
            "after ftruncate shrinks the file from 5000 to 10 bytes",
            &relative,
            &data[..10],
        );
        let mut buffer = [0; 100];
        assert_eq!(
            pread(&file, &mut buffer, 0),
            Ok(10),
            "a pread after the shrink should read 10 bytes"
        );
        assert_eq!(
            buffer[..10],
            data[..10],
            "a pread after the shrink should read the file's content"
        );
        assert_eq!(
            lseek(&file, 0, Whence::SeekEnd),
            Ok(10),
            "SEEK_END after the shrink should return 10"
        );
    }

    {
        let read_only = remote.open(&relative, OFlag::O_RDONLY);
        assert_matches!(
            ftruncate(&read_only, 0),
            Err(Errno::EINVAL | Errno::EBADF),
            "ftruncate of an O_RDONLY descriptor should fail"
        );
    }
}
