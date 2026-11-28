use std::num::NonZeroUsize;

use itertools::Itertools;
use nix::{
    sys::mman::{MapFlags, ProtFlags, mmap_anonymous, munmap},
    unistd::gettid,
};

use super::*;

#[test]
fn total_len_and_scatter_follow_the_segments() {
    let segments: Segments = vec![(100, 3), (200, 0), (300, 4)];
    assert_eq!(total_len(&segments).unwrap(), 7);
    assert_eq!(
        scatter(&segments, b"abcde").collect_vec(),
        vec![(100, &b"abc"[..]), (300, &b"de"[..])]
    );

    let overflow: Segments = vec![(0, usize::MAX), (0, 1)];
    assert_eq!(
        total_len(&overflow).unwrap_err().raw_os_error(),
        Some(libc::EINVAL)
    );

    let huge: Segments = vec![(0, isize::MAX as usize)];
    assert_eq!(total_len(&huge).unwrap(), max_rw_count());

    let chunks: [&[u8]; 3] = [b"ab", b"", b"cdef"];
    assert_eq!(
        scatter_chunks(&segments, &chunks).collect_vec(),
        vec![(100, &b"ab"[..]), (102, &b"c"[..]), (300, &b"def"[..])]
    );
}

/// A transfer stops at the first byte that the memory doesn't take, and tells how many it
/// moved, which is what the reads and writes of remote files return.
#[test]
fn transfers_stop_at_unmapped_memory() {
    let page = rustix::param::page_size();
    let area = unsafe {
        mmap_anonymous(
            None,
            NonZeroUsize::new(2 * page).unwrap(),
            ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
            MapFlags::MAP_PRIVATE,
        )
    }
    .unwrap();
    // The second page is unmapped.
    unsafe { munmap(area.byte_add(page), page) }.unwrap();
    let base = area.as_ptr() as u64;
    let hole = base + page as u64;
    let memory = Memory::new(gettid().as_raw());

    let data = [7u8; 10];
    assert_eq!(
        memory.write_parts([(base, &data[..4]), (base + 100, &data[4..])]),
        10
    );
    assert_eq!(memory.write_parts([(hole - 3, &data[..])]), 3);
    assert_eq!(
        memory.write_parts([(base, &data[..2]), (hole, &data[..])]),
        2
    );
    assert_eq!(memory.write_parts([(hole, &data[..])]), 0);

    // More parts than one syscall takes, the last of which reach the hole.
    let parts = (0..100).map(|index| (hole - 90 + index, &data[..1]));
    assert_eq!(memory.write_parts(parts), 90);

    assert_eq!(
        memory
            .read_segments(&[(base + 100, 6), (hole - 2, 5)])
            .unwrap(),
        [7; 8]
    );
    assert_eq!(
        memory
            .read_segments(&[(hole, 1)])
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EFAULT)
    );

    unsafe { munmap(area, page) }.unwrap();
}
