// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Apple embedded code signature `SuperBlob` parsing and construction.

use bytes::{Buf, BufMut};

use crate::{
    code_directory::CodeDirectoryBlob,
    error::{AppleCodesignError, Result},
    plist_der::der_encode_plist,
};

#[cfg(test)]
mod tests;

/// Size of the common `(magic: u32, length: u32)` header at the start of every blob.
pub(crate) const BLOB_HEADER_LEN: usize = 8;

/// Size of the `SuperBlob` header `(magic: u32, length: u32, count: u32)`.
const SUPERBLOB_HEADER_LEN: usize = 12;

/// Size of a `BlobIndex` entry `(type: u32, offset: u32)`.
const BLOB_INDEX_LEN: usize = 8;

/// Empty CMS `BlobWrapper` (`CSMAGIC_BLOBWRAPPER`, length 8, 0-byte payload) required for ad-hoc
/// signatures to match Apple's `codesign`.
const EMPTY_BLOB_WRAPPER: [u8; BLOB_HEADER_LEN] = [0xfa, 0xde, 0x0b, 0x01, 0x00, 0x00, 0x00, 0x08];

/// Lightly parsed embedded signature `SuperBlob` (`CSMAGIC_EMBEDDED_SIGNATURE`).
#[derive(Debug)]
pub struct EmbeddedSignature<'a> {
    blobs: Vec<BlobEntry<'a>>,
}

impl<'a> EmbeddedSignature<'a> {
    /// Parses the primary `CodeDirectory` blob (`CSSLOT_CODEDIRECTORY`), if present.
    pub fn code_directory(&self) -> Result<Option<CodeDirectoryBlob<'a>>> {
        self.find_slot(CodeSigningSlot::CODE_DIRECTORY)
            .map(|entry| CodeDirectoryBlob::from_blob_bytes(entry.data))
            .transpose()
    }

    /// Parses the XML entitlements blob (`CSSLOT_ENTITLEMENTS`), returning the borrowed XML
    /// string if present.
    pub fn entitlements(&self) -> Result<Option<&'a str>> {
        self.find_slot(CodeSigningSlot::ENTITLEMENTS)
            .map(|entry| {
                let (_, payload) = read_and_validate_blob_header(
                    entry.data,
                    CodeSigningMagic::ENTITLEMENTS,
                    "entitlements blob",
                )?;
                Ok(std::str::from_utf8(payload)?)
            })
            .transpose()
    }

    /// Parses a `SuperBlob` from raw `__LINKEDIT` code signature bytes.
    pub(crate) fn from_bytes(data: &'a [u8]) -> Result<Self> {
        let mut reader = data;
        let magic = CodeSigningMagic(reader.try_get_u32()?);
        if magic != CodeSigningMagic::EMBEDDED_SIGNATURE {
            return Err(AppleCodesignError::BadMagic("embedded signature superblob"));
        }

        let length = reader.try_get_u32()? as usize;
        if length < SUPERBLOB_HEADER_LEN {
            return Err(AppleCodesignError::MalformedSignature(
                "superblob length out of bounds",
            ));
        }
        let superblob = data
            .get(..length)
            .ok_or(AppleCodesignError::MalformedSignature(
                "superblob length out of bounds",
            ))?;

        let count = reader.try_get_u32()? as usize;
        let index_bytes =
            count
                .checked_mul(BLOB_INDEX_LEN)
                .ok_or(AppleCodesignError::MalformedSignature(
                    "superblob count overflow",
                ))?;
        let header_end = SUPERBLOB_HEADER_LEN.checked_add(index_bytes).ok_or(
            AppleCodesignError::MalformedSignature("superblob header size overflow"),
        )?;
        if header_end > superblob.len() {
            return Err(AppleCodesignError::MalformedSignature(
                "superblob index table exceeds superblob length",
            ));
        }

        let mut blobs = Vec::with_capacity(count);
        for _ in 0..count {
            let slot = CodeSigningSlot(reader.try_get_u32()?);
            let offset = reader.try_get_u32()? as usize;

            if offset < header_end {
                return Err(AppleCodesignError::MalformedSignature(
                    "blob offset out of bounds",
                ));
            }
            let slice_from_offset =
                superblob
                    .get(offset..)
                    .ok_or(AppleCodesignError::MalformedSignature(
                        "blob offset out of bounds",
                    ))?;
            let (_, blob_len) = read_blob_header(slice_from_offset)?;
            let blob_data =
                slice_from_offset
                    .get(..blob_len)
                    .ok_or(AppleCodesignError::MalformedSignature(
                        "blob length exceeds superblob bounds",
                    ))?;

            blobs.push(BlobEntry {
                slot,
                data: blob_data,
            });
        }

        Ok(Self { blobs })
    }

    pub(crate) fn find_slot(&self, slot: CodeSigningSlot) -> Option<&BlobEntry<'a>> {
        self.blobs.iter().find(|entry| entry.slot == slot)
    }

    #[cfg(test)]
    pub(crate) fn alternate_code_directories(
        &self,
    ) -> Result<Vec<(CodeSigningSlot, CodeDirectoryBlob<'a>)>> {
        self.blobs
            .iter()
            .filter(|entry| entry.slot.is_alternate_code_directory())
            .map(|entry| Ok((entry.slot, CodeDirectoryBlob::from_blob_bytes(entry.data)?)))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn entitlements_der_bytes(&self) -> Result<Option<&'a [u8]>> {
        self.find_slot(CodeSigningSlot::ENTITLEMENTS_DER)
            .map(|entry| {
                let (_, payload) = read_and_validate_blob_header(
                    entry.data,
                    CodeSigningMagic::ENTITLEMENTS_DER,
                    "DER entitlements blob",
                )?;
                Ok(payload)
            })
            .transpose()
    }
}

/// Magic numbers identifying Apple code signing blob types (`CSMAGIC_*`).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct CodeSigningMagic(pub(crate) u32);

impl CodeSigningMagic {
    pub(crate) const REQUIREMENT_SET: Self = Self(0xfade_0c01);
    pub(crate) const CODE_DIRECTORY: Self = Self(0xfade_0c02);
    pub(crate) const EMBEDDED_SIGNATURE: Self = Self(0xfade_0cc0);
    pub(crate) const ENTITLEMENTS: Self = Self(0xfade_7171);
    pub(crate) const ENTITLEMENTS_DER: Self = Self(0xfade_7172);
}

/// Slot identifiers inside an embedded signature `SuperBlob` (`CSSLOT_*`).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct CodeSigningSlot(pub(crate) u32);

impl CodeSigningSlot {
    pub(crate) const CODE_DIRECTORY: Self = Self(0);
    pub(crate) const INFO: Self = Self(1);
    pub(crate) const REQUIREMENT_SET: Self = Self(2);
    pub(crate) const ENTITLEMENTS: Self = Self(5);
    pub(crate) const ENTITLEMENTS_DER: Self = Self(7);
    pub(crate) const LIBRARY_CONSTRAINTS: Self = Self(11);
    pub(crate) const ALTERNATE_CODE_DIRECTORY_0: Self = Self(0x1000);
    #[cfg(test)]
    pub(crate) const ALTERNATE_CODE_DIRECTORY_MAX: Self = Self(0x1004);
    pub(crate) const SIGNATURE: Self = Self(0x10000);

    /// Whether this slot's digest is stored in `CS_CodeDirectory`'s negative-indexed special slots.
    pub(crate) fn is_code_directory_specials_expressible(self) -> bool {
        self >= Self::INFO && self <= Self::LIBRARY_CONSTRAINTS
    }

    #[cfg(test)]
    pub(crate) fn is_alternate_code_directory(self) -> bool {
        self >= Self::ALTERNATE_CODE_DIRECTORY_0 && self <= Self::ALTERNATE_CODE_DIRECTORY_MAX
    }
}

/// An unparsed blob entry inside an [`EmbeddedSignature`].
#[derive(Clone, Debug)]
pub(crate) struct BlobEntry<'a> {
    pub(crate) slot: CodeSigningSlot,
    pub(crate) data: &'a [u8],
}

/// Validates a blob's `(magic, length)` header and returns `(full_blob_slice, payload_slice)`.
pub(crate) fn read_and_validate_blob_header<'a>(
    data: &'a [u8],
    expected_magic: CodeSigningMagic,
    what: &'static str,
) -> Result<(&'a [u8], &'a [u8])> {
    let (magic, length) = read_blob_header(data)?;
    if magic != expected_magic {
        return Err(AppleCodesignError::BadMagic(what));
    }
    let blob = data
        .get(..length)
        .ok_or(AppleCodesignError::MalformedSignature(
            "blob length exceeds available bytes",
        ))?;
    let payload = blob
        .get(BLOB_HEADER_LEN..)
        .expect("read_blob_header already validated length >= BLOB_HEADER_LEN");
    Ok((blob, payload))
}

fn read_blob_header(mut data: &[u8]) -> Result<(CodeSigningMagic, usize)> {
    let magic = CodeSigningMagic(data.try_get_u32()?);
    let length = data.try_get_u32()? as usize;
    if length < BLOB_HEADER_LEN {
        return Err(AppleCodesignError::MalformedSignature(
            "blob length smaller than 8-byte header",
        ));
    }
    Ok((magic, length))
}

pub(crate) fn wrap_blob(magic: CodeSigningMagic, payload: &[u8]) -> Result<Vec<u8>> {
    let total_len = payload
        .len()
        .checked_add(BLOB_HEADER_LEN)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(AppleCodesignError::MalformedSignature(
            "blob exceeds u32 length",
        ))?;
    let mut out = Vec::with_capacity(total_len as usize);
    out.put_u32(magic.0);
    out.put_u32(total_len);
    out.put_slice(payload);
    Ok(out)
}

/// Serializes an empty `CS_RequirementSet` blob (`0xfade0c01`, length 12, count 0).
///
/// Apple's verification rejects signatures lacking a requirements slot.
pub(crate) fn empty_requirement_set_blob() -> Result<Vec<u8>> {
    wrap_blob(CodeSigningMagic::REQUIREMENT_SET, &0u32.to_be_bytes())
}

/// Serializes an XML entitlements blob directly from XML bytes.
pub(crate) fn entitlements_xml_blob(xml: &[u8]) -> Result<Vec<u8>> {
    wrap_blob(CodeSigningMagic::ENTITLEMENTS, xml)
}

/// Serializes a DER entitlements blob from a plist dictionary value.
pub(crate) fn entitlements_der_blob(value: &plist::Value) -> Result<Vec<u8>> {
    let der = der_encode_plist(value)?;
    wrap_blob(CodeSigningMagic::ENTITLEMENTS_DER, &der)
}

/// Computes the exact serialized length of a `SuperBlob` containing `special_blobs`,
/// `code_directory_lengths`, and an empty CMS `BlobWrapper`.
pub(crate) fn superblob_serialized_len(
    special_blobs: &[(CodeSigningSlot, Vec<u8>)],
    code_directory_lengths: &[usize],
) -> Result<usize> {
    let blob_count = special_blobs.len() + code_directory_lengths.len() + 1;
    let mut total = SUPERBLOB_HEADER_LEN
        .checked_add(blob_count * BLOB_INDEX_LEN)
        .ok_or(AppleCodesignError::MalformedSignature(
            "superblob header size overflow",
        ))?;

    for (_, blob) in special_blobs {
        total = total
            .checked_add(blob.len())
            .ok_or(AppleCodesignError::MalformedSignature(
                "superblob length overflow",
            ))?;
    }
    for &cd_len in code_directory_lengths {
        total = total
            .checked_add(cd_len)
            .ok_or(AppleCodesignError::MalformedSignature(
                "superblob length overflow",
            ))?;
    }
    total = total.checked_add(EMPTY_BLOB_WRAPPER.len()).ok_or(
        AppleCodesignError::MalformedSignature("superblob length overflow"),
    )?;

    u32::try_from(total).map_err(|_| {
        AppleCodesignError::MalformedSignature("superblob total length exceeds u32")
    })?;
    Ok(total)
}

/// Serializes `special_blobs`, `code_directories`, and an empty CMS `BlobWrapper` into a
/// `SuperBlob`, writing every blob directly into `out`.
pub(crate) fn write_superblob(
    special_blobs: &[(CodeSigningSlot, Vec<u8>)],
    code_directories: &[(CodeSigningSlot, CodeDirectoryBlob<'_>)],
    out: &mut Vec<u8>,
) -> Result<()> {
    enum SuperBlobPart<'a> {
        Raw {
            slot: CodeSigningSlot,
            bytes: &'a [u8],
        },
        CodeDirectory {
            slot: CodeSigningSlot,
            blob: &'a CodeDirectoryBlob<'a>,
            len: usize,
        },
    }

    impl SuperBlobPart<'_> {
        fn slot(&self) -> CodeSigningSlot {
            match self {
                Self::Raw { slot, .. } | Self::CodeDirectory { slot, .. } => *slot,
            }
        }

        fn len(&self) -> usize {
            match self {
                Self::Raw { bytes, .. } => bytes.len(),
                Self::CodeDirectory { len, .. } => *len,
            }
        }
    }

    let mut parts = Vec::with_capacity(special_blobs.len() + code_directories.len() + 1);
    for (slot, bytes) in special_blobs {
        parts.push(SuperBlobPart::Raw {
            slot: *slot,
            bytes: bytes.as_slice(),
        });
    }
    for (slot, blob) in code_directories {
        let digest_size = blob.digest_type.digest_len()?;
        let n_code_slots = blob.code_digests.len() / digest_size;
        let len = blob.serialized_blob_len(n_code_slots)?;
        parts.push(SuperBlobPart::CodeDirectory {
            slot: *slot,
            blob,
            len,
        });
    }
    parts.push(SuperBlobPart::Raw {
        slot: CodeSigningSlot::SIGNATURE,
        bytes: &EMPTY_BLOB_WRAPPER,
    });

    parts.sort_unstable_by_key(SuperBlobPart::slot);
    if parts
        .windows(2)
        .any(|pair| matches!(pair, [a, b] if a.slot() == b.slot()))
    {
        return Err(AppleCodesignError::MalformedSignature(
            "duplicate slot in superblob",
        ));
    }

    let count = u32::try_from(parts.len())
        .map_err(|_| AppleCodesignError::MalformedSignature("too many blobs in superblob"))?;
    let header_size = SUPERBLOB_HEADER_LEN
        .checked_add(parts.len() * BLOB_INDEX_LEN)
        .ok_or(AppleCodesignError::MalformedSignature(
            "superblob header size overflow",
        ))?;

    let mut offset = u32::try_from(header_size)
        .map_err(|_| AppleCodesignError::MalformedSignature("superblob header exceeds u32"))?;
    let mut indices = Vec::with_capacity(parts.len());

    for part in &parts {
        let blob_len = u32::try_from(part.len())
            .map_err(|_| AppleCodesignError::MalformedSignature("blob exceeds u32 length"))?;
        indices.push((part.slot().0, offset));
        offset = offset
            .checked_add(blob_len)
            .ok_or(AppleCodesignError::MalformedSignature(
                "superblob total length exceeds u32",
            ))?;
    }

    out.reserve(offset as usize);
    out.put_u32(CodeSigningMagic::EMBEDDED_SIGNATURE.0);
    out.put_u32(offset);
    out.put_u32(count);
    for (slot, blob_offset) in indices {
        out.put_u32(slot);
        out.put_u32(blob_offset);
    }
    for part in parts {
        match part {
            SuperBlobPart::Raw { bytes, .. } => out.put_slice(bytes),
            SuperBlobPart::CodeDirectory { blob, .. } => blob.write_blob_bytes(out)?,
        }
    }

    Ok(())
}
