// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Apple `CS_CodeDirectory` blob parsing and serialization.

use std::{borrow::Cow, ffi::CStr};

use bytes::{Buf, BufMut};
use plist::Value;

use crate::{
    digest::DigestType,
    embedded_signature::{
        BLOB_HEADER_LEN, CodeSigningMagic, CodeSigningSlot, read_and_validate_blob_header,
    },
    error::{AppleCodesignError, Result},
};

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests;

bitflags::bitflags! {
    /// Code signature flags stored in `CS_CodeDirectory.flags`.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct CodeSignatureFlags: u32 {
        /// Code may act as a host that controls and supervises guest code.
        const HOST = 0x0001;
        /// The code has been sealed without a signing identity.
        const ADHOC = 0x0002;
        /// Set the "hard" status bit for the code when it starts running.
        const FORCE_HARD = 0x0100;
        /// Implicitly set the "kill" status bit for the code when it starts running.
        const FORCE_KILL = 0x0200;
        /// Force certificate expiration checks.
        const FORCE_EXPIRATION = 0x0400;
        /// Restrict dyld loading.
        const RESTRICT = 0x0800;
        /// Enforce code signing.
        const ENFORCEMENT = 0x1000;
        /// Library validation required.
        const LIBRARY_VALIDATION = 0x2000;
        /// Apply runtime hardening policies.
        const RUNTIME = 0x10000;
        /// Automatically signed by the linker; stripped when re-signing.
        const LINKER_SIGNED = 0x20000;
    }
}

/// Parsed representation of a `CS_CodeDirectory` blob.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CodeDirectoryBlob<'a> {
    /// Code signature flags from `CS_CodeDirectory.flags`.
    pub flags: CodeSignatureFlags,
    pub(crate) version: u32,
    pub(crate) code_limit: u32,
    pub(crate) digest_type: DigestType,
    /// Page size in bytes, or `0` for no paging (infinite page size per `cs_blobs.h`).
    pub(crate) page_size: u32,
    pub(crate) code_limit_64: Option<u64>,
    pub(crate) exec_seg_base: Option<u64>,
    pub(crate) exec_seg_limit: Option<u64>,
    pub(crate) exec_seg_flags: Option<ExecutableSegmentFlags>,
    pub(crate) runtime: Option<u32>,
    pub(crate) ident: Cow<'a, str>,
    /// Flat concatenation of all `n_code_slots` page digests (`n_code_slots * digest_size` bytes).
    pub(crate) code_digests: Cow<'a, [u8]>,
    pub(crate) special_digests: SpecialDigests<'a>,
}

/// Storage for `CS_CodeDirectory` special-slot digests.
///
/// Parsed blobs borrow the raw special-slot table directly with zero allocations and look up
/// individual slots in O(1); newly constructed code directories accumulate a sparse owned list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SpecialDigests<'a> {
    Borrowed {
        raw: &'a [u8],
        n_special_slots: u32,
        digest_size: u8,
    },
    Owned(Vec<(CodeSigningSlot, Cow<'a, [u8]>)>),
}

impl Default for SpecialDigests<'_> {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl<'a> SpecialDigests<'a> {
    fn get(&self, slot: CodeSigningSlot) -> Option<&[u8]> {
        match self {
            Self::Borrowed {
                raw,
                n_special_slots,
                digest_size,
            } => {
                let stride = usize::from(*digest_size);
                if slot.0 == 0 || slot.0 > *n_special_slots || stride == 0 {
                    return None;
                }
                let start = (*n_special_slots - slot.0) as usize * stride;
                let end = start.checked_add(stride)?;
                raw.get(start..end)
                    .filter(|digest| digest.iter().any(|&b| b != 0))
            }
            Self::Owned(entries) => entries
                .iter()
                .find(|(s, _)| *s == slot)
                .map(|(_, digest)| digest.as_ref()),
        }
    }

    fn highest_slot(&self) -> u32 {
        match self {
            Self::Borrowed {
                n_special_slots, ..
            } => *n_special_slots,
            Self::Owned(entries) => entries.iter().map(|(slot, _)| slot.0).max().unwrap_or(0),
        }
    }

    fn insert(&mut self, slot: CodeSigningSlot, digest: Cow<'a, [u8]>) {
        if let Self::Borrowed {
            raw,
            n_special_slots,
            digest_size,
        } = *self
        {
            let mut entries = Vec::new();
            if n_special_slots > 0 && digest_size > 0 {
                for (i, h) in raw.chunks_exact(usize::from(digest_size)).enumerate() {
                    if h.iter().any(|&b| b != 0) {
                        entries.push((
                            CodeSigningSlot(n_special_slots - i as u32),
                            Cow::Borrowed(h),
                        ));
                    }
                }
            }
            *self = Self::Owned(entries);
        }

        if let Self::Owned(entries) = self {
            if let Some((_, existing)) = entries.iter_mut().find(|(s, _)| *s == slot) {
                *existing = digest;
            } else {
                entries.push((slot, digest));
            }
        }
    }
}

impl<'a> CodeDirectoryBlob<'a> {
    /// Parses a `CS_CodeDirectory` blob from bytes starting with its 8-byte blob header.
    pub(crate) fn from_blob_bytes(data: &'a [u8]) -> Result<Self> {
        let (blob, payload) = read_and_validate_blob_header(
            data,
            CodeSigningMagic::CODE_DIRECTORY,
            "code directory blob",
        )?;

        let mut reader = payload;
        let version = reader.try_get_u32()?;
        let flags = CodeSignatureFlags::from_bits_retain(reader.try_get_u32()?);
        let digest_offset = reader.try_get_u32()?;
        let ident_offset = reader.try_get_u32()?;
        let n_special_slots = reader.try_get_u32()?;
        let n_code_slots = reader.try_get_u32()?;
        let code_limit = reader.try_get_u32()?;
        let digest_size = reader.try_get_u8()?;
        let digest_type = DigestType(reader.try_get_u8()?);
        let _platform = reader.try_get_u8()?;
        let page_size_shift = reader.try_get_u8()?;
        let page_size = if page_size_shift == 0 {
            0
        } else if page_size_shift < 32 {
            1u32 << page_size_shift
        } else {
            return Err(AppleCodesignError::MalformedSignature(
                "code directory page_size shift >= 32",
            ));
        };
        let _spare2 = reader.try_get_u32()?;

        if version >= CodeDirectoryVersion::SupportsScatter as u32 {
            let _scatter_offset = reader.try_get_u32()?;
        }
        if version >= CodeDirectoryVersion::SupportsTeamId as u32 {
            let _team_offset = reader.try_get_u32()?;
        }
        let code_limit_64 = if version >= CodeDirectoryVersion::SupportsCodeLimit64 as u32 {
            let _spare3 = reader.try_get_u32()?;
            Some(reader.try_get_u64()?)
        } else {
            None
        };
        let (exec_seg_base, exec_seg_limit, exec_seg_flags) =
            if version >= CodeDirectoryVersion::SupportsExecutableSegment as u32 {
                (
                    Some(reader.try_get_u64()?),
                    Some(reader.try_get_u64()?),
                    Some(ExecutableSegmentFlags::from_bits_retain(
                        reader.try_get_u64()?,
                    )),
                )
            } else {
                (None, None, None)
            };
        let runtime = if version >= CodeDirectoryVersion::SupportsRuntime as u32 {
            let runtime = reader.try_get_u32()?;
            let _pre_encrypt_offset = reader.try_get_u32()?;
            Some(runtime)
        } else {
            None
        };

        let ident = read_c_str(
            blob,
            ident_offset as usize,
            "invalid identifier string in code directory",
        )?;

        let code_digests = Cow::Borrowed(read_digest_slice(
            blob,
            digest_offset as usize,
            n_code_slots as usize,
            digest_size as usize,
        )?);

        let special_bytes = (n_special_slots as usize)
            .checked_mul(digest_size as usize)
            .ok_or(AppleCodesignError::MalformedSignature(
                "special slot digest size overflow",
            ))?;
        let special_start = (digest_offset as usize).checked_sub(special_bytes).ok_or(
            AppleCodesignError::MalformedSignature("special slots precede start of code directory"),
        )?;
        let special_raw = read_digest_slice(
            blob,
            special_start,
            n_special_slots as usize,
            digest_size as usize,
        )?;
        let special_digests = SpecialDigests::Borrowed {
            raw: special_raw,
            n_special_slots,
            digest_size,
        };

        Ok(Self {
            flags,
            version,
            code_limit,
            digest_type,
            page_size,
            code_limit_64,
            exec_seg_base,
            exec_seg_limit,
            exec_seg_flags,
            runtime,
            ident,
            code_digests,
            special_digests,
        })
    }

    /// Computes the exact serialized byte length of this blob (including the 8-byte blob header)
    /// when serialized with `n_code_slots` page digests.
    pub(crate) fn serialized_blob_len(&self, n_code_slots: usize) -> Result<usize> {
        Ok(self.wire_layout(n_code_slots)?.total_len)
    }

    /// Appends this serialized `CodeDirectoryBlob` (including its 8-byte blob header) directly to
    /// `out`.
    pub(crate) fn write_blob_bytes(&self, out: &mut Vec<u8>) -> Result<()> {
        let page_size_shift = if self.page_size == 0 {
            0u8
        } else if self.page_size > 1 && self.page_size.is_power_of_two() {
            self.page_size.trailing_zeros() as u8
        } else {
            return Err(AppleCodesignError::MalformedSignature(
                "code directory page_size must be 0 or a power of two >= 2",
            ));
        };

        let digest_size = self.digest_type.digest_len()?;
        let n_code_slots_usize = if self.code_digests.is_empty() {
            0
        } else {
            if !self.code_digests.len().is_multiple_of(digest_size) {
                return Err(AppleCodesignError::MalformedSignature(
                    "code digest buffer length is not a multiple of digest_size",
                ));
            }
            self.code_digests.len() / digest_size
        };

        let layout = self.wire_layout(n_code_slots_usize)?;
        let n_code_slots = u32::try_from(n_code_slots_usize)
            .map_err(|_| AppleCodesignError::MalformedSignature("too many code digests for u32"))?;

        let start = out.len();
        out.reserve(layout.total_len);
        out.put_u32(CodeSigningMagic::CODE_DIRECTORY.0);
        out.put_u32(layout.total_len as u32);

        out.put_u32(self.version);
        out.put_u32(self.flags.bits());
        out.put_u32(layout.digest_offset);
        out.put_u32(layout.ident_offset);
        out.put_u32(layout.highest_slot);
        out.put_u32(n_code_slots);
        out.put_u32(self.code_limit);
        out.put_u8(digest_size as u8);
        out.put_u8(self.digest_type.0);
        out.put_u8(0); // platform
        out.put_u8(page_size_shift);
        out.put_u32(0); // spare2

        if self.version >= CodeDirectoryVersion::SupportsScatter as u32 {
            out.put_u32(0); // scatter_offset
        }
        if self.version >= CodeDirectoryVersion::SupportsTeamId as u32 {
            out.put_u32(0); // team_offset
        }
        if self.version >= CodeDirectoryVersion::SupportsCodeLimit64 as u32 {
            out.put_u32(0); // spare3
            out.put_u64(self.code_limit_64.unwrap_or(0));
        }
        if self.version >= CodeDirectoryVersion::SupportsExecutableSegment as u32 {
            out.put_u64(self.exec_seg_base.unwrap_or(0));
            out.put_u64(self.exec_seg_limit.unwrap_or(0));
            out.put_u64(
                self.exec_seg_flags
                    .unwrap_or_else(ExecutableSegmentFlags::empty)
                    .bits(),
            );
        }
        if self.version >= CodeDirectoryVersion::SupportsRuntime as u32 {
            out.put_u32(self.runtime.unwrap_or(0));
            out.put_u32(0); // pre_encrypt_offset
        }

        out.put_slice(self.ident.as_bytes());
        out.put_u8(0);

        for slot_index in (1..=layout.highest_slot).rev() {
            let slot = CodeSigningSlot(slot_index);
            if let Some(digest) = self.special_digest(slot) {
                if digest.len() != digest_size {
                    return Err(AppleCodesignError::MalformedSignature(
                        "special slot digest length mismatch",
                    ));
                }
                out.put_slice(digest);
            } else {
                out.resize(out.len() + digest_size, 0);
            }
        }

        out.put_slice(&self.code_digests);
        debug_assert_eq!(out.len() - start, layout.total_len);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn to_blob_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.write_blob_bytes(&mut out)?;
        Ok(out)
    }

    /// Records the digest for a special slot in `special_digests`.
    pub(crate) fn set_slot_digest(
        &mut self,
        slot: CodeSigningSlot,
        digest: impl Into<Cow<'a, [u8]>>,
    ) -> Result<()> {
        if !slot.is_code_directory_specials_expressible() {
            return Err(AppleCodesignError::MalformedSignature(
                "slot cannot be expressed in code directory special digests",
            ));
        }

        let digest = digest.into();
        if digest.len() != self.digest_type.digest_len()? {
            return Err(AppleCodesignError::MalformedSignature(
                "special slot digest length does not match digest algorithm",
            ));
        }

        self.special_digests.insert(slot, digest);
        Ok(())
    }

    /// Returns the recorded digest for `slot`, if present.
    pub(crate) fn special_digest(&self, slot: CodeSigningSlot) -> Option<&[u8]> {
        self.special_digests.get(slot)
    }

    fn wire_layout(&self, n_code_slots: usize) -> Result<CodeDirectoryLayout> {
        let header_len = header_len_for_version(self.version)?;
        let digest_size = self.digest_type.digest_len()?;
        let highest_slot = self.special_digests.highest_slot();

        let ident_offset = u32::try_from(header_len).map_err(|_| {
            AppleCodesignError::MalformedSignature("code directory offset exceeds u32")
        })?;

        let special_bytes = (highest_slot as usize).checked_mul(digest_size).ok_or(
            AppleCodesignError::MalformedSignature("special digest size overflow"),
        )?;
        let digest_offset_usize = header_len
            .checked_add(self.ident.len() + 1)
            .and_then(|v| v.checked_add(special_bytes))
            .ok_or(AppleCodesignError::MalformedSignature(
                "code directory size overflow",
            ))?;
        let digest_offset = u32::try_from(digest_offset_usize).map_err(|_| {
            AppleCodesignError::MalformedSignature("code directory offset exceeds u32")
        })?;

        let code_bytes =
            n_code_slots
                .checked_mul(digest_size)
                .ok_or(AppleCodesignError::MalformedSignature(
                    "code digest size overflow",
                ))?;
        let total_len = digest_offset_usize.checked_add(code_bytes).ok_or(
            AppleCodesignError::MalformedSignature("code directory size overflow"),
        )?;
        u32::try_from(total_len).map_err(|_| {
            AppleCodesignError::MalformedSignature("code directory exceeds u32 length")
        })?;

        Ok(CodeDirectoryLayout {
            ident_offset,
            digest_offset,
            highest_slot,
            total_len,
        })
    }
}

bitflags::bitflags! {
    /// Flags describing properties of the executable segment (`CS_EXECSEG_*`).
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct ExecutableSegmentFlags: u64 {
        /// Executable segment belongs to the main binary.
        const MAIN_BINARY = 0x0001;
        /// Allow unsigned pages (for debugging).
        const ALLOW_UNSIGNED = 0x0010;
        /// Main binary is a debugger.
        const DEBUGGER = 0x0020;
        /// JIT enabled.
        const JIT = 0x0040;
        /// Skip library validation (obsolete).
        const SKIP_LIBRARY_VALIDATION = 0x0080;
        /// Can bless code directory hash for execution.
        const CAN_LOAD_CD_HASH = 0x0100;
        /// Can execute blessed code directory hash.
        const CAN_EXEC_CD_HASH = 0x0200;
    }
}

/// Version numbers for `CS_CodeDirectory`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum CodeDirectoryVersion {
    SupportsScatter = 0x20100,
    SupportsTeamId = 0x20200,
    SupportsCodeLimit64 = 0x20300,
    SupportsExecutableSegment = 0x20400,
    SupportsRuntime = 0x20500,
}

/// Derives `CS_EXECSEG_*` flags implied by an entitlements plist dictionary.
pub(crate) fn plist_to_executable_segment_flags(value: &Value) -> ExecutableSegmentFlags {
    let mut flags = ExecutableSegmentFlags::empty();

    if let Value::Dictionary(dict) = value {
        let is_true = |key: &str| matches!(dict.get(key), Some(Value::Boolean(true)));

        if is_true("get-task-allow") || is_true("run-unsigned-code") {
            flags |= ExecutableSegmentFlags::ALLOW_UNSIGNED;
        }
        if is_true("com.apple.private.cs.debugger") {
            flags |= ExecutableSegmentFlags::DEBUGGER;
        }
        if is_true("dynamic-codesigning") {
            flags |= ExecutableSegmentFlags::JIT;
        }
        if is_true("com.apple.private.skip-library-validation") {
            flags |= ExecutableSegmentFlags::SKIP_LIBRARY_VALIDATION;
        }
        if is_true("com.apple.private.amfi.can-load-cdhash") {
            flags |= ExecutableSegmentFlags::CAN_LOAD_CD_HASH;
        }
        if is_true("com.apple.private.amfi.can-execute-cdhash") {
            flags |= ExecutableSegmentFlags::CAN_EXEC_CD_HASH;
        }
    }

    flags
}

struct CodeDirectoryLayout {
    ident_offset: u32,
    digest_offset: u32,
    highest_slot: u32,
    total_len: usize,
}

fn header_len_for_version(version: u32) -> Result<usize> {
    // Base v0x20000 header is 44 bytes including the 8-byte blob header.
    let mut len = BLOB_HEADER_LEN + 36;
    if version >= CodeDirectoryVersion::SupportsScatter as u32 {
        len += 4;
    }
    if version >= CodeDirectoryVersion::SupportsTeamId as u32 {
        len += 4;
    }
    if version >= CodeDirectoryVersion::SupportsCodeLimit64 as u32 {
        len += 12;
    }
    if version >= CodeDirectoryVersion::SupportsExecutableSegment as u32 {
        len += 24;
    }
    if version >= CodeDirectoryVersion::SupportsRuntime as u32 {
        len += 8;
    }
    if version > CodeDirectoryVersion::SupportsRuntime as u32 {
        return Err(AppleCodesignError::MalformedSignature(
            "unsupported code directory version for serialization",
        ));
    }
    Ok(len)
}

fn read_c_str<'a>(data: &'a [u8], offset: usize, err_msg: &'static str) -> Result<Cow<'a, str>> {
    let tail = data
        .get(offset..)
        .ok_or(AppleCodesignError::MalformedSignature(err_msg))?;
    let cstr = CStr::from_bytes_until_nul(tail)
        .map_err(|_| AppleCodesignError::MalformedSignature(err_msg))?;
    let s = cstr
        .to_str()
        .map_err(|_| AppleCodesignError::MalformedSignature(err_msg))?;
    Ok(Cow::Borrowed(s))
}

fn read_digest_slice(
    data: &[u8],
    offset: usize,
    count: usize,
    digest_size: usize,
) -> Result<&[u8]> {
    if count == 0 {
        return Ok(&[]);
    }
    if digest_size == 0 {
        return Err(AppleCodesignError::MalformedSignature(
            "non-zero digest count with zero digest_size",
        ));
    }

    let total_bytes =
        count
            .checked_mul(digest_size)
            .ok_or(AppleCodesignError::MalformedSignature(
                "digest table size overflow",
            ))?;
    let end = offset
        .checked_add(total_bytes)
        .ok_or(AppleCodesignError::MalformedSignature(
            "digest table end offset overflow",
        ))?;
    data.get(offset..end)
        .ok_or(AppleCodesignError::MalformedSignature(
            "digest table extends past end of code directory",
        ))
}
