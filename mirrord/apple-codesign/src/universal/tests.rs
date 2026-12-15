// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use crate::{
    macho::{MachFile, MachOBinary},
    macho_builder::TestMachOBuilder,
};

#[test]
fn roundtrips_universal_binary() {
    let arm64 = TestMachOBuilder::arm64_executable().build();
    let x86_64 = TestMachOBuilder::x86_64_executable().build();
    let arm64_bin = MachOBinary::parse(&arm64).unwrap();
    let x86_64_bin = MachOBinary::parse(&x86_64).unwrap();

    let universal = write_universal_macho_slices(&[
        (arm64_bin.cputype, arm64_bin.cpusubtype, arm64.as_slice()),
        (x86_64_bin.cputype, x86_64_bin.cpusubtype, x86_64.as_slice()),
    ])
    .unwrap();

    let parsed = MachFile::parse(&universal).unwrap();
    assert!(parsed.is_fat());
    let slices: Vec<_> = parsed.into_iter().collect();
    assert_eq!(slices.len(), 2);
    assert_eq!(slices[0].data, arm64.as_slice());
    assert_eq!(slices[1].data, x86_64.as_slice());
}

#[test]
fn plan_layout_falls_back_to_fat64_when_slice_end_crosses_4gib() {
    // Place the slice start at the last 16 KiB-aligned offset below 4 GiB so the start fits in
    // `u32`, while a slice longer than `ALIGN_BYTES` pushes the end past `u32::MAX` and triggers
    // `FAT_MAGIC_64` selection.
    let last_aligned_u32 = (1u64 << 32) - ALIGN_BYTES;
    let slice = vec![0u8; (ALIGN_BYTES as usize) + 1];
    let slices = [(macho::CPU_TYPE_ARM64, 0, slice.as_slice())];

    let (records32, total_size32) = plan_layout(&slices, last_aligned_u32).unwrap();
    assert!(u32::try_from(records32[0].offset).is_ok());
    assert!(u32::try_from(total_size32).is_err());

    let (is_fat64, records, total_size) =
        select_layout(&slices, last_aligned_u32, last_aligned_u32).unwrap();
    assert!(is_fat64);
    assert_eq!(records[0].offset, last_aligned_u32);
    assert_eq!(total_size, last_aligned_u32 + slice.len() as u64);
}
