// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use crate::macho::pack_version;

fn sample_code_directory() -> CodeDirectoryBlob<'static> {
    let mut code_digests = vec![0xaa; 32];
    code_digests.extend_from_slice(&[0xbb; 32]);
    let mut cd = CodeDirectoryBlob {
        version: CodeDirectoryVersion::SupportsRuntime as u32,
        flags: CodeSignatureFlags::ADHOC | CodeSignatureFlags::RUNTIME,
        code_limit: 0x4000,
        digest_type: DigestType::SHA256,
        page_size: 4096,
        exec_seg_base: Some(0),
        exec_seg_limit: Some(0x4000),
        exec_seg_flags: Some(ExecutableSegmentFlags::MAIN_BINARY),
        runtime: Some(pack_version(14, 2, 0)),
        ident: Cow::Borrowed("com.example.test"),
        code_digests: Cow::Owned(code_digests),
        ..Default::default()
    };
    cd.set_slot_digest(CodeSigningSlot::REQUIREMENT_SET, vec![0x11; 32])
        .unwrap();
    cd.set_slot_digest(CodeSigningSlot::ENTITLEMENTS, vec![0x22; 32])
        .unwrap();
    cd
}

#[test]
fn roundtrip_code_directory() {
    let cd = sample_code_directory();
    let bytes = cd.to_blob_bytes().unwrap();
    assert_eq!(bytes.len(), cd.serialized_blob_len(2).unwrap());

    let parsed = CodeDirectoryBlob::from_blob_bytes(&bytes).unwrap();
    assert_eq!(parsed.version, cd.version);
    assert_eq!(parsed.flags, cd.flags);
    assert_eq!(parsed.code_limit, cd.code_limit);
    assert_eq!(parsed.digest_type, cd.digest_type);
    assert_eq!(parsed.page_size, cd.page_size);
    assert_eq!(parsed.exec_seg_base, cd.exec_seg_base);
    assert_eq!(parsed.exec_seg_limit, cd.exec_seg_limit);
    assert_eq!(parsed.exec_seg_flags, cd.exec_seg_flags);
    assert_eq!(parsed.runtime, cd.runtime);
    assert_eq!(parsed.ident, cd.ident);
    assert_eq!(parsed.code_digests, cd.code_digests);
    assert_eq!(
        parsed.special_digest(CodeSigningSlot::REQUIREMENT_SET),
        cd.special_digest(CodeSigningSlot::REQUIREMENT_SET)
    );
    assert_eq!(
        parsed.special_digest(CodeSigningSlot::ENTITLEMENTS),
        cd.special_digest(CodeSigningSlot::ENTITLEMENTS)
    );
}

#[test]
fn handles_unpaged_page_size_zero_and_rejects_invalid_page_sizes() {
    let mut cd = sample_code_directory();
    cd.page_size = 0;
    let mut bytes = cd.to_blob_bytes().unwrap();
    let parsed = CodeDirectoryBlob::from_blob_bytes(&bytes).unwrap();
    assert_eq!(parsed.page_size, 0);

    // page_size == 1 would encode shift 0 (which decodes as unpaged 0), so serialization must
    // reject it.
    cd.page_size = 1;
    assert!(matches!(
        cd.to_blob_bytes(),
        Err(AppleCodesignError::MalformedSignature(_))
    ));

    // Corrupt pageSize shift byte at offset 0x27 to 32 (overflows `1u32 << 32`).
    bytes[0x27] = 32;
    assert!(matches!(
        CodeDirectoryBlob::from_blob_bytes(&bytes),
        Err(AppleCodesignError::MalformedSignature(_))
    ));
}

#[test]
fn rejects_corrupt_offsets_and_zero_digest_size_without_panicking() {
    let cd = sample_code_directory();
    let base = cd.to_blob_bytes().unwrap();

    // Unterminated identifier (replace NUL after ident with 'x' and truncate right after).
    let mut unterminated = base.clone();
    let ident_offset = u32::from_be_bytes(base[0x14..0x18].try_into().unwrap()) as usize;
    let nul_idx = ident_offset + cd.ident.len();
    unterminated[nul_idx] = b'x';
    unterminated.truncate(nul_idx + 1);
    let new_len = unterminated.len() as u32;
    unterminated[4..8].copy_from_slice(&new_len.to_be_bytes());
    assert!(matches!(
        CodeDirectoryBlob::from_blob_bytes(&unterminated),
        Err(AppleCodesignError::MalformedSignature(_))
    ));

    // Out-of-bounds ident_offset.
    let mut bad_ident = base.clone();
    bad_ident[0x14..0x18].copy_from_slice(&0xffff_ffffu32.to_be_bytes());
    assert!(matches!(
        CodeDirectoryBlob::from_blob_bytes(&bad_ident),
        Err(AppleCodesignError::MalformedSignature(_))
    ));

    // Zero digest_size with non-zero code_slots must error instead of panicking in
    // `chunks_exact(0)`.
    let mut zero_digest = base.clone();
    zero_digest[0x24] = 0;
    assert!(matches!(
        CodeDirectoryBlob::from_blob_bytes(&zero_digest),
        Err(AppleCodesignError::MalformedSignature(_))
    ));

    // `n_special_slots * digest_size > digest_offset` must error instead of underflowing.
    let mut huge_specials = base;
    huge_specials[0x18..0x1c].copy_from_slice(&1000u32.to_be_bytes());
    assert!(matches!(
        CodeDirectoryBlob::from_blob_bytes(&huge_specials),
        Err(AppleCodesignError::MalformedSignature(_))
    ));
}
