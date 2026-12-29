// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Mach-O code signature inspection and ad-hoc code signing for mirrord.
//!
//! Extracted from the `apple-codesign` crate and reduced to the Mach-O parsing and ad-hoc signing
//! subset used by `mirrord-sip`, without cryptographic certificate, CMS, or notarization
//! dependencies.

#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

mod code_directory;
mod digest;
mod embedded_signature;
mod error;
mod macho;
#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod macho_builder;
mod plist_der;
mod signer;
mod universal;

pub use code_directory::{CodeDirectoryBlob, CodeSignatureFlags};
pub use embedded_signature::EmbeddedSignature;
pub use error::AppleCodesignError;
pub use macho::{MachFile, MachOBinary};
pub use signer::SigningSettings;
