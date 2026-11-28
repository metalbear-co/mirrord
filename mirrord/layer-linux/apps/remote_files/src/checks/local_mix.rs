//! Checks that local files, pipes, sockets and the program's own memfds work normally while remote
//! files are open, even when descriptor numbers move between remote and local files with `dup2`.

use std::{
    ffi::CStr,
    fs::{self, File},
    io::{self, IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    path::Path,
};

use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::{
        mman::{MapFlags, ProtFlags},
        stat::fstat,
        uio::pread,
    },
    unistd::{Whence, dup, dup2, lseek},
};
use rustix::fs::{MemfdFlags, memfd_create};

use super::{
    Remote,
    content::{expect_file, random_bytes},
    copy::Method,
    fresh_path,
    mapping::Mapping,
    unique_name,
};

/// The program's own memfd is a local file, even when it has the name of a dummy.
fn own_memfd(name: &CStr) {
    // rustix's `memfd_create` makes the raw syscall, because the glibc that the program links
    // against is older than `memfd_create`.
    let mut memfd = File::from(
        memfd_create(name, MemfdFlags::CLOEXEC)
            .unwrap_or_else(|error| panic!("memfd_create({name:?}): {error}")),
    );

    memfd
        .write_all(b"memfd data")
        .unwrap_or_else(|error| panic!("memfd {name:?}: write: {error}"));
    let mut start = [0; 6];
    memfd
        .read_exact_at(&mut start, 0)
        .unwrap_or_else(|error| panic!("memfd {name:?}: pread: {error}"));
    assert_eq!(
        &start, b"memfd ",
        "memfd {name:?}: pread should read what was written"
    );
    let metadata = memfd
        .metadata()
        .unwrap_or_else(|error| panic!("memfd {name:?}: fstat: {error}"));
    assert!(
        metadata.is_file(),
        "memfd {name:?}: fstat should return a regular file"
    );
    assert_eq!(
        metadata.len(),
        10,
        "memfd {name:?}: fstat should return the size 10"
    );
    assert_eq!(
        memfd.stream_position().ok(),
        Some(10),
        "memfd {name:?}: the offset should be 10"
    );

    memfd
        .set_len(8192)
        .unwrap_or_else(|error| panic!("memfd {name:?}: ftruncate: {error}"));

    let mut mapping = Mapping::file(
        &memfd,
        8192,
        ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
        MapFlags::MAP_SHARED,
        0,
    )
    .unwrap_or_else(|error| panic!("memfd {name:?}: mmap(PROT_WRITE, MAP_SHARED): {error}"));
    mapping.bytes_mut()[100] = b'Z';
    let mut byte = [0];
    memfd
        .read_exact_at(&mut byte, 100)
        .unwrap_or_else(|error| panic!("memfd {name:?}: pread: {error}"));
    assert_eq!(
        &byte, b"Z",
        "memfd {name:?}: the write through the shared mapping should be in the file"
    );
}

pub fn main() {
    const CHUNKS: usize = 200;
    const CHUNK: usize = 517;
    const SIZE: usize = CHUNKS * CHUNK;

    let remote = &Remote::start();

    let remote_data = random_bytes(SIZE, 8);
    let mut local_data = random_bytes(SIZE, 9);
    let remote_relative = fresh_path("mix.bin");
    let local_name = unique_name("mix-local.bin");
    let local_name2 = unique_name("mix-local2.bin");
    let local_path = Path::new(&local_name);
    let mut remote_file = File::from(remote.open(
        &remote_relative,
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL,
    ));
    let mut local_file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(local_path)
        .unwrap_or_else(|error| panic!("create {local_name}: {error}"));

    for (remote_chunk, local_chunk) in remote_data.chunks(CHUNK).zip(local_data.chunks(CHUNK)) {
        remote_file
            .write_all(remote_chunk)
            .expect("an interleaved write to the remote file");
        local_file
            .write_all(local_chunk)
            .expect("an interleaved write to the local file");
    }

    remote_file.rewind().expect("lseek the remote file");
    local_file.rewind().expect("lseek the local file");
    let mut buffer = [0; CHUNK];
    for (index, (remote_chunk, local_chunk)) in remote_data
        .chunks(CHUNK)
        .zip(local_data.chunks(CHUNK))
        .enumerate()
    {
        remote_file
            .read_exact(&mut buffer)
            .expect("an interleaved read of the remote file");
        assert!(
            buffer == remote_chunk,
            "chunk {index} of the remote file should hold what was written"
        );
        local_file
            .read_exact(&mut buffer)
            .expect("an interleaved read of the local file");
        assert!(
            buffer == local_chunk,
            "chunk {index} of the local file should hold what was written"
        );
    }

    remote.expect_backing(
        "after the interleaved writes",
        &remote_relative,
        &remote_data,
    );
    expect_file("after the interleaved writes", local_path, &local_data);

    let metadata = local_file.metadata().expect("fstat of the local file");
    assert!(
        metadata.is_file(),
        "fstat of the local file should return a regular file"
    );
    assert_eq!(
        metadata.len(),
        SIZE as u64,
        "fstat of the local file should return its size"
    );
    assert_eq!(
        fcntl(&local_file, FcntlArg::F_GETFL).map(|flags| flags & libc::O_ACCMODE),
        Ok(libc::O_RDWR),
        "F_GETFL of the local file should return O_RDWR"
    );
    assert_eq!(
        local_file.seek(SeekFrom::End(0)).ok(),
        Some(SIZE as u64),
        "lseek to the end of the local file should return its size"
    );

    pipes_and_sockets();
    own_memfd(c"rf-app-memfd");
    own_memfd(c"mirrord-remote-999999999");

    {
        let mut mapping = Mapping::file(
            &local_file,
            SIZE,
            ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
            MapFlags::MAP_SHARED,
            0,
        )
        .expect("mmap(PROT_WRITE, MAP_SHARED) of a local file");
        mapping.bytes_mut()[..10].fill(b'Q');
        mapping.sync().expect("msync");
        let mut start = [0; 10];
        local_file
            .read_exact_at(&mut start, 0)
            .expect("pread of the local file");
        assert_eq!(
            &start, b"QQQQQQQQQQ",
            "the write through the shared mapping should be in the local file"
        );
        local_data[..10].fill(b'Q');
    }

    {
        let mut local_file2 = OwnedFd::from(
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&local_name2)
                .unwrap_or_else(|error| panic!("create {local_name2}: {error}")),
        );
        local_file.rewind().expect("lseek the local file");
        assert_eq!(
            Method::Sendfile.copy(local_file.as_fd(), local_file2.as_fd(), SIZE),
            Ok(SIZE),
            "sendfile local -> local should copy the whole file"
        );
        local_file.rewind().expect("lseek the local file");
        lseek(&local_file2, 0, Whence::SeekSet).expect("lseek the local copy");
        assert_eq!(
            Method::CopyFileRange.copy(local_file.as_fd(), local_file2.as_fd(), SIZE),
            Ok(SIZE),
            "copy_file_range local -> local should copy the whole file"
        );
        expect_file(
            "after the local copies",
            Path::new(&local_name2),
            &local_data,
        );

        let mut start = [0; 16];
        dup2(&remote_file, &mut local_file2).expect("dup2(remote, <local descriptor>)");
        assert_eq!(
            pread(&local_file2, &mut start, 0),
            Ok(16),
            "pread through the local descriptor number should read 16 bytes"
        );
        assert_eq!(
            start,
            remote_data[..16],
            "the local descriptor number should now read remote data"
        );
        assert_eq!(
            fstat(&local_file2).map(|stat| stat.st_size),
            Ok(SIZE as i64),
            "fstat of the local descriptor number should now return the remote file"
        );
    }

    // The descriptor number that the remote file took from the local one is free again, so that
    // the open below likely gets it.
    let mut start = [0; 16];
    let reopened = File::open(&local_name2).expect("reopen the local file");
    reopened
        .read_exact_at(&mut start, 0)
        .expect("pread of the reopened local file");
    assert_eq!(
        start,
        local_data[..16],
        "a local file reopened (descriptor {}) should read local data",
        reopened.as_raw_fd()
    );

    let mut remote_copy = dup(&remote_file).expect("dup(remote)");
    dup2(&local_file, &mut remote_copy).expect("dup2(local, <remote descriptor>)");
    assert_eq!(
        pread(&remote_copy, &mut start, 0),
        Ok(16),
        "pread through the remote descriptor number should read 16 bytes"
    );
    assert_eq!(
        start,
        local_data[..16],
        "the remote descriptor number should now read local data"
    );

    assert_eq!(
        pread(&remote_file, &mut start, 0),
        Ok(16),
        "pread through the original remote descriptor should read 16 bytes"
    );
    assert_eq!(
        start,
        remote_data[..16],
        "the original remote descriptor should still read remote data"
    );

    fs::remove_file(local_path).expect("remove the local file");
    fs::remove_file(&local_name2).expect("remove the local copy");
}

/// Pipes and sockets work next to remote files.
fn pipes_and_sockets() {
    let (mut reader, mut writer) = io::pipe().expect("pipe");
    for index in 0..500 {
        let letter = b"abcdefghijklmnopqrstuvwxyz"[index % 26];
        writer.write_all(&[letter; 100]).expect("write to the pipe");
        let mut received = [0; 100];
        reader.read_exact(&mut received).expect("read the pipe");
        assert_eq!(
            received, [letter; 100],
            "message {index} through the pipe should arrive intact"
        );
    }
    let written = writer.write_vectored(&[IoSlice::new(b"ab"), IoSlice::new(b"cd")]);
    assert_eq!(
        written.ok(),
        Some(4),
        "writev to the pipe should write 4 bytes"
    );
    let (mut x, mut y) = ([0; 2], [0; 2]);
    let read = reader.read_vectored(&mut [IoSliceMut::new(&mut x), IoSliceMut::new(&mut y)]);
    assert_eq!(read.ok(), Some(4), "readv of the pipe should read 4 bytes");
    assert_eq!(
        (&x, &y),
        (b"ab", b"cd"),
        "readv of the pipe should fill the buffers in order"
    );

    let (mut first, mut second) = UnixStream::pair().expect("socketpair");
    for _ in 0..200 {
        first.write_all(b"ping").expect("write to the socket");
        let mut received = [0; 4];
        second.read_exact(&mut received).expect("read the socket");
        assert_eq!(
            &received, b"ping",
            "the message through the socket should arrive intact"
        );
    }
}
