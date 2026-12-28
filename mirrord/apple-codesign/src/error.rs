// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Error types for Mach-O code signature inspection and ad-hoc signing.

use thiserror::Error;

/// Result alias for `mirrord-apple-codesign`.
pub(crate) type Result<T, E = AppleCodesignError> = std::result::Result<T, E>;

/// Errors returned while parsing, validating, or ad-hoc signing Mach-O binaries.
#[derive(Debug, Error)]
pub enum AppleCodesignError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Mach-O parsing error: {0}")]
    Object(#[from] object::Error),

    #[error("invalid Mach-O binary: {0}")]
    InvalidBinary(&'static str),

    #[error("bad header magic in {0}")]
    BadMagic(&'static str),

    #[error("malformed code signature: {0}")]
    MalformedSignature(&'static str),

    #[error("unable to locate __TEXT segment")]
    MissingText,

    #[error("unable to locate __LINKEDIT segment")]
    MissingLinkedit,

    #[error("__LINKEDIT is not the final Mach-O segment")]
    LinkeditNotLast,

    #[error("__LINKEDIT segment contains non-padding data after the code signature")]
    DataAfterSignature,

    #[error("insufficient room in Mach-O header to insert LC_CODE_SIGNATURE")]
    LoadCommandNoRoom,

    #[error("error writing Mach-O binary: {0}")]
    MachOWrite(String),

    #[error("no binary identifier provided or derivable")]
    NoIdentifier,

    #[error("entitlements blob is not valid UTF-8: {0}")]
    EntitlementsBadUtf8(#[from] std::str::Utf8Error),

    #[error("plist error: {0}")]
    Plist(#[from] plist::Error),

    #[error("plist DER error: {0}")]
    PlistDer(&'static str),

    #[error("DER error: {0}")]
    Der(#[from] der::Error),

    #[error("unsupported digest algorithm: {0}")]
    UnsupportedDigest(u8),

    #[error("universal Mach-O binary exceeds layout limits: {0}")]
    UniversalOverflow(&'static str),
}

impl From<bytes::TryGetError> for AppleCodesignError {
    fn from(_: bytes::TryGetError) -> Self {
        Self::MalformedSignature("unexpected end of blob")
    }
}
