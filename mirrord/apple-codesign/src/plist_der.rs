// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Apple's DER encoding for entitlements plists (`EntitlementsDer` slot).
//!
//! Apple encodes entitlements plists in a custom ASN.1 DER schema:
//!
//! - Top-level wrapper: `[APPLICATION 16] CONSTRUCTED` containing `INTEGER 1` followed by a
//!   dictionary.
//! - Dictionary: `[CONTEXT 16] CONSTRUCTED` containing entries sorted lexicographically by key,
//!   each encoded as `SEQUENCE { UTF8String key, value }`.
//! - Supported value types: `BOOLEAN`, `INTEGER`, `UTF8String`, `SEQUENCE` (arrays), and nested
//!   dictionaries.

use der::{
    Encode, EncodeValue, FixedTag, Header, Length, Tag, TagNumber, Writer, asn1::Utf8StringRef,
};
use plist::{Dictionary, Value};

use crate::error::{AppleCodesignError, Result};

#[cfg(test)]
mod tests;

const TAG_TOP_LEVEL: Tag = Tag::Application {
    constructed: true,
    number: TagNumber::N16,
};

const TAG_DICTIONARY: Tag = Tag::ContextSpecific {
    constructed: true,
    number: TagNumber::N16,
};

/// Guard against stack overflow on deeply nested plists.
const MAX_NESTING_DEPTH: usize = 64;

/// Encodes a top-level entitlements plist dictionary into Apple's DER format.
pub(crate) fn der_encode_plist(value: &Value) -> Result<Vec<u8>> {
    let Value::Dictionary(dict) = value else {
        return Err(AppleCodesignError::PlistDer(
            "top-level entitlements plist must be a dictionary",
        ));
    };

    let wrapped = TopLevelPlist(PlistDict::try_from_dict(dict, 0)?);
    Ok(wrapped.to_der()?)
}

struct TopLevelPlist<'a>(PlistDict<'a>);

impl FixedTag for TopLevelPlist<'_> {
    const TAG: Tag = TAG_TOP_LEVEL;
}

impl EncodeValue for TopLevelPlist<'_> {
    fn value_len(&self) -> der::Result<Length> {
        1u8.encoded_len()? + self.0.encoded_len()?
    }

    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        1u8.encode(writer)?;
        self.0.encode(writer)
    }
}

struct DictEntry<'a> {
    key: Utf8StringRef<'a>,
    value: PlistValue<'a>,
    /// Precomputed content length of `SEQUENCE { key, value }`, avoiding repeated tree walks.
    content_len: Length,
}

struct PlistDict<'a> {
    entries: Vec<DictEntry<'a>>,
    content_len: Length,
}

impl<'a> PlistDict<'a> {
    fn try_from_dict(dict: &'a Dictionary, depth: usize) -> Result<Self> {
        if depth >= MAX_NESTING_DEPTH {
            return Err(AppleCodesignError::PlistDer(
                "plist nesting exceeds maximum depth",
            ));
        }

        let mut pairs: Vec<(&'a str, &'a Value)> =
            dict.iter().map(|(k, v)| (k.as_str(), v)).collect();
        // Apple's DER schema sorts dictionary keys alphabetically.
        pairs.sort_unstable_by_key(|(k, _)| *k);

        let mut entries = Vec::with_capacity(pairs.len());
        let mut content_len = Length::ZERO;
        for (k, v) in pairs {
            let key = Utf8StringRef::new(k)?;
            let value = PlistValue::try_from_value(v, depth + 1)?;
            let entry_content_len = (key.encoded_len()? + value.encoded_len()?)?;
            content_len = (content_len + entry_content_len.for_tlv()?)?;
            entries.push(DictEntry {
                key,
                value,
                content_len: entry_content_len,
            });
        }

        Ok(Self {
            entries,
            content_len,
        })
    }
}

impl FixedTag for PlistDict<'_> {
    const TAG: Tag = TAG_DICTIONARY;
}

impl EncodeValue for PlistDict<'_> {
    fn value_len(&self) -> der::Result<Length> {
        Ok(self.content_len)
    }

    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        for entry in &self.entries {
            Header::new(Tag::Sequence, entry.content_len)?.encode(writer)?;
            entry.key.encode(writer)?;
            entry.value.encode(writer)?;
        }
        Ok(())
    }
}

enum PlistValue<'a> {
    Bool(bool),
    Int(i128),
    Str(Utf8StringRef<'a>),
    Array {
        items: Vec<PlistValue<'a>>,
        content_len: Length,
    },
    Dict(PlistDict<'a>),
}

impl<'a> PlistValue<'a> {
    fn try_from_value(value: &'a Value, depth: usize) -> Result<Self> {
        if depth >= MAX_NESTING_DEPTH {
            return Err(AppleCodesignError::PlistDer(
                "plist nesting exceeds maximum depth",
            ));
        }

        match value {
            Value::Boolean(b) => Ok(Self::Bool(*b)),
            Value::Integer(int) => {
                let wide = int
                    .as_signed()
                    .map(i128::from)
                    .or_else(|| int.as_unsigned().map(i128::from))
                    .ok_or(AppleCodesignError::PlistDer("unsupported plist integer"))?;
                Ok(Self::Int(wide))
            }
            Value::String(s) => Ok(Self::Str(Utf8StringRef::new(s.as_str())?)),
            Value::Array(raw_items) => {
                let mut items = Vec::with_capacity(raw_items.len());
                let mut content_len = Length::ZERO;
                for item in raw_items {
                    let encoded = Self::try_from_value(item, depth + 1)?;
                    content_len = (content_len + encoded.encoded_len()?)?;
                    items.push(encoded);
                }
                Ok(Self::Array { items, content_len })
            }
            Value::Dictionary(dict) => Ok(Self::Dict(PlistDict::try_from_dict(dict, depth)?)),
            Value::Data(_) => Err(AppleCodesignError::PlistDer(
                "encoding of data values not supported",
            )),
            Value::Date(_) => Err(AppleCodesignError::PlistDer(
                "encoding of date values not supported",
            )),
            Value::Real(_) => Err(AppleCodesignError::PlistDer(
                "encoding of real values not supported",
            )),
            Value::Uid(_) => Err(AppleCodesignError::PlistDer(
                "encoding of uid values not supported",
            )),
            _ => Err(AppleCodesignError::PlistDer(
                "encoding of unknown plist value type not supported",
            )),
        }
    }
}

impl Encode for PlistValue<'_> {
    fn encoded_len(&self) -> der::Result<Length> {
        match self {
            Self::Bool(b) => b.encoded_len(),
            Self::Int(i) => i.encoded_len(),
            Self::Str(s) => s.encoded_len(),
            Self::Array { content_len, .. } => content_len.for_tlv(),
            Self::Dict(dict) => dict.encoded_len(),
        }
    }

    fn encode(&self, writer: &mut impl Writer) -> der::Result<()> {
        match self {
            Self::Bool(b) => b.encode(writer),
            Self::Int(i) => i.encode(writer),
            Self::Str(s) => s.encode(writer),
            Self::Array { items, content_len } => {
                Header::new(Tag::Sequence, *content_len)?.encode(writer)?;
                for item in items {
                    item.encode(writer)?;
                }
                Ok(())
            }
            Self::Dict(dict) => dict.encode(writer),
        }
    }
}
