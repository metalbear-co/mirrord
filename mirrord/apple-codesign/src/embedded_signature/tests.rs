// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::borrow::Cow;

use super::*;
use crate::{
    code_directory::{CodeDirectoryVersion, CodeSignatureFlags},
    digest::DigestType,
};

#[test]
fn parses_out_of_order_blob_indices() {
    // BlobIndex entries do not have to be sorted by blob offset.
    let req_blob = empty_requirement_set_blob().unwrap();
    let ent_blob = entitlements_xml_blob(b"<plist/>").unwrap();

    let header_len = (12 + 2 * 8) as u32;
    let first_offset = header_len;
    let second_offset = first_offset + req_blob.len() as u32;
    let total_len = second_offset + ent_blob.len() as u32;

    let mut superblob = Vec::new();
    superblob.put_u32(CodeSigningMagic::EMBEDDED_SIGNATURE.0);
    superblob.put_u32(total_len);
    superblob.put_u32(2);
    // Index 0 points to the later blob; index 1 points to the earlier blob.
    superblob.put_u32(CodeSigningSlot::ENTITLEMENTS.0);
    superblob.put_u32(second_offset);
    superblob.put_u32(CodeSigningSlot::REQUIREMENT_SET.0);
    superblob.put_u32(first_offset);
    superblob.put_slice(&req_blob);
    superblob.put_slice(&ent_blob);

    let parsed = EmbeddedSignature::from_bytes(&superblob).unwrap();
    assert_eq!(parsed.blobs.len(), 2);
    assert_eq!(parsed.entitlements().unwrap().unwrap(), "<plist/>");
    assert!(parsed.find_slot(CodeSigningSlot::REQUIREMENT_SET).is_some());
}

#[test]
fn rejects_huge_count_without_oom() {
    let mut bad = Vec::new();
    bad.put_u32(CodeSigningMagic::EMBEDDED_SIGNATURE.0);
    bad.put_u32(12);
    bad.put_u32(u32::MAX);

    assert!(matches!(
        EmbeddedSignature::from_bytes(&bad),
        Err(AppleCodesignError::MalformedSignature(_))
    ));
}

#[test]
fn write_superblob_matches_predicted_length_and_roundtrips() {
    let req_bytes = empty_requirement_set_blob().unwrap();
    let ent_bytes = entitlements_xml_blob(b"<plist><dict/></plist>").unwrap();
    let special_blobs = vec![
        (CodeSigningSlot::REQUIREMENT_SET, req_bytes.clone()),
        (CodeSigningSlot::ENTITLEMENTS, ent_bytes.clone()),
    ];

    let mut cd = CodeDirectoryBlob {
        version: CodeDirectoryVersion::SupportsExecutableSegment as u32,
        flags: CodeSignatureFlags::ADHOC,
        code_limit: 4096,
        digest_type: DigestType::SHA256,
        page_size: 4096,
        ident: Cow::Borrowed("test-bin"),
        code_digests: Cow::Owned(vec![0xab; 32]),
        ..Default::default()
    };
    cd.set_slot_digest(
        CodeSigningSlot::REQUIREMENT_SET,
        DigestType::SHA256.digest_data(&req_bytes).unwrap(),
    )
    .unwrap();
    cd.set_slot_digest(
        CodeSigningSlot::ENTITLEMENTS,
        DigestType::SHA256.digest_data(&ent_bytes).unwrap(),
    )
    .unwrap();

    let predicted =
        superblob_serialized_len(&special_blobs, &[cd.serialized_blob_len(1).unwrap()]).unwrap();
    let mut raw = Vec::new();
    write_superblob(
        &special_blobs,
        &[(CodeSigningSlot::CODE_DIRECTORY, cd)],
        &mut raw,
    )
    .unwrap();
    assert_eq!(raw.len(), predicted);

    let parsed = EmbeddedSignature::from_bytes(&raw).unwrap();
    let parsed_cd = parsed.code_directory().unwrap().unwrap();
    assert_eq!(
        parsed_cd
            .special_digest(CodeSigningSlot::REQUIREMENT_SET)
            .unwrap(),
        DigestType::SHA256
            .digest_data(&req_bytes)
            .unwrap()
            .as_slice()
    );
    assert_eq!(
        parsed_cd
            .special_digest(CodeSigningSlot::ENTITLEMENTS)
            .unwrap(),
        DigestType::SHA256
            .digest_data(&ent_bytes)
            .unwrap()
            .as_slice()
    );
    assert!(parsed.find_slot(CodeSigningSlot::SIGNATURE).is_some());
}
