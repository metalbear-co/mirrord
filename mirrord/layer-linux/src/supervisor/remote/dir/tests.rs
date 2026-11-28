use super::*;

fn entry(name: &str, inode: u64, file_type: u8) -> DirEntryInternal {
    DirEntryInternal {
        inode,
        position: 0,
        name: name.into(),
        file_type,
    }
}

/// The test decodes the records as glibc does.
#[test]
fn dirents_decode_as_in_glibc() {
    let mut out = Vec::new();
    encode_dirent(&mut out, &entry("a", 5, libc::DT_REG), 1, false);
    encode_dirent(&mut out, &entry("hello.txt", 6, libc::DT_DIR), 2, false);
    encode_dirent(&mut out, &entry("0123456789abc", 7, libc::DT_LNK), 3, false);
    // 19 + 1 + 1 -> 24, 19 + 9 + 1 -> 32, 19 + 13 + 1 = 33 -> 40
    assert_eq!(out.len(), 24 + 32 + 40);
    let mut offset = 0;
    let mut seen = Vec::new();
    while offset < out.len() {
        let record = &out[offset..];
        let ino = u64::from_ne_bytes(record[0..8].try_into().unwrap());
        let off = i64::from_ne_bytes(record[8..16].try_into().unwrap());
        let reclen = u16::from_ne_bytes(record[16..18].try_into().unwrap()) as usize;
        let ty = record[18];
        let name = &record[19..reclen];
        let name = &name[..name.iter().position(|&b| b == 0).unwrap()];
        seen.push((ino, off, ty, String::from_utf8(name.to_vec()).unwrap()));
        assert_eq!(reclen % 8, 0);
        offset += reclen;
    }
    assert_eq!(
        seen,
        [
            (5, 1, libc::DT_REG, "a".to_owned()),
            (6, 2, libc::DT_DIR, "hello.txt".to_owned()),
            (7, 3, libc::DT_LNK, "0123456789abc".to_owned()),
        ]
    );
}

/// A `linux_dirent` has `d_type` in its last byte, and the name right after `d_reclen`.
#[test]
fn old_dirents_hold_the_type_in_the_last_byte() {
    let mut out = Vec::new();
    encode_dirent(&mut out, &entry("abcdef", 9, libc::DT_REG), 4, true);
    assert_eq!(out.len(), 32);
    assert_eq!(u64::from_ne_bytes(out[0..8].try_into().unwrap()), 9);
    assert_eq!(u64::from_ne_bytes(out[8..16].try_into().unwrap()), 4);
    assert_eq!(u16::from_ne_bytes(out[16..18].try_into().unwrap()), 32);
    assert_eq!(&out[18..25], b"abcdef\0");
    assert_eq!(out[31], libc::DT_REG);
    // The reclen matches the kernel's `ALIGN(offsetof(d_name) + namlen + 2, 8)`.
    for len in 0..40 {
        assert_eq!(dirent_reclen(len), (18 + len + 2).next_multiple_of(8));
    }
}
