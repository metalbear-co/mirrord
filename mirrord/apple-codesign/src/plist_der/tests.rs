// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::time::{Duration, SystemTime};

use der::{Decode, Reader, SliceReader};
use plist::{Date, Dictionary, Integer, Uid, Value};
use rstest::rstest;

use super::*;

// Official Apple `codesign --generate-entitlement-der` reference vectors.
const DER_EMPTY_DICT: &[u8] = &[112, 5, 2, 1, 1, 176, 0];
const DER_BOOL_FALSE: &[u8] = &[
    112, 15, 2, 1, 1, 176, 10, 48, 8, 12, 3, 107, 101, 121, 1, 1, 0,
];
const DER_BOOL_TRUE: &[u8] = &[
    112, 15, 2, 1, 1, 176, 10, 48, 8, 12, 3, 107, 101, 121, 1, 1, 255,
];
const DER_INTEGER_0: &[u8] = &[
    112, 15, 2, 1, 1, 176, 10, 48, 8, 12, 3, 107, 101, 121, 2, 1, 0,
];
const DER_INTEGER_NEG1: &[u8] = &[
    112, 15, 2, 1, 1, 176, 10, 48, 8, 12, 3, 107, 101, 121, 2, 1, 255,
];
const DER_INTEGER_1: &[u8] = &[
    112, 15, 2, 1, 1, 176, 10, 48, 8, 12, 3, 107, 101, 121, 2, 1, 1,
];
const DER_INTEGER_42: &[u8] = &[
    112, 15, 2, 1, 1, 176, 10, 48, 8, 12, 3, 107, 101, 121, 2, 1, 42,
];
const DER_STRING_EMPTY: &[u8] = &[112, 14, 2, 1, 1, 176, 9, 48, 7, 12, 3, 107, 101, 121, 12, 0];
const DER_STRING_VALUE: &[u8] = &[
    112, 19, 2, 1, 1, 176, 14, 48, 12, 12, 3, 107, 101, 121, 12, 5, 118, 97, 108, 117, 101,
];
const DER_ARRAY_EMPTY: &[u8] = &[112, 14, 2, 1, 1, 176, 9, 48, 7, 12, 3, 107, 101, 121, 48, 0];
const DER_ARRAY_FALSE: &[u8] = &[
    112, 17, 2, 1, 1, 176, 12, 48, 10, 12, 3, 107, 101, 121, 48, 3, 1, 1, 0,
];
const DER_ARRAY_TRUE_FOO: &[u8] = &[
    112, 22, 2, 1, 1, 176, 17, 48, 15, 12, 3, 107, 101, 121, 48, 8, 1, 1, 255, 12, 3, 102, 111, 111,
];
const DER_DICT_EMPTY: &[u8] = &[
    112, 14, 2, 1, 1, 176, 9, 48, 7, 12, 3, 107, 101, 121, 176, 0,
];
const DER_DICT_BOOL: &[u8] = &[
    112, 26, 2, 1, 1, 176, 21, 48, 19, 12, 3, 107, 101, 121, 176, 12, 48, 10, 12, 5, 105, 110, 110,
    101, 114, 1, 1, 0,
];
const DER_MULTIPLE_KEYS: &[u8] = &[
    112, 37, 2, 1, 1, 176, 32, 48, 8, 12, 3, 107, 101, 121, 1, 1, 0, 48, 9, 12, 4, 107, 101, 121,
    50, 1, 1, 255, 48, 9, 12, 4, 107, 101, 121, 51, 2, 1, 42,
];

fn dict_with(entries: Vec<(&str, Value)>) -> Value {
    let mut dict = Dictionary::new();
    for (k, v) in entries {
        dict.insert(k.to_owned(), v);
    }
    Value::Dictionary(dict)
}

fn decode_plist_for_test(data: &[u8]) -> Value {
    let mut reader = SliceReader::new(data).unwrap();
    let header = Header::decode(&mut reader).unwrap();
    assert_eq!(header.tag, TAG_TOP_LEVEL);

    let mut inner = SliceReader::new(reader.read_slice(header.length).unwrap()).unwrap();
    assert_eq!(i64::decode(&mut inner).unwrap(), 1);
    let dict = decode_dict(&mut inner);
    inner.finish(()).unwrap();
    reader.finish(Value::Dictionary(dict)).unwrap()
}

fn decode_dict(reader: &mut SliceReader<'_>) -> Dictionary {
    let header = Header::decode(reader).unwrap();
    assert_eq!(header.tag, TAG_DICTIONARY);
    let mut nested = SliceReader::new(reader.read_slice(header.length).unwrap()).unwrap();
    let mut dict = Dictionary::new();
    while !nested.is_finished() {
        let entry_hdr = Header::decode(&mut nested).unwrap();
        assert_eq!(entry_hdr.tag, Tag::Sequence);
        let mut entry = SliceReader::new(nested.read_slice(entry_hdr.length).unwrap()).unwrap();
        let key = Utf8StringRef::decode(&mut entry)
            .unwrap()
            .as_str()
            .to_owned();
        let value = decode_val(&mut entry);
        entry.finish(()).unwrap();
        dict.insert(key, value);
    }
    nested.finish(dict).unwrap()
}

fn decode_val(reader: &mut SliceReader<'_>) -> Value {
    match reader.peek_tag().unwrap() {
        Tag::Boolean => Value::Boolean(bool::decode(reader).unwrap()),
        Tag::Integer => {
            let wide = i128::decode(reader).unwrap();
            let int = i64::try_from(wide).map_or_else(
                |_| Integer::from(u64::try_from(wide).unwrap()),
                Integer::from,
            );
            Value::Integer(int)
        }
        Tag::Utf8String => {
            Value::String(Utf8StringRef::decode(reader).unwrap().as_str().to_owned())
        }
        Tag::Sequence => {
            let header = Header::decode(reader).unwrap();
            let mut nested = SliceReader::new(reader.read_slice(header.length).unwrap()).unwrap();
            let mut items = Vec::new();
            while !nested.is_finished() {
                items.push(decode_val(&mut nested));
            }
            nested.finish(Value::Array(items)).unwrap()
        }
        TAG_DICTIONARY => Value::Dictionary(decode_dict(reader)),
        other => panic!("unexpected tag: {other}"),
    }
}

#[rstest]
#[case::empty(dict_with(vec![]), DER_EMPTY_DICT)]
#[case::bool_false(dict_with(vec![("key", Value::Boolean(false))]), DER_BOOL_FALSE)]
#[case::bool_true(dict_with(vec![("key", Value::Boolean(true))]), DER_BOOL_TRUE)]
#[case::int_0(dict_with(vec![("key", Value::Integer(0u32.into()))]), DER_INTEGER_0)]
#[case::int_neg1(dict_with(vec![("key", Value::Integer((-1i32).into()))]), DER_INTEGER_NEG1)]
#[case::int_1(dict_with(vec![("key", Value::Integer(1u32.into()))]), DER_INTEGER_1)]
#[case::int_42(dict_with(vec![("key", Value::Integer(42u32.into()))]), DER_INTEGER_42)]
#[case::str_empty(dict_with(vec![("key", Value::String(String::new()))]), DER_STRING_EMPTY)]
#[case::str_value(dict_with(vec![("key", Value::String("value".to_owned()))]), DER_STRING_VALUE)]
#[case::arr_empty(dict_with(vec![("key", Value::Array(vec![]))]), DER_ARRAY_EMPTY)]
#[case::arr_false(dict_with(vec![("key", Value::Array(vec![Value::Boolean(false)]))]), DER_ARRAY_FALSE)]
#[case::arr_mixed(dict_with(vec![("key", Value::Array(vec![Value::Boolean(true), Value::String("foo".to_owned())]))]), DER_ARRAY_TRUE_FOO)]
#[case::dict_empty(dict_with(vec![("key", dict_with(vec![]))]), DER_DICT_EMPTY)]
#[case::dict_bool(dict_with(vec![("key", dict_with(vec![("inner", Value::Boolean(false))]))]), DER_DICT_BOOL)]
#[case::multiple_keys(
    dict_with(vec![
        ("key3", Value::Integer(42i32.into())),
        ("key", Value::Boolean(false)),
        ("key2", Value::Boolean(true)),
    ]),
    DER_MULTIPLE_KEYS
)]
fn matches_apple_der_vectors(#[case] value: Value, #[case] expected: &[u8]) {
    let encoded = der_encode_plist(&value).unwrap();
    assert_eq!(encoded, expected);
    assert_eq!(decode_plist_for_test(&encoded), value);
}

#[rstest]
#[case::int_127(Integer::from(127i64))]
#[case::int_128(Integer::from(128i64))]
#[case::int_neg128(Integer::from(-128i64))]
#[case::int_neg129(Integer::from(-129i64))]
#[case::int_min(Integer::from(i64::MIN))]
#[case::int_max(Integer::from(i64::MAX))]
#[case::uint_max(Integer::from(u64::MAX))]
fn integer_boundary_roundtrip(#[case] int: Integer) {
    let value = dict_with(vec![("n", Value::Integer(int))]);
    let encoded = der_encode_plist(&value).unwrap();
    assert_eq!(decode_plist_for_test(&encoded), value);
}

#[test]
fn long_form_der_lengths_and_deep_nesting_stay_linear() {
    let long_string = "a".repeat(300);
    let mut nested = dict_with(vec![("leaf", Value::String(long_string))]);
    // Nest 40 levels deep: exponential length recomputation would stall here.
    for _ in 0..40 {
        nested = dict_with(vec![("next", nested)]);
    }
    let encoded = der_encode_plist(&nested).unwrap();
    assert!(encoded.len() > 300);
    assert_eq!(decode_plist_for_test(&encoded), nested);
}

#[rstest]
#[case::real(Value::Real(1.5))]
#[case::uid(Value::Uid(Uid::new(1)))]
#[case::date(Value::Date(Date::from(SystemTime::UNIX_EPOCH + Duration::from_secs(10))))]
#[case::data(Value::Data(b"foo".to_vec()))]
fn rejects_unsupported_value_types(#[case] unsupported: Value) {
    let value = dict_with(vec![("k", unsupported)]);
    assert!(matches!(
        der_encode_plist(&value),
        Err(AppleCodesignError::PlistDer(_))
    ));
}

#[test]
fn rejects_non_dictionary_top_level() {
    assert!(matches!(
        der_encode_plist(&Value::Boolean(true)),
        Err(AppleCodesignError::PlistDer(_))
    ));
}
