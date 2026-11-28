use super::*;

#[test]
fn metadata_converts_to_stat() {
    let meta = MetadataInternal {
        device_id: libc::makedev(8, 2),
        inode: 42,
        mode: libc::S_IFREG | 0o640,
        hard_links: 2,
        user_id: 1000,
        group_id: 100,
        rdevice_id: 0,
        size: 12345,
        access_time: 1_700_000_000_123_456_789,
        modification_time: -1,
        creation_time: 5,
        block_size: 4096,
        blocks: 24,
    };
    let stat = to_stat(&meta);
    assert_eq!(
        (stat.st_dev, stat.st_ino, stat.st_mode, stat.st_nlink),
        (meta.device_id, 42, meta.mode, 2)
    );
    assert_eq!(
        (
            stat.st_uid,
            stat.st_gid,
            stat.st_size,
            stat.st_blksize,
            stat.st_blocks
        ),
        (1000, 100, 12345, 4096, 24)
    );
    assert_eq!(
        (stat.st_atime, stat.st_atime_nsec),
        (1_700_000_000, 123_456_789)
    );
    assert_eq!((stat.st_mtime, stat.st_mtime_nsec), (-1, 999_999_999));
    assert_eq!((stat.st_ctime, stat.st_ctime_nsec), (0, 5));

    let statx = to_statx(&meta);
    assert_eq!(statx.stx_mask, libc::STATX_BASIC_STATS);
    assert_eq!((statx.stx_dev_major, statx.stx_dev_minor), (8, 2));
    assert_eq!(
        (statx.stx_ino, statx.stx_size, u32::from(statx.stx_mode)),
        (42, 12345, meta.mode)
    );
    assert_eq!(
        (statx.stx_atime.tv_sec, statx.stx_atime.tv_nsec),
        (1_700_000_000, 123_456_789)
    );
    assert_eq!(
        (statx.stx_mtime.tv_sec, statx.stx_mtime.tv_nsec),
        (-1, 999_999_999)
    );
}

#[test]
fn statfs_conversion() {
    let fs = FsMetadataInternalV2 {
        filesystem_type: 0xef53,
        block_size: 4096,
        blocks: 100,
        filesystem_id: [1, 2],
        name_len: 255,
        flags: 0x1020,
        ..Default::default()
    };
    let statfs = to_statfs(&fs);
    assert_eq!(
        (statfs.f_type, statfs.f_bsize, statfs.f_blocks),
        (0xef53, 4096, 100)
    );
    assert_eq!(statfs.f_namelen, 255);
    assert_eq!(statfs.f_frsize, 4096);
    let bytes = crate::sys::as_bytes(&statfs);
    let fsid = mem::offset_of!(libc::statfs, f_fsid);
    assert_eq!(
        &bytes[fsid..fsid + 8],
        [1i32.to_ne_bytes(), 2i32.to_ne_bytes()].concat()
    );
    let flags = mem::offset_of!(libc::statfs, f_frsize) + mem::size_of::<i64>();
    assert_eq!(&bytes[flags..flags + 8], 0x1020i64.to_ne_bytes());

    let statfs = to_statfs(&FsMetadataInternalV2 {
        fragment_size: 1024,
        ..fs
    });
    assert_eq!(statfs.f_frsize, 1024);
}

#[test]
fn check_timespec_accepts_what_the_kernel_accepts() {
    let ts = |tv_nsec| libc::timespec { tv_sec: 0, tv_nsec };
    for nsec in [0, 999_999_999, libc::UTIME_NOW, libc::UTIME_OMIT] {
        assert!(check_timespec(&ts(nsec)).is_ok(), "tv_nsec={nsec}");
    }
    for nsec in [1_000_000_000, -1, i64::MAX, i64::MIN] {
        let error = check_timespec(&ts(nsec)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL), "tv_nsec={nsec}");
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn timevals() {
    let tv = |tv_sec, tv_usec| libc::timeval { tv_sec, tv_usec };
    let ts = timeval_to_timespec(tv(5, 999_999)).unwrap();
    assert_eq!((ts.tv_sec, ts.tv_nsec), (5, 999_999_000));
    let ts = timeval_to_timespec(tv(-1, 0)).unwrap();
    assert_eq!((ts.tv_sec, ts.tv_nsec), (-1, 0));
    for usec in [
        1_000_000,
        -1,
        libc::suseconds_t::MAX,
        libc::suseconds_t::MIN,
    ] {
        let error = timeval_to_timespec(tv(0, usec)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL), "tv_usec={usec}");
    }
}
