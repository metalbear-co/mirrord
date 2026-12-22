// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use crate::macho_builder::TestMachOBuilder;

#[test]
fn rejects_non_macho_input() {
    assert!(matches!(
        MachFile::parse(b"#!/bin/sh\necho hi\n"),
        Err(AppleCodesignError::Object(_) | AppleCodesignError::InvalidBinary(_))
    ));
}

#[test]
fn prepare_signing_layout_ignores_leading_zerofill_section() {
    // Leading `S_ZEROFILL` sections have file offset 0 and must not be treated as colliding with
    // header load commands.
    let data = TestMachOBuilder::arm64_executable()
        .leading_zerofill_section()
        .build();
    let macho = MachOBinary::parse(&data).unwrap();
    macho.prepare_signing_layout().unwrap();
}

#[test]
fn prepare_signing_layout_rejects_header_without_room() {
    let data = TestMachOBuilder::arm64_executable()
        .tight_load_commands()
        .build();
    let macho = MachOBinary::parse(&data).unwrap();
    assert!(matches!(
        macho.prepare_signing_layout(),
        Err(AppleCodesignError::LoadCommandNoRoom)
    ));
}

#[test]
fn exec_seg_boundary_uses_filesize_even_with_nonzero_fileoff() {
    // `execSegLimit` is `__TEXT.filesize`, not `fileoff + filesize`.
    let data = TestMachOBuilder::arm64_executable()
        .text_fileoff(0x200)
        .build();
    let macho = MachOBinary::parse(&data).unwrap();
    let (base, limit) = macho.executable_segment_boundary().unwrap();
    assert_eq!(base, 0x200);
    assert_eq!(limit, 0x8000 - 0x200);
}

#[test]
fn rejects_zero_filesize_linkedit_with_out_of_bounds_fileoff() {
    let mut data = TestMachOBuilder::arm64_executable().build();
    // Locate the `__LINKEDIT\0` segment command and overwrite its `fileoff` (offset +40) and
    // `filesize` (offset +48) with an out-of-bounds offset and zero length.
    let name_pos = data
        .windows(10)
        .position(|w| w == b"__LINKEDIT")
        .expect("test binary contains __LINKEDIT");
    let cmd_start = name_pos - 8;
    data[cmd_start + 40..cmd_start + 48].copy_from_slice(&0xffff_fff0u64.to_le_bytes());
    data[cmd_start + 48..cmd_start + 56].copy_from_slice(&0u64.to_le_bytes());

    assert!(matches!(
        MachFile::parse(&data),
        Err(AppleCodesignError::InvalidBinary(_))
    ));
}
