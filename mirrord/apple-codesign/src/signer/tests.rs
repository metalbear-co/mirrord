// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use rstest::rstest;
use sha1::Digest as _;
use sha2::Digest as _;

use super::*;
use crate::{
    code_directory::CodeDirectoryVersion,
    macho::{MachoTarget, pack_version},
    macho_builder::TestMachOBuilder,
    plist_der::der_encode_plist,
};

const EMPTY_ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict></dict></plist>"#;

const DYLD_ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict><key>com.apple.security.cs.allow-dyld-environment-variables</key><true/></dict></plist>"#;

/// Independently hashes each 4 KiB page of `signed` up to `code_limit` and compares against `cd`.
fn assert_code_digests_valid(signed: &[u8], cd: &CodeDirectoryBlob<'_>) {
    let code_limit = cd
        .code_limit_64
        .filter(|&v| v > 0)
        .unwrap_or(u64::from(cd.code_limit)) as usize;
    let code_bytes = &signed[..code_limit];
    let mut expected = Vec::new();
    for page in code_bytes.chunks(cd.page_size as usize) {
        match cd.digest_type {
            DigestType::SHA1 => expected.extend_from_slice(&sha1::Sha1::digest(page)),
            DigestType::SHA256 => expected.extend_from_slice(&sha2::Sha256::digest(page)),
            other => panic!("unexpected digest type in test: {other:?}"),
        }
    }
    assert_eq!(cd.code_digests.as_ref(), expected.as_slice());
}

#[test]
fn signs_modern_macos_binary_with_sha256_only() {
    let raw = TestMachOBuilder::arm64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 5, 0),
        })
        .build();

    let mut settings = SigningSettings::default();
    settings.set_binary_identifier("mirrord-test-bin");
    settings.set_code_signature_flags(CodeSignatureFlags::ADHOC);
    settings.set_entitlements_plist(plist::Value::Dictionary(plist::Dictionary::new()));

    let signed = sign_macho_bytes(&raw, &settings).unwrap();
    let parsed = MachOBinary::parse(&signed).unwrap();
    let sig = parsed.code_signature().unwrap().unwrap();
    let cd = sig.code_directory().unwrap().unwrap();

    assert_eq!(cd.ident, "mirrord-test-bin");
    assert_eq!(cd.flags, CodeSignatureFlags::ADHOC);
    assert_eq!(cd.digest_type, DigestType::SHA256);
    assert!(sig.alternate_code_directories().unwrap().is_empty());
    assert!(sig.entitlements().unwrap().is_some());
    assert_eq!(
        sig.entitlements_der_bytes().unwrap().unwrap(),
        der_encode_plist(&plist::Value::Dictionary(plist::Dictionary::new()))
            .unwrap()
            .as_slice()
    );
    assert_code_digests_valid(&signed, &cd);
}

#[test]
fn signs_legacy_or_untargeted_binary_with_sha1_and_sha256() {
    let raw = TestMachOBuilder::x86_64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(10, 9, 0),
            sdk_version: pack_version(10, 11, 0),
        })
        .use_version_min()
        .build();

    let mut settings = SigningSettings::default();
    settings.set_binary_identifier("legacy-bin");

    let signed = sign_macho_bytes(&raw, &settings).unwrap();
    let parsed = MachOBinary::parse(&signed).unwrap();
    let sig = parsed.code_signature().unwrap().unwrap();

    let primary = sig.code_directory().unwrap().unwrap();
    assert_eq!(primary.digest_type, DigestType::SHA1);
    assert_code_digests_valid(&signed, &primary);

    let alts = sig.alternate_code_directories().unwrap();
    assert_eq!(alts.len(), 1);
    assert_eq!(alts[0].0, CodeSigningSlot::ALTERNATE_CODE_DIRECTORY_0);
    assert_eq!(alts[0].1.digest_type, DigestType::SHA256);
    assert_code_digests_valid(&signed, &alts[0].1);
}

#[test]
fn signs_32bit_macho_binary() {
    let raw = TestMachOBuilder::i386_executable().build();
    let mut settings = SigningSettings::default();
    settings.set_binary_identifier("i386-bin");

    let signed = sign_macho_bytes(&raw, &settings).unwrap();
    let parsed = MachOBinary::parse(&signed).unwrap();
    let cd = parsed
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(cd.ident, "i386-bin");
    assert_code_digests_valid(&signed, &cd);
}

#[test]
fn signs_universal_binary_and_reconciles_identifier() {
    let arm64 = TestMachOBuilder::arm64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 0, 0),
        })
        .build();
    let x86_64 = TestMachOBuilder::x86_64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 0, 0),
        })
        .build();

    let fat = write_universal_macho_slices(&[
        (macho::CPU_TYPE_ARM64, macho::CPU_SUBTYPE_ARM64_ALL, &arm64),
        (
            macho::CPU_TYPE_X86_64,
            macho::CPU_SUBTYPE_X86_64_ALL,
            &x86_64,
        ),
    ])
    .unwrap();

    let mut settings = SigningSettings::default();
    settings.set_binary_identifier("universal-app");
    settings.set_code_signature_flags(CodeSignatureFlags::ADHOC | CodeSignatureFlags::RESTRICT);
    settings.set_entitlements_xml(DYLD_ENTITLEMENTS).unwrap();

    let expected_der =
        der_encode_plist(&plist::Value::from_reader_xml(DYLD_ENTITLEMENTS.as_bytes()).unwrap())
            .unwrap();

    let signed = sign_macho_bytes(&fat, &settings).unwrap();
    let parsed = MachFile::parse(&signed).unwrap();
    assert!(parsed.is_fat());

    let slices: Vec<_> = parsed.into_iter().collect();
    assert_eq!(slices.len(), 2);
    for slice in &slices {
        let sig = slice.code_signature().unwrap().unwrap();
        let cd = sig.code_directory().unwrap().unwrap();
        assert_eq!(cd.ident, "universal-app");
        assert_eq!(
            cd.flags,
            CodeSignatureFlags::ADHOC | CodeSignatureFlags::RESTRICT
        );
        assert_code_digests_valid(slice.data, &cd);
        assert_eq!(
            sig.entitlements_der_bytes().unwrap().unwrap(),
            expected_der.as_slice()
        );
    }
}

#[test]
fn reconciles_identifier_when_first_universal_slice_is_unsigned() {
    // Real universal binaries can have an unsigned x86_64 slice 0 paired with a linker-signed
    // arm64 slice 1. Re-signing with default settings must reuse slice 1's identifier for both
    // slices rather than failing with NoIdentifier on slice 0.
    let unsigned_x86_64 = TestMachOBuilder::x86_64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 0, 0),
        })
        .build();
    let arm64_raw = TestMachOBuilder::arm64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 0, 0),
        })
        .build();

    let mut arm64_settings = SigningSettings::default();
    arm64_settings.set_binary_identifier("slice-one-ident");
    let signed_arm64 = sign_macho_bytes(&arm64_raw, &arm64_settings).unwrap();

    let partial_fat = write_universal_macho_slices(&[
        (
            macho::CPU_TYPE_X86_64,
            macho::CPU_SUBTYPE_X86_64_ALL,
            &unsigned_x86_64,
        ),
        (
            macho::CPU_TYPE_ARM64,
            macho::CPU_SUBTYPE_ARM64_ALL,
            &signed_arm64,
        ),
    ])
    .unwrap();

    let signed = sign_macho_bytes(&partial_fat, &SigningSettings::default()).unwrap();
    let slices: Vec<_> = MachFile::parse(&signed).unwrap().into_iter().collect();
    assert_eq!(slices.len(), 2);
    for slice in &slices {
        let cd = slice
            .code_signature()
            .unwrap()
            .unwrap()
            .code_directory()
            .unwrap()
            .unwrap();
        assert_eq!(cd.ident, "slice-one-ident");
        assert_code_digests_valid(slice.data, &cd);
    }

    // Also verify `sign_path` with default settings succeeds on the same partial-signed file.
    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("partial-universal");
    let out_path = dir.path().join("partial-universal-signed");
    std::fs::write(&in_path, &partial_fat).unwrap();
    SigningSettings::default()
        .sign_path(&in_path, &out_path)
        .unwrap();
    let signed_from_path = std::fs::read(&out_path).unwrap();
    for slice in MachFile::parse(&signed_from_path).unwrap() {
        let cd = slice
            .code_signature()
            .unwrap()
            .unwrap()
            .code_directory()
            .unwrap()
            .unwrap();
        assert_eq!(cd.ident, "slice-one-ident");
    }
}

#[test]
fn resigns_binary_stripping_runtime_and_entitlements() {
    let raw = TestMachOBuilder::arm64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 5, 0),
        })
        .build();

    let mut first_settings = SigningSettings::default();
    first_settings.set_binary_identifier("orig");
    first_settings.set_code_signature_flags(
        CodeSignatureFlags::ADHOC | CodeSignatureFlags::RUNTIME | CodeSignatureFlags::RESTRICT,
    );
    first_settings
        .set_entitlements_xml(DYLD_ENTITLEMENTS)
        .unwrap();
    let first_signed = sign_macho_bytes(&raw, &first_settings).unwrap();

    let first_cd = MachOBinary::parse(&first_signed)
        .unwrap()
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(first_cd.runtime, Some(pack_version(14, 5, 0)));

    // Re-sign like `mirrord-sip`: only ADHOC, empty entitlements.
    let mut resign_settings = SigningSettings::default();
    resign_settings.set_binary_identifier("patched-1234");
    resign_settings.set_code_signature_flags(CodeSignatureFlags::ADHOC);
    resign_settings
        .set_entitlements_xml(EMPTY_ENTITLEMENTS)
        .unwrap();
    let resigned = sign_macho_bytes(&first_signed, &resign_settings).unwrap();

    let parsed = MachOBinary::parse(&resigned).unwrap();
    let sig = parsed.code_signature().unwrap().unwrap();
    let cd = sig.code_directory().unwrap().unwrap();
    assert_eq!(cd.ident, "patched-1234");
    assert_eq!(cd.flags, CodeSignatureFlags::ADHOC);
    assert_eq!(cd.runtime, None);
    assert_eq!(
        cd.version,
        CodeDirectoryVersion::SupportsExecutableSegment as u32
    );
    assert_code_digests_valid(&resigned, &cd);

    assert_eq!(
        sig.entitlements_der_bytes().unwrap().unwrap(),
        der_encode_plist(&plist::Value::Dictionary(plist::Dictionary::new()))
            .unwrap()
            .as_slice()
    );
}

#[test]
fn derives_sdk_runtime_when_existing_code_directory_has_zero_runtime() {
    // An existing v0x20500 code directory with `runtime == 0` must not block deriving the SDK
    // version when re-signing with `RUNTIME`.
    let raw = TestMachOBuilder::arm64_executable()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(15, 2, 0),
        })
        .build();

    let mut initial_settings = SigningSettings::default();
    initial_settings.set_binary_identifier("zero-rt");
    initial_settings
        .set_code_signature_flags(CodeSignatureFlags::ADHOC | CodeSignatureFlags::RUNTIME);
    let mut with_zero_runtime = sign_macho_bytes(&raw, &initial_settings).unwrap();

    // Zero out the 4-byte `runtime` field (offset 88 inside the v0x20500 CodeDirectory blob) to
    // simulate an existing v0x20500 signature created without a hardened runtime version.
    let cd_magic = crate::embedded_signature::CodeSigningMagic::CODE_DIRECTORY
        .0
        .to_be_bytes();
    let cd_pos = with_zero_runtime
        .windows(4)
        .rposition(|w| w == cd_magic)
        .expect("signed binary contains CodeDirectory");
    with_zero_runtime[cd_pos + 88..cd_pos + 92].copy_from_slice(&0u32.to_be_bytes());
    let patched_cd = MachOBinary::parse(&with_zero_runtime)
        .unwrap()
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(patched_cd.runtime, Some(0));

    let mut runtime_settings = SigningSettings::default();
    runtime_settings
        .set_code_signature_flags(CodeSignatureFlags::ADHOC | CodeSignatureFlags::RUNTIME);
    let resigned = sign_macho_bytes(&with_zero_runtime, &runtime_settings).unwrap();

    let cd = MachOBinary::parse(&resigned)
        .unwrap()
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(cd.runtime, Some(pack_version(15, 2, 0)));
}

#[test]
fn handles_nonzero_text_fileoff_extra_empty_segment_and_long_identifier() {
    // Verify edge cases together: non-zero `__TEXT.fileoff`, an extra zero-filesize segment with
    // a non-zero fileoff, a leading zerofill section, and a long binary identifier (>1 KiB) sized
    // dynamically.
    let raw = TestMachOBuilder::arm64_executable()
        .text_fileoff(0x100)
        .extra_empty_segment()
        .leading_zerofill_section()
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 0, 0),
        })
        .build();

    let long_ident = "x".repeat(2500);
    let mut settings = SigningSettings::default();
    settings.set_binary_identifier(long_ident.clone());

    let signed = sign_macho_bytes(&raw, &settings).unwrap();
    let parsed = MachOBinary::parse(&signed).unwrap();
    let cd = parsed
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(cd.ident, long_ident);
    assert_code_digests_valid(&signed, &cd);
}

#[test]
fn hashes_embedded_info_plist_into_info_slot() {
    let info_plist = b"<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.test</string></dict></plist>".to_vec();
    let raw = TestMachOBuilder::arm64_executable()
        .info_plist(info_plist.clone())
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 0, 0),
        })
        .build();

    let mut settings = SigningSettings::default();
    settings.set_binary_identifier("with-info");

    let signed = sign_macho_bytes(&raw, &settings).unwrap();
    let parsed = MachOBinary::parse(&signed).unwrap();
    let cd = parsed
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(
        cd.special_digest(CodeSigningSlot::INFO).unwrap(),
        sha2::Sha256::digest(&info_plist).as_slice()
    );
}

#[test]
fn dylib_omits_exec_seg_flags_and_der_entitlements() {
    let raw = TestMachOBuilder::arm64_executable()
        .filetype(macho::MH_DYLIB)
        .target(MachoTarget {
            platform: macho::PLATFORM_MACOS,
            minimum_os_version: pack_version(14, 0, 0),
            sdk_version: pack_version(14, 0, 0),
        })
        .build();

    let mut settings = SigningSettings::default();
    settings.set_binary_identifier("libfoo");
    settings.set_entitlements_xml(EMPTY_ENTITLEMENTS).unwrap();

    let signed = sign_macho_bytes(&raw, &settings).unwrap();
    let parsed = MachOBinary::parse(&signed).unwrap();
    let sig = parsed.code_signature().unwrap().unwrap();
    let cd = sig.code_directory().unwrap().unwrap();

    assert_eq!(cd.exec_seg_flags, Some(ExecutableSegmentFlags::empty()));
    assert!(sig.entitlements().unwrap().is_some());
    assert!(sig.entitlements_der_bytes().unwrap().is_none());
}

#[test]
fn sign_path_in_place_and_copy() {
    let raw = TestMachOBuilder::arm64_executable().build();
    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("mytool");
    let out_path = dir.path().join("nested/mytool-signed");
    std::fs::write(&in_path, &raw).unwrap();

    let settings = SigningSettings::default();
    settings.sign_path(&in_path, &out_path).unwrap();

    let signed = std::fs::read(&out_path).unwrap();
    let cd = MachOBinary::parse(&signed)
        .unwrap()
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(cd.ident, "mytool");
    assert_code_digests_valid(&signed, &cd);

    let mut inplace_settings = SigningSettings::default();
    inplace_settings.set_binary_identifier("in-place");
    inplace_settings.sign_path_in_place(&out_path).unwrap();

    let resigned = std::fs::read(&out_path).unwrap();
    let cd2 = MachOBinary::parse(&resigned)
        .unwrap()
        .code_signature()
        .unwrap()
        .unwrap()
        .code_directory()
        .unwrap()
        .unwrap();
    assert_eq!(cd2.ident, "in-place");
    assert_code_digests_valid(&resigned, &cd2);
}

#[rstest]
#[case("foo", "foo")]
#[case("foo.dylib", "foo")]
#[case("/etc/foo.dylib", "foo")]
#[case("/etc/foo", "foo")]
#[case(".foo", "")]
#[case("123", "123")]
#[case(".foo.dylib", ".foo")]
#[case("123.dylib", "123")]
#[case("123.42", "123.42")]
#[case("foo1", "foo1")]
#[case("foo1.dylib", "foo1")]
#[case("foo1.2.dylib", "foo1")]
#[case("foo1.2", "foo1")]
#[case("foo1.2.3.4.dylib", "foo1")]
#[case("foo.1", "foo.1")]
#[case("foo.1.2.3", "foo.1")]
#[case("foo.1.2.dylib", "foo.1")]
#[case("foo.1.dylib", "foo.1")]
fn path_identifier_normalization(#[case] input: &str, #[case] expected: &str) {
    assert_eq!(path_identifier(input).unwrap(), expected);
}
