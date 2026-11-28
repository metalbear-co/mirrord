//! Conversions between the kernel's structs and the file types of `mirrord-protocol`.

use std::{io, mem};

use mirrord_protocol::file::{FsMetadataInternalV2, MetadataInternal, Timespec};
use nix::errno::Errno;

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests;

/// Splits nanoseconds since the epoch into seconds and nanoseconds.
fn split_nanos(nanos: i64) -> (i64, i64) {
    (
        nanos.div_euclid(1_000_000_000),
        nanos.rem_euclid(1_000_000_000),
    )
}

/// Fills a `stat` from the remote metadata, whose times are nanoseconds since the epoch.
///
/// The fields have other types on x86-64 and AArch64 (`st_nlink`, `st_blksize`), hence the
/// casts.
#[allow(clippy::unnecessary_cast)]
pub fn to_stat(meta: &MetadataInternal) -> libc::stat {
    // SAFETY: a zeroed `stat` is a valid value.
    let mut stat: libc::stat = unsafe { mem::zeroed() };
    stat.st_dev = meta.device_id;
    stat.st_ino = meta.inode;
    stat.st_mode = meta.mode;
    stat.st_nlink = meta.hard_links as _;
    stat.st_uid = meta.user_id;
    stat.st_gid = meta.group_id;
    stat.st_rdev = meta.rdevice_id;
    stat.st_size = meta.size as i64;
    stat.st_blksize = meta.block_size as _;
    stat.st_blocks = meta.blocks as i64;
    (stat.st_atime, stat.st_atime_nsec) = split_nanos(meta.access_time);
    (stat.st_mtime, stat.st_mtime_nsec) = split_nanos(meta.modification_time);
    (stat.st_ctime, stat.st_ctime_nsec) = split_nanos(meta.creation_time);

    stat
}

fn statx_time(nanos: i64) -> libc::statx_timestamp {
    let (tv_sec, tv_nsec) = split_nanos(nanos);
    // SAFETY: a zeroed `statx_timestamp` is a valid value.
    let mut time: libc::statx_timestamp = unsafe { mem::zeroed() };
    time.tv_sec = tv_sec;
    time.tv_nsec = tv_nsec as u32;

    time
}

/// Fills a `statx` from the remote metadata. As the kernel does, it fills the basic stats
/// whatever the requested mask, and `stx_mask` tells which they are, without the birth time and
/// the mount id that the protocol doesn't have.
pub fn to_statx(meta: &MetadataInternal) -> libc::statx {
    // SAFETY: a zeroed `statx` is a valid value.
    let mut statx: libc::statx = unsafe { mem::zeroed() };
    statx.stx_mask = libc::STATX_BASIC_STATS;
    statx.stx_blksize = meta.block_size as u32;
    statx.stx_nlink = meta.hard_links as u32;
    statx.stx_uid = meta.user_id;
    statx.stx_gid = meta.group_id;
    statx.stx_mode = meta.mode as u16;
    statx.stx_ino = meta.inode;
    statx.stx_size = meta.size;
    statx.stx_blocks = meta.blocks;
    statx.stx_atime = statx_time(meta.access_time);
    statx.stx_mtime = statx_time(meta.modification_time);
    statx.stx_ctime = statx_time(meta.creation_time);
    statx.stx_rdev_major = libc::major(meta.rdevice_id);
    statx.stx_rdev_minor = libc::minor(meta.rdevice_id);
    statx.stx_dev_major = libc::major(meta.device_id);
    statx.stx_dev_minor = libc::minor(meta.device_id);

    statx
}

/// Fills a `statfs` from the remote metadata. As in the kernel, a zero `f_frsize`, for example
/// from a remote that sends only the fields of the first protocol version, falls back to
/// `f_bsize`.
///
/// The fields have other types in glibc and musl, but the same layout, hence the casts.
pub fn to_statfs(fs: &FsMetadataInternalV2) -> libc::statfs {
    // SAFETY: a zeroed `statfs` is a valid value.
    let mut statfs: libc::statfs = unsafe { mem::zeroed() };
    statfs.f_type = fs.filesystem_type as _;
    statfs.f_bsize = fs.block_size as _;
    statfs.f_blocks = fs.blocks;
    statfs.f_bfree = fs.blocks_free;
    statfs.f_bavail = fs.blocks_available;
    statfs.f_files = fs.files;
    statfs.f_ffree = fs.files_free;
    // SAFETY: `fsid_t` holds `[c_int; 2]`, in private fields.
    unsafe {
        std::ptr::write(
            (&raw mut statfs.f_fsid).cast::<[i32; 2]>(),
            fs.filesystem_id,
        )
    };
    statfs.f_namelen = fs.name_len as _;
    let fragment_size = if fs.fragment_size == 0 {
        fs.block_size
    } else {
        fs.fragment_size
    };
    statfs.f_frsize = fragment_size as _;
    // SAFETY: `f_flags` is the 64-bit field right after `f_frsize`, on x86-64 and AArch64 alike,
    // which the libc crate keeps private, as padding.
    unsafe {
        let base = (&raw mut statfs).cast::<u8>();
        let f_flags = base.add(mem::offset_of!(libc::statfs, f_frsize) + mem::size_of::<i64>());
        std::ptr::write_unaligned(f_flags.cast::<i64>(), fs.flags);
    }

    statfs
}

/// Converts the times of `utimes` and `futimesat` to those of `utimensat`, and checks them as the
/// kernel does.
#[cfg(target_arch = "x86_64")]
pub fn timeval_to_timespec(tv: libc::timeval) -> io::Result<libc::timespec> {
    if !(0..1_000_000).contains(&tv.tv_usec) {
        return Err(io::Error::from(Errno::EINVAL));
    }

    Ok(libc::timespec {
        tv_sec: tv.tv_sec,
        tv_nsec: tv.tv_usec * 1000,
    })
}

/// Checks the times of `utimensat` as the kernel does.
pub fn check_timespec(ts: &libc::timespec) -> io::Result<()> {
    if ts.tv_nsec == libc::UTIME_NOW
        || ts.tv_nsec == libc::UTIME_OMIT
        || (0..1_000_000_000).contains(&ts.tv_nsec)
    {
        Ok(())
    } else {
        Err(Errno::EINVAL.into())
    }
}

/// Converts the times of `utimensat`, which the caller has checked with [`check_timespec`], to
/// those of a `FutimensRequest`.
pub fn to_protocol_times(times: Option<[libc::timespec; 2]>) -> Option<[Timespec; 2]> {
    times.map(|times| {
        times.map(|ts| Timespec {
            tv_sec: ts.tv_sec,
            tv_nsec: ts.tv_nsec,
        })
    })
}
