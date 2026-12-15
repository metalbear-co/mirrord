// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Universal (fat) Mach-O binary assembly.

use std::mem::size_of;

use object::{BigEndian, U32, U64, bytes_of, macho};

use crate::error::{AppleCodesignError, Result};

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests;

/// Page alignment shift for slices in a universal binary (`2^14 = 16 KiB`, valid for both
/// arm64's 16 KiB pages and x86_64's 4 KiB pages).
const ALIGN_SHIFT: u32 = 14;
const ALIGN_BYTES: u64 = 1u64 << ALIGN_SHIFT;

/// Assembles pre-parsed `(cputype, cpusubtype, slice_bytes)` Mach-O slices into a universal
/// binary, using `FAT_MAGIC` when the entire image fits in 32-bit offsets and falling back to
/// `FAT_MAGIC_64` for images exceeding 4 GiB.
pub(crate) fn write_universal_macho_slices<T: AsRef<[u8]>>(
    slices: &[(u32, u32, T)],
) -> Result<Vec<u8>> {
    if slices.is_empty() {
        return Err(AppleCodesignError::InvalidBinary(
            "cannot build universal Mach-O with zero slices",
        ));
    }

    let nfat_arch = u32::try_from(slices.len())
        .map_err(|_| AppleCodesignError::UniversalOverflow("too many slices for fat header"))?;

    let fat32_header_end =
        (size_of::<macho::FatHeader>() + slices.len() * size_of::<macho::FatArch32>()) as u64;
    let fat64_header_end =
        (size_of::<macho::FatHeader>() + slices.len() * size_of::<macho::FatArch64>()) as u64;

    let (is_fat64, records, total_size) =
        select_layout(slices, fat32_header_end, fat64_header_end)?;

    let total_usize = usize::try_from(total_size)
        .map_err(|_| AppleCodesignError::UniversalOverflow("total size exceeds usize"))?;
    let mut out = Vec::with_capacity(total_usize);

    let header = macho::FatHeader {
        magic: U32::new(
            BigEndian,
            if is_fat64 {
                macho::FAT_MAGIC_64
            } else {
                macho::FAT_MAGIC
            },
        ),
        nfat_arch: U32::new(BigEndian, nfat_arch),
    };
    out.extend_from_slice(bytes_of(&header));

    for record in &records {
        if is_fat64 {
            let arch = macho::FatArch64 {
                cputype: U32::new(BigEndian, record.cputype),
                cpusubtype: U32::new(BigEndian, record.cpusubtype),
                offset: U64::new(BigEndian, record.offset),
                size: U64::new(BigEndian, record.size),
                align: U32::new(BigEndian, ALIGN_SHIFT),
                reserved: U32::new(BigEndian, 0),
            };
            out.extend_from_slice(bytes_of(&arch));
        } else {
            let arch = macho::FatArch32 {
                cputype: U32::new(BigEndian, record.cputype),
                cpusubtype: U32::new(BigEndian, record.cpusubtype),
                offset: U32::new(BigEndian, record.offset as u32),
                size: U32::new(BigEndian, record.size as u32),
                align: U32::new(BigEndian, ALIGN_SHIFT),
            };
            out.extend_from_slice(bytes_of(&arch));
        }
    }

    for record in records {
        out.resize(out.len() + record.pad, 0);
        out.extend_from_slice(record.data);
    }

    debug_assert_eq!(out.len(), total_usize);
    Ok(out)
}

struct SliceRecord<'a> {
    cputype: u32,
    cpusubtype: u32,
    offset: u64,
    size: u64,
    pad: usize,
    data: &'a [u8],
}

fn select_layout<'a, T: AsRef<[u8]>>(
    slices: &'a [(u32, u32, T)],
    fat32_header_end: u64,
    fat64_header_end: u64,
) -> Result<(bool, Vec<SliceRecord<'a>>, u64)> {
    // Because slice offsets increase monotonically, checking `total_size` against `u32::MAX`
    // guarantees every slice offset, size, and end offset fits in 32 bits.
    let (records, total_size) = plan_layout(slices, fat32_header_end)?;
    if u32::try_from(total_size).is_ok() {
        Ok((false, records, total_size))
    } else {
        let (records, total_size) = plan_layout(slices, fat64_header_end)?;
        Ok((true, records, total_size))
    }
}

fn plan_layout<'a, T: AsRef<[u8]>>(
    slices: &'a [(u32, u32, T)],
    header_end: u64,
) -> Result<(Vec<SliceRecord<'a>>, u64)> {
    let mut offset = header_end;
    let mut records = Vec::with_capacity(slices.len());

    for (cputype, cpusubtype, data) in slices {
        let data = data.as_ref();
        let aligned = offset
            .checked_next_multiple_of(ALIGN_BYTES)
            .ok_or(AppleCodesignError::UniversalOverflow("alignment overflow"))?;
        let pad = usize::try_from(aligned - offset)
            .map_err(|_| AppleCodesignError::UniversalOverflow("slice padding overflow"))?;
        let size = data.len() as u64;
        let end = aligned
            .checked_add(size)
            .ok_or(AppleCodesignError::UniversalOverflow(
                "slice offset overflow",
            ))?;

        records.push(SliceRecord {
            cputype: *cputype,
            cpusubtype: *cpusubtype,
            offset: aligned,
            size,
            pad,
            data,
        });
        offset = end;
    }

    Ok((records, offset))
}
