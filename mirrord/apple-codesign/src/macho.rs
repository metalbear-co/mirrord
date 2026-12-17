// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Mach-O thin and universal binary parsing for code signature inspection and ad-hoc signing.

use std::mem::size_of;

use object::{
    Endianness, FileKind, ReadRef, macho,
    read::macho::{
        FatArch, LoadCommandVariant, MachHeader, MachOFatFile32, MachOFatFile64, Section, Segment,
    },
};

use crate::{
    embedded_signature::EmbeddedSignature,
    error::{AppleCodesignError, Result},
};

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests;

const SECT_INFO_PLIST: &[u8] = b"__info_plist";

/// Size of `macho::LinkeditDataCommand` (`cmd`, `cmdsize`, `dataoff`, `datasize`).
pub(crate) const SIZEOF_LINKEDIT_DATA_COMMAND: usize =
    size_of::<macho::LinkeditDataCommand<Endianness>>();

/// Encodes `(major, minor, patch)` into Mach-O's nibble-packed `xxxx.yy.zz` u32 format.
///
/// Numeric ordering of packed `u32` values matches `(major, minor, patch)` ordering.
pub(crate) const fn pack_version(major: u16, minor: u8, patch: u8) -> u32 {
    ((major as u32) << 16) | ((minor as u32) << 8) | (patch as u32)
}

/// Platform and SDK targeting metadata extracted from `LC_BUILD_VERSION` or `LC_VERSION_MIN_*`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MachoTarget {
    /// `object::macho::PLATFORM_*` constant.
    pub(crate) platform: u32,
    /// Minimum OS version in Mach-O `xxxx.yy.zz` packed format.
    pub(crate) minimum_os_version: u32,
    /// SDK version in Mach-O `xxxx.yy.zz` packed format.
    pub(crate) sdk_version: u32,
}

impl MachoTarget {
    /// Whether the target OS supports SHA-256-only code directories (without a SHA-1 fallback).
    pub(crate) fn supports_sha256_only(self) -> bool {
        match self.platform {
            // macOS 10.11.4 introduced SHA-256 code directory support.
            macho::PLATFORM_MACOS => self.minimum_os_version >= pack_version(10, 11, 4),
            macho::PLATFORM_IOS | macho::PLATFORM_TVOS => {
                self.minimum_os_version >= pack_version(11, 0, 0)
            }
            // WatchOS and Unknown(0) always emit SHA-1 alongside SHA-256.
            macho::PLATFORM_WATCHOS | 0 => false,
            _ => true,
        }
    }
}

/// Parsed view of a Mach-O file (either a single thin binary or a universal/fat container).
pub struct MachFile<'a> {
    is_fat: bool,
    machos: Vec<MachOBinary<'a>>,
}

impl<'a> MachFile<'a> {
    /// Parses a thin (32/64-bit) or universal/fat (32/64-bit) Mach-O binary.
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        match FileKind::parse(data)? {
            FileKind::MachO32 => Ok(Self {
                is_fat: false,
                machos: vec![MachOBinary::parse_32(data)?],
            }),
            FileKind::MachO64 => Ok(Self {
                is_fat: false,
                machos: vec![MachOBinary::parse_64(data)?],
            }),
            FileKind::MachOFat32 => {
                let fat = MachOFatFile32::parse(data)?;
                Self::parse_fat_arches(data, fat.arches())
            }
            FileKind::MachOFat64 => {
                let fat = MachOFatFile64::parse(data)?;
                Self::parse_fat_arches(data, fat.arches())
            }
            _ => Err(AppleCodesignError::InvalidBinary("not a Mach-O image")),
        }
    }

    fn parse_fat_arches<F: FatArch>(data: &'a [u8], arches: &[F]) -> Result<Self> {
        let mut machos = Vec::with_capacity(arches.len());
        for arch in arches {
            let slice = arch.data(data)?;
            match FileKind::parse(slice)? {
                FileKind::MachO32 => machos.push(MachOBinary::parse_32(slice)?),
                FileKind::MachO64 => machos.push(MachOBinary::parse_64(slice)?),
                // Static archive members can coexist in fat containers; skip them.
                FileKind::Archive => continue,
                _ => {
                    return Err(AppleCodesignError::InvalidBinary(
                        "universal binary member is not a Mach-O image",
                    ));
                }
            }
        }

        if machos.is_empty() {
            return Err(AppleCodesignError::InvalidBinary(
                "universal binary contains no Mach-O slices",
            ));
        }

        Ok(Self {
            is_fat: true,
            machos,
        })
    }

    /// Whether the input file was a universal/fat container.
    pub(crate) fn is_fat(&self) -> bool {
        self.is_fat
    }

    /// Returns the parsed Mach-O slices contained in this file.
    pub fn machos(&self) -> &[MachOBinary<'a>] {
        &self.machos
    }
}

impl<'a> IntoIterator for MachFile<'a> {
    type Item = MachOBinary<'a>;
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.machos.into_iter()
    }
}

/// A parsed single-architecture Mach-O binary.
pub struct MachOBinary<'a> {
    /// Raw bytes of this Mach-O slice.
    pub(crate) data: &'a [u8],
    pub(crate) is_64: bool,
    pub(crate) endian: Endianness,
    pub(crate) cputype: u32,
    pub(crate) cpusubtype: u32,
    pub(crate) filetype: u32,
    pub(crate) header_size: usize,
    pub(crate) load_commands_end: usize,
    pub(crate) segments: Vec<SegmentInfo<'a>>,
    pub(crate) min_section_file_offset: Option<usize>,
    pub(crate) embedded_info_plist: Option<&'a [u8]>,
    pub(crate) code_signature_cmd: Option<CodeSignatureCommand>,
    pub(crate) max_non_sig_linkedit_end: u64,
    pub(crate) target: Option<MachoTarget>,
}

impl<'a> MachOBinary<'a> {
    /// Parses a single-architecture (non-fat) Mach-O binary from raw bytes.
    #[cfg(test)]
    pub(crate) fn parse(data: &'a [u8]) -> Result<Self> {
        match FileKind::parse(data)? {
            FileKind::MachO32 => Self::parse_32(data),
            FileKind::MachO64 => Self::parse_64(data),
            _ => Err(AppleCodesignError::InvalidBinary(
                "not a single-architecture Mach-O image",
            )),
        }
    }

    /// Parses the embedded code signature (`LC_CODE_SIGNATURE`), returning `Ok(None)` if unsigned.
    pub fn code_signature(&self) -> Result<Option<EmbeddedSignature<'a>>> {
        let Some(cmd) = self.code_signature_cmd else {
            return Ok(None);
        };

        let linkedit = self
            .linkedit_segment()
            .ok_or(AppleCodesignError::MissingLinkedit)?;

        let rel_start = u64::from(cmd.dataoff).checked_sub(linkedit.fileoff).ok_or(
            AppleCodesignError::MalformedSignature("LC_CODE_SIGNATURE starts before __LINKEDIT"),
        )?;
        let sig_bytes = linkedit
            .data
            .read_bytes_at(rel_start, u64::from(cmd.datasize))
            .map_err(|()| {
                AppleCodesignError::MalformedSignature(
                    "LC_CODE_SIGNATURE extends past __LINKEDIT bounds",
                )
            })?;

        Ok(Some(EmbeddedSignature::from_bytes(sig_bytes)?))
    }

    /// Whether this Mach-O image is a main executable (`MH_EXECUTE`).
    pub(crate) fn is_executable(&self) -> bool {
        self.filetype == macho::MH_EXECUTE
    }

    /// Returns `(execSegBase, execSegLimit)` for the `__TEXT` segment (`fileoff`, `filesize`).
    pub(crate) fn executable_segment_boundary(&self) -> Result<(u64, u64)> {
        let text = self
            .segments
            .iter()
            .find(|seg| seg.name == macho::SEG_TEXT.as_bytes())
            .ok_or(AppleCodesignError::MissingText)?;
        Ok((text.fileoff, text.filesize))
    }

    /// Returns the embedded `__TEXT,__info_plist` section bytes, if present.
    pub(crate) fn embedded_info_plist(&self) -> Option<&'a [u8]> {
        self.embedded_info_plist
    }

    /// Returns the Mach-O platform and SDK targeting info, if present.
    pub(crate) fn find_targeting(&self) -> Option<MachoTarget> {
        self.target
    }

    /// Validates that this Mach-O binary can be safely rewritten with an ad-hoc code signature and
    /// computes the sorted segment layout and pre-signature `__LINKEDIT` slice once.
    pub(crate) fn prepare_signing_layout(&self) -> Result<SigningLayout<'_, 'a>> {
        let sorted_segments = self.non_empty_segments_by_file_offset();
        let Some((&linkedit, earlier)) = sorted_segments.split_last() else {
            return Err(AppleCodesignError::MissingLinkedit);
        };
        if linkedit.name != macho::SEG_LINKEDIT.as_bytes() {
            return Err(AppleCodesignError::LinkeditNotLast);
        }

        // Ensure no earlier segment overlaps `__LINKEDIT`.
        for seg in earlier {
            let end = seg
                .fileoff
                .checked_add(seg.filesize)
                .ok_or(AppleCodesignError::InvalidBinary("segment end overflows"))?;
            if end > linkedit.fileoff {
                return Err(AppleCodesignError::LinkeditNotLast);
            }
        }

        let linkedit_end = linkedit.fileoff.checked_add(linkedit.filesize).ok_or(
            AppleCodesignError::InvalidBinary("__LINKEDIT end overflows"),
        )?;

        let (raw_code_limit, linkedit_prefix) = if let Some(cmd) = self.code_signature_cmd {
            let sig_start = u64::from(cmd.dataoff);
            let sig_end = sig_start.checked_add(u64::from(cmd.datasize)).ok_or(
                AppleCodesignError::MalformedSignature("LC_CODE_SIGNATURE end overflows"),
            )?;

            if sig_start < linkedit.fileoff || sig_end > linkedit_end {
                return Err(AppleCodesignError::MalformedSignature(
                    "LC_CODE_SIGNATURE lies outside __LINKEDIT",
                ));
            }
            if self.max_non_sig_linkedit_end > sig_start {
                return Err(AppleCodesignError::DataAfterSignature);
            }
            if sig_end < linkedit_end {
                let trailing_rel = sig_end - linkedit.fileoff;
                let trailing_len = linkedit_end - sig_end;
                let trailing = linkedit
                    .data
                    .read_bytes_at(trailing_rel, trailing_len)
                    .map_err(|()| {
                        AppleCodesignError::MalformedSignature(
                            "trailing __LINKEDIT slice out of bounds",
                        )
                    })?;
                if trailing.iter().any(|&b| b != 0) {
                    return Err(AppleCodesignError::DataAfterSignature);
                }
            }

            let prefix_len = sig_start - linkedit.fileoff;
            let prefix = linkedit.data.read_bytes_at(0, prefix_len).map_err(|()| {
                AppleCodesignError::MalformedSignature(
                    "LC_CODE_SIGNATURE offset exceeds __LINKEDIT length",
                )
            })?;
            (sig_start, prefix)
        } else {
            let min_section =
                self.min_section_file_offset
                    .ok_or(AppleCodesignError::InvalidBinary(
                        "no sections with file offsets",
                    ))?;
            let available = min_section.saturating_sub(self.load_commands_end);
            if available < SIZEOF_LINKEDIT_DATA_COMMAND {
                return Err(AppleCodesignError::LoadCommandNoRoom);
            }
            (linkedit_end, linkedit.data)
        };

        let signature_file_offset =
            raw_code_limit.checked_next_multiple_of(16).ok_or_else(|| {
                AppleCodesignError::MachOWrite("signature offset overflows".to_owned())
            })?;
        let signature_padding_len = (signature_file_offset - raw_code_limit) as usize;

        Ok(SigningLayout {
            sorted_segments,
            linkedit_prefix,
            signature_file_offset,
            signature_padding_len,
        })
    }

    fn parse_32(data: &'a [u8]) -> Result<Self> {
        let header = macho::MachHeader32::<Endianness>::parse(data, 0)?;
        Self::parse_with_header(data, header)
    }

    fn parse_64(data: &'a [u8]) -> Result<Self> {
        let header = macho::MachHeader64::<Endianness>::parse(data, 0)?;
        Self::parse_with_header(data, header)
    }

    fn parse_with_header<H: MachHeader<Endian = Endianness>>(
        data: &'a [u8],
        header: &H,
    ) -> Result<Self> {
        let is_64 = header.is_type_64();
        let endian = header.endian()?;
        let header_size = size_of::<H>();
        let mut load_commands = header.load_commands(endian, data, 0)?;

        let mut segments = Vec::new();
        let mut min_section_file_offset: Option<usize> = None;
        let mut embedded_info_plist = None;
        let mut code_signature_cmd = None;
        let mut max_non_sig_linkedit_end = 0u64;
        let mut build_version_target = None;
        let mut version_min_target = None;
        let mut total_cmd_bytes = 0usize;

        while let Some(lc) = load_commands.next()? {
            total_cmd_bytes = total_cmd_bytes.checked_add(lc.cmdsize() as usize).ok_or(
                AppleCodesignError::InvalidBinary("load command sizes overflow"),
            )?;

            if let Some((seg, section_data)) = H::Segment::from_command(lc)? {
                Self::collect_segment(
                    data,
                    endian,
                    seg,
                    section_data,
                    &mut segments,
                    &mut min_section_file_offset,
                    &mut embedded_info_plist,
                )?;
                continue;
            }

            match lc.variant()? {
                LoadCommandVariant::LinkeditData(cmd) => {
                    let dataoff = cmd.dataoff.get(endian);
                    let datasize = cmd.datasize.get(endian);
                    if lc.cmd() == macho::LC_CODE_SIGNATURE {
                        code_signature_cmd = Some(CodeSignatureCommand { dataoff, datasize });
                    } else {
                        record_table_end(&mut max_non_sig_linkedit_end, dataoff, datasize, 1);
                    }
                }
                LoadCommandVariant::Symtab(cmd) => {
                    record_table_end(
                        &mut max_non_sig_linkedit_end,
                        cmd.symoff.get(endian),
                        cmd.nsyms.get(endian),
                        size_of::<H::Nlist>() as u64,
                    );
                    record_table_end(
                        &mut max_non_sig_linkedit_end,
                        cmd.stroff.get(endian),
                        cmd.strsize.get(endian),
                        1,
                    );
                }
                LoadCommandVariant::Dysymtab(cmd) => {
                    let modtab_size = if is_64 {
                        size_of::<macho::DylibModule64<Endianness>>() as u64
                    } else {
                        size_of::<macho::DylibModule32<Endianness>>() as u64
                    };
                    for (off, count, entry_size) in [
                        (
                            cmd.tocoff.get(endian),
                            cmd.ntoc.get(endian),
                            size_of::<macho::DylibTableOfContents<Endianness>>() as u64,
                        ),
                        (
                            cmd.modtaboff.get(endian),
                            cmd.nmodtab.get(endian),
                            modtab_size,
                        ),
                        (
                            cmd.extrefsymoff.get(endian),
                            cmd.nextrefsyms.get(endian),
                            size_of::<macho::DylibReference<Endianness>>() as u64,
                        ),
                        (
                            cmd.indirectsymoff.get(endian),
                            cmd.nindirectsyms.get(endian),
                            4,
                        ),
                        (
                            cmd.extreloff.get(endian),
                            cmd.nextrel.get(endian),
                            size_of::<macho::Relocation<Endianness>>() as u64,
                        ),
                        (
                            cmd.locreloff.get(endian),
                            cmd.nlocrel.get(endian),
                            size_of::<macho::Relocation<Endianness>>() as u64,
                        ),
                    ] {
                        record_table_end(&mut max_non_sig_linkedit_end, off, count, entry_size);
                    }
                }
                LoadCommandVariant::TwolevelHints(cmd) => {
                    record_table_end(
                        &mut max_non_sig_linkedit_end,
                        cmd.offset.get(endian),
                        cmd.nhints.get(endian),
                        size_of::<macho::TwolevelHint<Endianness>>() as u64,
                    );
                }
                LoadCommandVariant::DyldInfo(cmd) => {
                    for (off, sz) in [
                        (cmd.rebase_off.get(endian), cmd.rebase_size.get(endian)),
                        (cmd.bind_off.get(endian), cmd.bind_size.get(endian)),
                        (
                            cmd.weak_bind_off.get(endian),
                            cmd.weak_bind_size.get(endian),
                        ),
                        (
                            cmd.lazy_bind_off.get(endian),
                            cmd.lazy_bind_size.get(endian),
                        ),
                        (cmd.export_off.get(endian), cmd.export_size.get(endian)),
                    ] {
                        record_table_end(&mut max_non_sig_linkedit_end, off, sz, 1);
                    }
                }
                LoadCommandVariant::BuildVersion(cmd) if build_version_target.is_none() => {
                    build_version_target = Some(MachoTarget {
                        platform: cmd.platform.get(endian),
                        minimum_os_version: cmd.minos.get(endian),
                        sdk_version: cmd.sdk.get(endian),
                    });
                }
                LoadCommandVariant::VersionMin(cmd) if version_min_target.is_none() => {
                    let platform = match lc.cmd() {
                        macho::LC_VERSION_MIN_MACOSX => macho::PLATFORM_MACOS,
                        macho::LC_VERSION_MIN_IPHONEOS => macho::PLATFORM_IOS,
                        macho::LC_VERSION_MIN_TVOS => macho::PLATFORM_TVOS,
                        macho::LC_VERSION_MIN_WATCHOS => macho::PLATFORM_WATCHOS,
                        other => other,
                    };
                    version_min_target = Some(MachoTarget {
                        platform,
                        minimum_os_version: cmd.version.get(endian),
                        sdk_version: cmd.sdk.get(endian),
                    });
                }
                _ => {}
            }
        }

        let load_commands_end =
            header_size
                .checked_add(total_cmd_bytes)
                .ok_or(AppleCodesignError::InvalidBinary(
                    "load commands end offset overflows",
                ))?;

        Ok(Self {
            data,
            is_64,
            endian,
            cputype: header.cputype(endian),
            cpusubtype: header.cpusubtype(endian),
            filetype: header.filetype(endian),
            header_size,
            load_commands_end,
            segments,
            min_section_file_offset,
            embedded_info_plist,
            code_signature_cmd,
            max_non_sig_linkedit_end,
            target: build_version_target.or(version_min_target),
        })
    }

    fn collect_segment<S: Segment<Endian = Endianness>>(
        data: &'a [u8],
        endian: Endianness,
        seg: &'a S,
        section_data: &'a [u8],
        segments: &mut Vec<SegmentInfo<'a>>,
        min_section_file_offset: &mut Option<usize>,
        embedded_info_plist: &mut Option<&'a [u8]>,
    ) -> Result<()> {
        let name = seg.name();
        let (fileoff, filesize) = seg.file_range(endian);
        // Validate bounds explicitly even when `filesize == 0`, since `Segment::data` returns
        // `Ok(&[])` without checking `fileoff <= data.len()` for zero-sized segments.
        if fileoff
            .checked_add(filesize)
            .is_none_or(|end| end > data.len() as u64)
        {
            return Err(AppleCodesignError::InvalidBinary(
                "segment range out of bounds",
            ));
        }
        let seg_data = seg
            .data(endian, data)
            .map_err(|()| AppleCodesignError::InvalidBinary("segment range out of bounds"))?;

        for section in seg.sections(endian, section_data)? {
            // `file_range` returns `None` for zerofill sections (e.g. `S_ZEROFILL`), avoiding
            // false offset-0 collisions with header padding.
            if let Some((sect_off, _)) = section.file_range(endian)
                && sect_off > 0
                && let Ok(off_usize) = usize::try_from(sect_off)
            {
                *min_section_file_offset =
                    Some(min_section_file_offset.map_or(off_usize, |cur| cur.min(off_usize)));
            }

            if name == macho::SEG_TEXT.as_bytes()
                && section.name() == SECT_INFO_PLIST
                && embedded_info_plist.is_none()
                && section.file_range(endian).is_some()
            {
                let plist_bytes = section.data(endian, data).map_err(|()| {
                    AppleCodesignError::InvalidBinary("__info_plist section out of bounds")
                })?;
                *embedded_info_plist = Some(plist_bytes);
            }
        }

        segments.push(SegmentInfo {
            name,
            fileoff,
            filesize,
            data: seg_data,
        });

        Ok(())
    }

    fn linkedit_segment(&self) -> Option<&SegmentInfo<'a>> {
        self.segments
            .iter()
            .find(|seg| seg.name == macho::SEG_LINKEDIT.as_bytes())
    }

    /// Returns segments ordered by file offset, skipping zero-filesize segments other than
    /// `__LINKEDIT` (such as `__PAGEZERO`).
    fn non_empty_segments_by_file_offset(&self) -> Vec<&SegmentInfo<'a>> {
        let mut segs: Vec<&SegmentInfo<'a>> = self
            .segments
            .iter()
            .filter(|seg| seg.filesize > 0 || seg.name == macho::SEG_LINKEDIT.as_bytes())
            .collect();
        segs.sort_unstable_by_key(|seg| (seg.fileoff, seg.filesize));
        segs
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SegmentInfo<'a> {
    pub(crate) name: &'a [u8],
    pub(crate) fileoff: u64,
    pub(crate) filesize: u64,
    pub(crate) data: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CodeSignatureCommand {
    pub(crate) dataoff: u32,
    pub(crate) datasize: u32,
}

/// Validated layout derived once per Mach-O slice before rewriting it with a new signature.
pub(crate) struct SigningLayout<'s, 'a> {
    pub(crate) sorted_segments: Vec<&'s SegmentInfo<'a>>,
    pub(crate) linkedit_prefix: &'a [u8],
    pub(crate) signature_file_offset: u64,
    pub(crate) signature_padding_len: usize,
}

fn record_table_end(max_end: &mut u64, offset: u32, count: u32, entry_size: u64) {
    if count > 0
        && let Some(end) = u64::from(count)
            .checked_mul(entry_size)
            .and_then(|sz| u64::from(offset).checked_add(sz))
    {
        *max_end = (*max_end).max(end);
    }
}
