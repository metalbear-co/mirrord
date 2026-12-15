// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Ad-hoc signing of thin and universal Mach-O binaries.

use std::{borrow::Cow, cmp::Ordering, path::Path};

use object::{
    Endianness, Pod, ReadRef, U32, U64, bytes_of, macho,
    read::macho::{LoadCommandIterator, LoadCommandVariant, MachHeader, Segment},
};

use crate::{
    code_directory::{
        CodeDirectoryBlob, CodeDirectoryVersion, CodeSignatureFlags, ExecutableSegmentFlags,
        plist_to_executable_segment_flags,
    },
    digest::DigestType,
    embedded_signature::{
        CodeSigningSlot, EmbeddedSignature, empty_requirement_set_blob, entitlements_der_blob,
        entitlements_xml_blob, superblob_serialized_len, write_superblob,
    },
    error::{AppleCodesignError, Result},
    macho::{MachFile, MachOBinary, SIZEOF_LINKEDIT_DATA_COMMAND, SigningLayout},
    universal::write_universal_macho_slices,
};

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests;

/// Page size used by Apple `codesign` for CodeDirectory page digests (4 KiB on both arm64 and
/// x86_64 macOS binaries).
const CODE_DIRECTORY_PAGE_SIZE: u32 = 4096;

/// Alignment for `__LINKEDIT.vmsize`, matching Apple's `codesign` (16 KiB).
const LINKEDIT_VMSIZE_ALIGNMENT: usize = 16_384;

const DIGESTS_SHA256_ONLY: &[DigestType] = &[DigestType::SHA256];
const DIGESTS_SHA1_AND_SHA256: &[DigestType] = &[DigestType::SHA1, DigestType::SHA256];

/// Settings controlling ad-hoc Mach-O code signing.
#[derive(Clone, Debug, Default)]
pub struct SigningSettings {
    binary_identifier: Option<String>,
    code_signature_flags: Option<CodeSignatureFlags>,
    entitlements: Option<plist::Value>,
}

impl SigningSettings {
    /// Sets the binary identifier embedded in the `CodeDirectory`.
    ///
    /// When unset, signing preserves the existing identifier from the Mach-O signature if present
    /// or derives one from the input file name in [`Self::sign_path`].
    pub fn set_binary_identifier(&mut self, identifier: impl Into<String>) {
        self.binary_identifier = Some(identifier.into());
    }

    /// Replaces the `CodeDirectory` flags with `flags`.
    ///
    /// [`CodeSignatureFlags::ADHOC`] is always added and [`CodeSignatureFlags::LINKER_SIGNED`] is
    /// always stripped. When unset, flags from any existing signature are preserved.
    pub fn set_code_signature_flags(&mut self, flags: CodeSignatureFlags) {
        self.code_signature_flags = Some(flags);
    }

    /// Sets the entitlements from an XML plist string, replacing any existing entitlements on the
    /// binary. When unset, existing XML entitlements on the binary are preserved.
    pub fn set_entitlements_xml(&mut self, xml: impl AsRef<str>) -> Result<()> {
        let value = plist::Value::from_reader_xml(xml.as_ref().as_bytes())?;
        self.entitlements = Some(value);
        Ok(())
    }

    /// Sets the entitlements directly from a parsed [`plist::Value`], replacing any existing
    /// entitlements on the binary. When unset, existing XML entitlements on the binary are
    /// preserved.
    pub fn set_entitlements_plist(&mut self, value: plist::Value) {
        self.entitlements = Some(value);
    }

    /// Ad-hoc signs a thin or universal Mach-O binary in memory and returns the signed bytes.
    ///
    /// Returns [`AppleCodesignError::NoIdentifier`] if no identifier was configured with
    /// [`Self::set_binary_identifier`] and the input Mach-O has no existing `CodeDirectory`.
    pub fn sign_bytes(&self, macho_data: &[u8]) -> Result<Vec<u8>> {
        sign_macho_inner(macho_data, self, None)
    }

    /// Signs a Mach-O binary at `input_path` and writes the result to `output_path`, preserving
    /// file permissions from `input_path`.
    pub fn sign_path(
        &self,
        input_path: impl AsRef<Path>,
        output_path: impl AsRef<Path>,
    ) -> Result<()> {
        let input_path = input_path.as_ref();
        let output_path = output_path.as_ref();

        let input_data = std::fs::read(input_path)?;
        let permissions = std::fs::metadata(input_path)?.permissions();

        let signed = sign_macho_inner(&input_data, self, Some(input_path))?;
        drop(input_data);

        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(output_path, signed)?;
        std::fs::set_permissions(output_path, permissions)?;
        Ok(())
    }

    /// Signs a Mach-O binary in place.
    pub fn sign_path_in_place(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        self.sign_path(path, path)
    }
}

fn sign_macho_inner(
    macho_data: &[u8],
    settings: &SigningSettings,
    fallback_path: Option<&Path>,
) -> Result<Vec<u8>> {
    let mach_file = MachFile::parse(macho_data)?;
    let is_fat = mach_file.is_fat();
    let machos = mach_file.machos();

    // If any slice in a universal binary requires SHA-1 (old OS target or missing target load
    // command), emit SHA-1 + SHA-256 across all slices so universal metadata stays consistent.
    let need_sha1_fallback = machos.iter().any(needs_sha1_and_sha256);

    // Only parse existing signatures when at least one setting falls back to values from the
    // existing binary (identifier, entitlements, flags, or hardened runtime version).
    let needs_existing_signature = settings.binary_identifier.is_none()
        || settings.entitlements.is_none()
        || settings
            .code_signature_flags
            .is_none_or(|flags| flags.contains(CodeSignatureFlags::RUNTIME));

    let mut existing_sigs = Vec::with_capacity(if needs_existing_signature {
        machos.len()
    } else {
        0
    });
    if needs_existing_signature {
        // Pre-parse across all slices so identifier reconciliation sees every slice regardless of
        // order (e.g. an unsigned x86_64 slice followed by a signed arm64 slice).
        for macho in machos {
            let sig = macho.code_signature()?;
            let cd = sig
                .as_ref()
                .map(EmbeddedSignature::code_directory)
                .transpose()?
                .flatten();
            existing_sigs.push((sig, cd));
        }
    }

    let identifier = if let Some(ident) = &settings.binary_identifier {
        ident.clone()
    } else if let Some(ident) = existing_sigs
        .iter()
        .find_map(|(_, cd)| cd.as_ref().map(|c| c.ident.as_ref().to_owned()))
    {
        ident
    } else if let Some(path) = fallback_path {
        path_identifier(path)?
    } else {
        return Err(AppleCodesignError::NoIdentifier);
    };

    let mut signed_slices = Vec::with_capacity(machos.len());
    for (idx, macho) in machos.iter().enumerate() {
        let (existing_sig, existing_cd) = existing_sigs
            .get(idx)
            .map_or((None, None), |(sig, cd)| (sig.as_ref(), cd.as_ref()));
        let resolved = resolve_slice_settings(
            macho,
            settings,
            &identifier,
            existing_sig,
            existing_cd,
            need_sha1_fallback,
        )?;
        signed_slices.push((
            macho.cputype,
            macho.cpusubtype,
            sign_single_macho(macho, &resolved)?,
        ));
    }

    if is_fat || signed_slices.len() > 1 {
        write_universal_macho_slices(&signed_slices)
    } else {
        signed_slices
            .into_iter()
            .next()
            .map(|(_, _, bytes)| bytes)
            .ok_or(AppleCodesignError::InvalidBinary(
                "no Mach-O slices to sign",
            ))
    }
}

struct ResolvedSliceSettings<'a> {
    identifier: &'a str,
    flags: CodeSignatureFlags,
    entitlements: Option<Cow<'a, plist::Value>>,
    runtime_version: Option<u32>,
    digest_types: &'static [DigestType],
    info_plist: Option<&'a [u8]>,
}

fn needs_sha1_and_sha256(macho: &MachOBinary<'_>) -> bool {
    match macho.find_targeting() {
        Some(target) => !target.supports_sha256_only(),
        None => true,
    }
}

fn resolve_slice_settings<'a>(
    macho: &MachOBinary<'a>,
    settings: &'a SigningSettings,
    identifier: &'a str,
    existing_sig: Option<&EmbeddedSignature<'a>>,
    existing_cd: Option<&CodeDirectoryBlob<'a>>,
    need_sha1_fallback: bool,
) -> Result<ResolvedSliceSettings<'a>> {
    let mut flags = settings
        .code_signature_flags
        .or_else(|| existing_cd.map(|cd| cd.flags))
        .unwrap_or_else(CodeSignatureFlags::empty);
    flags |= CodeSignatureFlags::ADHOC;
    flags.remove(CodeSignatureFlags::LINKER_SIGNED);

    let entitlements = if let Some(ent) = &settings.entitlements {
        Some(Cow::Borrowed(ent))
    } else if let Some(sig) = existing_sig
        && let Some(ent_xml) = sig.entitlements()?
    {
        Some(Cow::Owned(plist::Value::from_reader_xml(
            ent_xml.as_bytes(),
        )?))
    } else {
        None
    };

    // Include `runtime` only when `RUNTIME` is set. Ignore `runtime == Some(0)` on existing
    // v0x20500 code directories that had no hardened runtime so the SDK version is derived instead
    // of writing 0.0.0.
    let runtime_version = if flags.contains(CodeSignatureFlags::RUNTIME) {
        existing_cd
            .and_then(|cd| cd.runtime.filter(|&v| v != 0))
            .or_else(|| macho.find_targeting().map(|t| t.sdk_version))
    } else {
        None
    };

    let digest_types = if need_sha1_fallback {
        DIGESTS_SHA1_AND_SHA256
    } else {
        DIGESTS_SHA256_ONLY
    };

    Ok(ResolvedSliceSettings {
        identifier,
        flags,
        entitlements,
        runtime_version,
        digest_types,
        info_plist: macho.embedded_info_plist(),
    })
}

fn sign_single_macho(
    macho: &MachOBinary<'_>,
    resolved: &ResolvedSliceSettings<'_>,
) -> Result<Vec<u8>> {
    let layout = macho.prepare_signing_layout()?;
    let special_blobs = build_special_blobs(resolved, macho.is_executable())?;
    let sig_start = usize::try_from(layout.signature_file_offset)
        .map_err(|_| AppleCodesignError::MachOWrite("signature offset exceeds usize".to_owned()))?;
    let page_count = sig_start.div_ceil(CODE_DIRECTORY_PAGE_SIZE as usize);

    // Construct CodeDirectory metadata + special digests once and compute the exact SuperBlob
    // byte length arithmetically before rewriting `__LINKEDIT` and `LC_CODE_SIGNATURE`.
    let mut code_dirs = Vec::with_capacity(resolved.digest_types.len());
    let mut cd_lengths = Vec::with_capacity(resolved.digest_types.len());
    for (idx, &digest_type) in resolved.digest_types.iter().enumerate() {
        let slot = if idx == 0 {
            CodeSigningSlot::CODE_DIRECTORY
        } else {
            CodeSigningSlot(CodeSigningSlot::ALTERNATE_CODE_DIRECTORY_0.0 + (idx as u32 - 1))
        };
        let cd = build_code_directory_skeleton(
            macho,
            resolved,
            &special_blobs,
            digest_type,
            layout.signature_file_offset,
        )?;
        cd_lengths.push(cd.serialized_blob_len(page_count)?);
        code_dirs.push((slot, cd));
    }

    let signature_len = superblob_serialized_len(&special_blobs, &cd_lengths)?;

    // Rewrite the Mach-O header, load commands, segments, and `__LINKEDIT` prefix up to
    // `sig_start`, with `LC_CODE_SIGNATURE` and `__LINKEDIT` sized for `signature_len`.
    let mut output = write_macho_prefix(macho, &layout, sig_start, signature_len)?;
    if output.len() != sig_start {
        return Err(AppleCodesignError::MachOWrite(format!(
            "rewritten Mach-O prefix length 0x{:x} does not match signature offset 0x{sig_start:x}",
            output.len()
        )));
    }

    // Hash every 4 KiB page of the finalized prefix across all requested algorithms in one pass,
    // then append the final SuperBlob directly onto `output`.
    let page_digest_tables = DigestType::hash_pages(
        &output,
        CODE_DIRECTORY_PAGE_SIZE as usize,
        resolved.digest_types,
    )?;
    for ((_, cd), digests) in code_dirs.iter_mut().zip(page_digest_tables) {
        cd.code_digests = Cow::Owned(digests);
    }

    write_superblob(&special_blobs, &code_dirs, &mut output)?;
    if output.len() != sig_start + signature_len {
        return Err(AppleCodesignError::MachOWrite(format!(
            "SuperBlob length mismatch: expected {signature_len} bytes, wrote {}",
            output.len() - sig_start
        )));
    }

    Ok(output)
}

fn build_special_blobs(
    resolved: &ResolvedSliceSettings<'_>,
    is_executable: bool,
) -> Result<Vec<(CodeSigningSlot, Vec<u8>)>> {
    let mut blobs = vec![(
        CodeSigningSlot::REQUIREMENT_SET,
        empty_requirement_set_blob()?,
    )];

    if let Some(entitlements) = &resolved.entitlements {
        let mut xml_buf = Vec::new();
        entitlements.to_writer_xml(&mut xml_buf)?;
        blobs.push((
            CodeSigningSlot::ENTITLEMENTS,
            entitlements_xml_blob(&xml_buf)?,
        ));

        // Apple's `codesign` emits DER entitlements alongside XML entitlements for main
        // executables (`MH_EXECUTE`).
        if is_executable {
            blobs.push((
                CodeSigningSlot::ENTITLEMENTS_DER,
                entitlements_der_blob(entitlements)?,
            ));
        }
    }

    Ok(blobs)
}

fn build_code_directory_skeleton(
    macho: &MachOBinary<'_>,
    resolved: &ResolvedSliceSettings<'_>,
    special_blobs: &[(CodeSigningSlot, Vec<u8>)],
    digest_type: DigestType,
    signature_file_offset: u64,
) -> Result<CodeDirectoryBlob<'static>> {
    let (code_limit, code_limit_64) = match u32::try_from(signature_file_offset) {
        Ok(limit32) => (limit32, None),
        Err(_) => (0, Some(signature_file_offset)),
    };

    let (exec_seg_base, exec_seg_limit) = macho.executable_segment_boundary()?;
    let exec_seg_flags = if macho.is_executable() {
        let implied = resolved
            .entitlements
            .as_deref()
            .map(plist_to_executable_segment_flags)
            .unwrap_or_else(ExecutableSegmentFlags::empty);
        Some(implied | ExecutableSegmentFlags::MAIN_BINARY)
    } else {
        None
    };

    let version = if resolved.runtime_version.is_some() {
        CodeDirectoryVersion::SupportsRuntime as u32
    } else {
        CodeDirectoryVersion::SupportsExecutableSegment as u32
    };

    let mut cd = CodeDirectoryBlob {
        flags: resolved.flags,
        version,
        code_limit,
        digest_type,
        page_size: CODE_DIRECTORY_PAGE_SIZE,
        code_limit_64,
        exec_seg_base: Some(exec_seg_base),
        exec_seg_limit: Some(exec_seg_limit),
        exec_seg_flags,
        runtime: resolved.runtime_version,
        ident: Cow::Owned(resolved.identifier.to_owned()),
        ..Default::default()
    };

    if let Some(info_plist) = resolved.info_plist {
        cd.set_slot_digest(CodeSigningSlot::INFO, digest_type.digest_data(info_plist)?)?;
    }
    for (slot, blob_bytes) in special_blobs {
        if slot.is_code_directory_specials_expressible() {
            cd.set_slot_digest(*slot, digest_type.digest_data(blob_bytes)?)?;
        }
    }

    Ok(cd)
}

/// Writes the updated Mach-O header, load commands, segments, and pre-signature `__LINKEDIT`
/// bytes into a `Vec<u8>` pre-allocated to hold the complete signed binary.
fn write_macho_prefix(
    macho: &MachOBinary<'_>,
    layout: &SigningLayout<'_, '_>,
    sig_start: usize,
    signature_len: usize,
) -> Result<Vec<u8>> {
    let sig_dataoff_u32 = u32::try_from(layout.signature_file_offset).map_err(|_| {
        AppleCodesignError::MachOWrite("signature file offset exceeds u32".to_owned())
    })?;
    let sig_datasize_u32 = u32::try_from(signature_len)
        .map_err(|_| AppleCodesignError::MachOWrite("signature size exceeds u32".to_owned()))?;

    let new_linkedit_filesize = layout
        .linkedit_prefix
        .len()
        .checked_add(layout.signature_padding_len)
        .and_then(|v| v.checked_add(signature_len))
        .ok_or_else(|| AppleCodesignError::MachOWrite("__LINKEDIT size overflows".to_owned()))?;

    let new_linkedit_vmsize = new_linkedit_filesize
        .checked_next_multiple_of(LINKEDIT_VMSIZE_ALIGNMENT)
        .ok_or_else(|| AppleCodesignError::MachOWrite("__LINKEDIT vmsize overflows".to_owned()))?;

    let mut out = Vec::with_capacity(sig_start.saturating_add(signature_len));

    write_header_and_load_commands(
        macho,
        &mut out,
        sig_dataoff_u32,
        sig_datasize_u32,
        new_linkedit_filesize as u64,
        new_linkedit_vmsize as u64,
    )?;

    let mut wrote_non_empty_segment = false;

    for segment in &layout.sorted_segments {
        let pos = out.len() as u64;
        let overlap = match pos.cmp(&segment.fileoff) {
            Ordering::Less => {
                let gap_len = segment.fileoff - pos;
                let padding = macho.data.read_bytes_at(pos, gap_len).map_err(|()| {
                    AppleCodesignError::MachOWrite(format!(
                        "padding gap 0x{pos:x}..0x{:x} out of bounds",
                        segment.fileoff
                    ))
                })?;
                out.extend_from_slice(padding);
                false
            }
            Ordering::Greater if !wrote_non_empty_segment => true,
            Ordering::Greater => {
                return Err(AppleCodesignError::MachOWrite(format!(
                    "Mach-O segment overlap: cursor at 0x{pos:x} exceeds segment start 0x{:x}",
                    segment.fileoff
                )));
            }
            Ordering::Equal => false,
        };

        if segment.name == macho::SEG_LINKEDIT.as_bytes() {
            out.extend_from_slice(layout.linkedit_prefix);
            out.resize(out.len() + layout.signature_padding_len, 0);
        } else if overlap {
            // The header and load commands written above overlap the start of `__TEXT`, so advance
            // by the segment-relative offset instead of re-emitting those bytes.
            let rel_start = pos - segment.fileoff;
            if rel_start < segment.filesize {
                let remaining = segment
                    .data
                    .read_bytes_at(rel_start, segment.filesize - rel_start)
                    .map_err(|()| {
                        AppleCodesignError::MachOWrite(
                            "segment tail slice out of bounds".to_owned(),
                        )
                    })?;
                out.extend_from_slice(remaining);
            }
        } else {
            out.extend_from_slice(segment.data);
        }

        wrote_non_empty_segment = true;
    }

    Ok(out)
}

trait MachHeaderWrite: MachHeader<Endian = Endianness> + Copy + Pod {
    fn set_cmd_counts(&mut self, endian: Endianness, ncmds: u32, sizeofcmds: u32);
}

impl MachHeaderWrite for macho::MachHeader32<Endianness> {
    fn set_cmd_counts(&mut self, endian: Endianness, ncmds: u32, sizeofcmds: u32) {
        self.ncmds = U32::new(endian, ncmds);
        self.sizeofcmds = U32::new(endian, sizeofcmds);
    }
}

impl MachHeaderWrite for macho::MachHeader64<Endianness> {
    fn set_cmd_counts(&mut self, endian: Endianness, ncmds: u32, sizeofcmds: u32) {
        self.ncmds = U32::new(endian, ncmds);
        self.sizeofcmds = U32::new(endian, sizeofcmds);
    }
}

fn write_header<'a, H: MachHeaderWrite>(
    macho: &MachOBinary<'a>,
    out: &mut Vec<u8>,
) -> Result<LoadCommandIterator<'a, Endianness>> {
    let endian = macho.endian;
    let parsed_header = H::parse(macho.data, 0)?;
    let mut header = *parsed_header;
    if macho.code_signature_cmd.is_none() {
        let new_ncmds = header
            .ncmds(endian)
            .checked_add(1)
            .ok_or_else(|| AppleCodesignError::MachOWrite("ncmds overflow".to_owned()))?;
        let new_sizeofcmds = u32::try_from(
            (macho.load_commands_end - macho.header_size) + SIZEOF_LINKEDIT_DATA_COMMAND,
        )
        .map_err(|_| AppleCodesignError::MachOWrite("sizeofcmds overflow".to_owned()))?;
        header.set_cmd_counts(endian, new_ncmds, new_sizeofcmds);
    }
    out.extend_from_slice(bytes_of(&header));
    Ok(parsed_header.load_commands(endian, macho.data, 0)?)
}

fn write_header_and_load_commands(
    macho: &MachOBinary<'_>,
    out: &mut Vec<u8>,
    sig_dataoff: u32,
    sig_datasize: u32,
    new_linkedit_filesize: u64,
    new_linkedit_vmsize: u64,
) -> Result<()> {
    let endian = macho.endian;
    let mut load_commands = if macho.is_64 {
        write_header::<macho::MachHeader64<Endianness>>(macho, out)?
    } else {
        write_header::<macho::MachHeader32<Endianness>>(macho, out)?
    };

    let mut seen_sig_cmd = false;

    while let Some(lc) = load_commands.next()? {
        match lc.variant()? {
            LoadCommandVariant::LinkeditData(cmd) if lc.cmd() == macho::LC_CODE_SIGNATURE => {
                seen_sig_cmd = true;
                let mut updated = *cmd;
                updated.dataoff = U32::new(endian, sig_dataoff);
                updated.datasize = U32::new(endian, sig_datasize);
                out.extend_from_slice(bytes_of(&updated));
                if let Some(tail) = lc.raw_data().get(bytes_of(&updated).len()..) {
                    out.extend_from_slice(tail);
                }
            }
            LoadCommandVariant::Segment32(seg, section_data)
                if seg.name() == macho::SEG_LINKEDIT.as_bytes() =>
            {
                let mut updated = *seg;
                updated.filesize = U32::new(
                    endian,
                    u32::try_from(new_linkedit_filesize).map_err(|_| {
                        AppleCodesignError::MachOWrite(
                            "32-bit __LINKEDIT filesize overflows u32".to_owned(),
                        )
                    })?,
                );
                updated.vmsize = U32::new(
                    endian,
                    u32::try_from(new_linkedit_vmsize).map_err(|_| {
                        AppleCodesignError::MachOWrite(
                            "32-bit __LINKEDIT vmsize overflows u32".to_owned(),
                        )
                    })?,
                );
                out.extend_from_slice(bytes_of(&updated));
                out.extend_from_slice(section_data);
            }
            LoadCommandVariant::Segment64(seg, section_data)
                if seg.name() == macho::SEG_LINKEDIT.as_bytes() =>
            {
                let mut updated = *seg;
                updated.filesize = U64::new(endian, new_linkedit_filesize);
                updated.vmsize = U64::new(endian, new_linkedit_vmsize);
                out.extend_from_slice(bytes_of(&updated));
                out.extend_from_slice(section_data);
            }
            _ => {
                out.extend_from_slice(lc.raw_data());
            }
        }
    }

    if !seen_sig_cmd {
        let cmd = macho::LinkeditDataCommand {
            cmd: U32::new(endian, macho::LC_CODE_SIGNATURE),
            cmdsize: U32::new(endian, SIZEOF_LINKEDIT_DATA_COMMAND as u32),
            dataoff: U32::new(endian, sig_dataoff),
            datasize: U32::new(endian, sig_datasize),
        };
        out.extend_from_slice(bytes_of(&cmd));
    }

    Ok(())
}

/// Derives a default code-signing binary identifier from a filesystem path, matching Apple's
/// `codesign` filename normalization rules.
pub(crate) fn path_identifier(path: impl AsRef<Path>) -> Result<String> {
    let path = path.as_ref();
    let file_name = path
        .file_name()
        .ok_or(AppleCodesignError::NoIdentifier)?
        .to_string_lossy();

    // Strip final non-numeric file extension (e.g. `.dylib`).
    let id = match file_name.rsplit_once('.') {
        Some((prefix, ext)) if !ext.chars().all(|c| c.is_ascii_digit()) => prefix,
        _ => file_name.as_ref(),
    };

    let is_digit_or_dot = |c: char| c == '.' || c.is_ascii_digit();

    // Preserve stems starting with '.' or a digit; otherwise keep at most one trailing numeric
    // component (e.g. `foo.1.2` -> `foo.1`, `foo1.2` -> `foo1`).
    match id.chars().next() {
        None => return Ok(String::new()),
        Some(first) if is_digit_or_dot(first) => return Ok(id.to_owned()),
        Some(_) => {}
    }

    let prefix_len = id.trim_end_matches(is_digit_or_dot).len();
    let (prefix, stripped) = id.split_at(prefix_len);
    if stripped.is_empty() {
        return Ok(id.to_owned());
    }

    let (prefix, stripped) = if let Some(rest) = stripped.strip_prefix('.') {
        (id.split_at(prefix_len + 1).0, rest)
    } else {
        (prefix, stripped)
    };

    let trailing_digits: String = stripped.chars().take_while(char::is_ascii_digit).collect();
    Ok(format!("{prefix}{trailing_digits}"))
}
