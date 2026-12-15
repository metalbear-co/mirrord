// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Cryptographic hash algorithms used in Apple code directories.

use sha1::Digest as _;
use sha2::Digest as _;

use crate::error::{AppleCodesignError, Result};

/// Digest algorithm identifier stored in Apple's `CS_CodeDirectory.hashType`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct DigestType(pub(crate) u8);

impl DigestType {
    pub(crate) const SHA1: Self = Self(1);
    pub(crate) const SHA256: Self = Self(2);

    /// Length of digests produced by this algorithm in bytes.
    pub(crate) fn digest_len(self) -> Result<usize> {
        match self {
            Self::SHA1 => Ok(20),
            Self::SHA256 => Ok(32),
            Self(other) => Err(AppleCodesignError::UnsupportedDigest(other)),
        }
    }

    /// Computes a single digest of `data`.
    pub(crate) fn digest_data(self, data: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::SHA1 => Ok(sha1::Sha1::digest(data).to_vec()),
            Self::SHA256 => Ok(sha2::Sha256::digest(data).to_vec()),
            Self(other) => Err(AppleCodesignError::UnsupportedDigest(other)),
        }
    }

    /// Computes concatenated per-page digests for all requested `digest_types` in a single pass
    /// over `code_bytes`, keeping each page hot in CPU cache and allocating one flat buffer per
    /// algorithm.
    pub(crate) fn hash_pages(
        code_bytes: &[u8],
        page_size: usize,
        digest_types: &[Self],
    ) -> Result<Vec<Vec<u8>>> {
        enum HasherState {
            Sha1(sha1::Sha1, Vec<u8>),
            Sha256(sha2::Sha256, Vec<u8>),
        }

        let page_count = code_bytes.len().div_ceil(page_size);

        let mut states = Vec::with_capacity(digest_types.len());
        for &dt in digest_types {
            let total_bytes = page_count.checked_mul(dt.digest_len()?).ok_or(
                AppleCodesignError::MalformedSignature("digest table size overflow"),
            )?;
            let state = match dt {
                Self::SHA1 => HasherState::Sha1(sha1::Sha1::new(), Vec::with_capacity(total_bytes)),
                Self::SHA256 => {
                    HasherState::Sha256(sha2::Sha256::new(), Vec::with_capacity(total_bytes))
                }
                Self(other) => return Err(AppleCodesignError::UnsupportedDigest(other)),
            };
            states.push(state);
        }

        for page in code_bytes.chunks(page_size) {
            for state in &mut states {
                match state {
                    HasherState::Sha1(hasher, out) => {
                        hasher.update(page);
                        out.extend_from_slice(&hasher.finalize_reset());
                    }
                    HasherState::Sha256(hasher, out) => {
                        hasher.update(page);
                        out.extend_from_slice(&hasher.finalize_reset());
                    }
                }
            }
        }

        Ok(states
            .into_iter()
            .map(|state| match state {
                HasherState::Sha1(_, out) | HasherState::Sha256(_, out) => out,
            })
            .collect())
    }
}

impl Default for DigestType {
    fn default() -> Self {
        Self::SHA256
    }
}
