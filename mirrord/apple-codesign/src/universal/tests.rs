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
    // A slice starting below u32::MAX whose end exceeds u32::MAX must trigger FAT64 fallback.
    let small = [0u8; 32];
    let near_4gib_header_end = u64::from(u32::MAX) - 15;
    let (_, total_size) = plan_layout(
        &[(macho::CPU_TYPE_ARM64, 0, small.as_slice())],
        near_4gib_header_end,
    )
    .unwrap();
    assert!(u32::try_from(total_size).is_err());
}
