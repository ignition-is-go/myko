//! Opaque byte payloads with two serde forms.
//!
//! Use with `#[serde(with = "myko_items::bytes")]` on a `Vec<u8>` field, or
//! `#[serde(with = "myko_items::bytes::option")]` on an `Option<Vec<u8>>`.
//!
//! By default a field encodes exactly as a derived `Vec<u8>` does, an array of
//! numbers, because digests, signatures, and commitments hash that form and
//! other nodes recompute them. Inside [`compact`], human-readable formats write
//! padded base64 text and binary formats write native bytes; storage and
//! transport encode there. Decoding accepts every form, so stores and peers
//! written before the compact form keep decoding.

use std::{cell::Cell, fmt};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{
    Deserializer, Serializer,
    de::{Error, SeqAccess, Visitor},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// The derived `Vec<u8>` form that hashed and signed bytes are fixed to.
    NumberArray,
    /// Base64 text, or native bytes for binary formats.
    Compact,
}

thread_local! {
    static FORM: Cell<Form> = const { Cell::new(Form::NumberArray) };
}

struct Restore(Form);

impl Drop for Restore {
    fn drop(&mut self) {
        FORM.with(|form| form.set(self.0));
    }
}

/// Runs `encode` with byte fields in the compact form.
///
/// Wrap only encodes whose output is stored or sent and decoded again, never a
/// digest, signature, or commitment preimage.
pub fn compact<R>(encode: impl FnOnce() -> R) -> R {
    let _restore = Restore(FORM.with(|form| form.replace(Form::Compact)));
    encode()
}

/// Serializes bytes as an array of numbers, or compactly inside [`compact`].
///
/// # Errors
///
/// Returns the serializer's error.
pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    match FORM.with(Cell::get) {
        Form::NumberArray => serializer.collect_seq(bytes),
        Form::Compact if serializer.is_human_readable() => {
            serializer.serialize_str(&STANDARD.encode(bytes))
        }
        Form::Compact => serializer.serialize_bytes(bytes),
    }
}

/// Deserializes base64 text, native bytes, or a legacy array of numbers.
///
/// # Errors
///
/// Returns an error when the input is none of the accepted forms.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    deserializer.deserialize_any(BytesVisitor)
}

struct BytesVisitor;

impl<'de> Visitor<'de> for BytesVisitor {
    type Value = Vec<u8>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("base64 text, bytes, or an array of byte values")
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
        STANDARD.decode(value).map_err(E::custom)
    }

    fn visit_bytes<E: Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        Ok(value.to_vec())
    }

    fn visit_byte_buf<E: Error>(self, value: Vec<u8>) -> Result<Self::Value, E> {
        Ok(value)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(byte) = seq.next_element::<u8>()? {
            bytes.push(byte);
        }
        Ok(bytes)
    }
}

/// The same encoding for `Option<Vec<u8>>`; `None` stays `null`.
pub mod option {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Serializes `Some` through [`super::serialize`] and `None` as unit.
    ///
    /// # Errors
    ///
    /// Returns the serializer's error.
    pub fn serialize<S: Serializer>(
        bytes: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(bytes) => serializer.serialize_some(&Encoded(bytes)),
            None => serializer.serialize_none(),
        }
    }

    /// Deserializes `null` or any form [`super::deserialize`] accepts.
    ///
    /// # Errors
    ///
    /// Returns an error when a present value is not an accepted byte form.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        Ok(Option::<Decoded>::deserialize(deserializer)?.map(|decoded| decoded.0))
    }

    struct Encoded<'a>(&'a [u8]);

    impl serde::Serialize for Encoded<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            super::serialize(self.0, serializer)
        }
    }

    struct Decoded(Vec<u8>);

    impl<'de> Deserialize<'de> for Decoded {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            super::deserialize(deserializer).map(Decoded)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize, de::DeserializeOwned};

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Body {
        #[serde(with = "super")]
        payload: Vec<u8>,
        #[serde(with = "super::option")]
        result: Option<Vec<u8>>,
    }

    #[derive(Serialize)]
    struct DerivedBody {
        payload: Vec<u8>,
        result: Option<Vec<u8>>,
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|index| u8::try_from(index % 251).unwrap_or(0)).collect()
    }

    fn encode<T: Serialize>(value: &T) -> String {
        let encoded = serde_json::to_string(value);
        assert!(encoded.is_ok(), "value encodes as JSON: {encoded:?}");
        encoded.unwrap_or_default()
    }

    fn encode_compact<T: Serialize>(value: &T) -> String {
        super::compact(|| encode(value))
    }

    fn decode<T: DeserializeOwned>(encoded: &str) -> Option<T> {
        let decoded = serde_json::from_str(encoded);
        assert!(decoded.is_ok(), "decode failed: {:?}", decoded.as_ref().err());
        decoded.ok()
    }

    fn mutation(len: usize) -> crate::ItemMutation {
        crate::ItemMutation {
            service_id: "service".to_owned(),
            item_type: "item".to_owned(),
            item_id: "id".to_owned(),
            schema_version: 1,
            roots_scope: false,
            belongs_to: None,
            scope_id: None,
            operation: crate::MutationOperation::Set,
            payload: Some(sample(len)),
        }
    }

    #[test]
    fn default_form_is_byte_identical_to_a_derived_vec() {
        for (payload, result) in [
            (sample(0), None),
            (sample(5), Some(sample(3))),
            (sample(300), Some(Vec::new())),
        ] {
            let derived = encode(&DerivedBody {
                payload: payload.clone(),
                result: result.clone(),
            });
            assert_eq!(encode(&Body { payload, result }), derived);
        }
    }

    #[test]
    fn compact_form_is_base64_and_scoped_to_the_call() {
        let body = Body {
            payload: vec![0, 1, 2],
            result: None,
        };
        assert_eq!(encode_compact(&body), r#"{"payload":"AAEC","result":null}"#);
        assert_eq!(encode(&body), r#"{"payload":[0,1,2],"result":null}"#);
    }

    #[test]
    fn compact_form_round_trips() {
        for len in [0, 1, 2, 3, 4, 255, 4096] {
            let body = Body {
                payload: sample(len),
                result: Some(sample(len + 1)),
            };
            assert_eq!(decode::<Body>(&encode_compact(&body)), Some(body), "length {len}");
        }
    }

    #[test]
    fn decodes_number_array_form_written_before_compact_encoding() {
        let derived = DerivedBody {
            payload: vec![0, 1, 127, 128, 255],
            result: Some(vec![9, 8, 7]),
        };
        let decoded = decode::<Body>(&encode(&derived));
        assert_eq!(decoded.as_ref().map(|body| &body.payload), Some(&derived.payload));
        assert_eq!(decoded.and_then(|body| body.result), derived.result);
    }

    #[test]
    fn rejects_malformed_byte_values() {
        assert!(serde_json::from_str::<Body>(r#"{"payload":[256],"result":null}"#).is_err());
        assert!(serde_json::from_str::<Body>(r#"{"payload":"not base64!","result":null}"#).is_err());
    }

    #[test]
    fn compact_item_mutation_stays_within_four_thirds_of_its_payload() {
        const LEN: usize = 64 * 1024;
        let mutation = mutation(LEN);
        let encoded = encode_compact(&mutation);
        // NOTE(ts): base64 is 4/3 of the input; the number array is ~3.6x.
        let bound = LEN * 4 / 3 + 512;
        assert!(encoded.len() <= bound, "{} bytes exceeds {bound}", encoded.len());
        assert!(encode(&mutation).len() > LEN * 3, "default form stays the number array");
        assert_eq!(decode::<crate::ItemMutation>(&encoded), Some(mutation.clone()));
        assert_eq!(decode::<crate::ItemMutation>(&encode(&mutation)), Some(mutation));
    }
}
