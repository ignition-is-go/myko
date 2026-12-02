//! Large bytes an entity names by their content address, kept outside the log.
//!
//! An entity field of type [`Blob`] holds the hash, size and media type of
//! its bytes, never the bytes. The entity travels and keeps its history like
//! any other; a node fetches the bytes from a node allowed to serve them by
//! asking for the field of the entity, never for a hash.

use std::{fmt, marker::PhantomData, str::FromStr};

use myko_macros::myko_subtype;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The BLAKE3 hash of a blob's bytes: its key in every store, on every node.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobHash([u8; 32]);

impl BlobHash {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for BlobHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl fmt::Debug for BlobHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BlobHash({self})")
    }
}

/// Why text is not a blob hash.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a blob hash is 64 lowercase hex digits")]
pub struct NotABlobHash;

impl FromStr for BlobHash {
    type Err = NotABlobHash;

    fn from_str(text: &str) -> Result<Self, NotABlobHash> {
        let lowercase_hex = text.len() == 64
            && text
                .bytes()
                .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'));
        if !lowercase_hex {
            return Err(NotABlobHash);
        }
        let mut bytes = [0_u8; 32];
        for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().chunks(2)) {
            let pair = std::str::from_utf8(pair).map_err(|_| NotABlobHash)?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| NotABlobHash)?;
        }
        Ok(Self(bytes))
    }
}

impl Serialize for BlobHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for BlobHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for BlobHash {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "BlobHash".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": "string", "pattern": "^[0-9a-f]{64}$" })
    }
}

/// Bytes an entity names: their content address, how many there are, and
/// what kind they are. Equal bytes are one blob wherever they are named.
#[myko_subtype(derive(Eq, Hash))]
#[serde(deny_unknown_fields)]
pub struct Blob {
    #[ts(type = "string")]
    pub blake3: BlobHash,
    pub size: u64,
    /// The media type, such as `image/jpeg`.
    pub media_type: String,
}

impl Blob {
    /// The blob a field holds in an entity's stored value, or `None` when the
    /// value has no such field or the field is not a blob.
    #[must_use]
    pub fn in_field(value: &[u8], field: &str) -> Option<Self> {
        let serde_json::Value::Object(mut fields) =
            serde_json::from_slice::<serde_json::Value>(value).ok()?
        else {
            return None;
        };
        serde_json::from_value(fields.remove(field)?).ok()
    }

    /// Every top-level field of a stored value that holds a blob, by the
    /// name it is stored under.
    #[must_use]
    pub fn fields_in(value: &[u8]) -> Vec<(String, Self)> {
        // NOTE(ts): most values hold no blob, and the key is in every blob's
        // text, so most values are never parsed.
        if !contains(value, BLAKE3_KEY) {
            return Vec::new();
        }
        let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice(value) else {
            return Vec::new();
        };
        fields
            .into_iter()
            .filter_map(|(name, field)| Some((name, serde_json::from_value(field).ok()?)))
            .collect()
    }
}

/// How a blob's hash is written in a stored value.
const BLAKE3_KEY: &[u8] = b"\"blake3\"";

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// A field of entity type `T` that holds a [`Blob`]: the name it is stored
/// under and how to read it from a value.
///
/// `#[myko_item]` declares one as an associated constant for every field
/// marked `#[blob]`, named after the field in capitals, such as
/// `Photo::ORIGINAL`.
pub struct BlobField<T> {
    name: &'static str,
    get: fn(&T) -> &Blob,
    item: PhantomData<fn() -> T>,
}

impl<T> BlobField<T> {
    #[doc(hidden)]
    #[must_use]
    pub const fn new(name: &'static str, get: fn(&T) -> &Blob) -> Self {
        Self {
            name,
            get,
            item: PhantomData,
        }
    }

    /// The name the field is stored under.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The blob the field holds in `item`.
    #[must_use]
    pub fn of<'a>(&self, item: &'a T) -> &'a Blob {
        (self.get)(item)
    }
}

impl<T> Clone for BlobField<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for BlobField<T> {}

impl<T> fmt::Debug for BlobField<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("BlobField")
            .field(&self.name)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(fill: u8) -> Blob {
        Blob {
            blake3: BlobHash::from_bytes([fill; 32]),
            size: 3,
            media_type: "image/jpeg".to_owned(),
        }
    }

    #[test]
    fn a_hash_reads_back_as_written() {
        let hash = BlobHash::from_bytes([0xab; 32]);
        assert_eq!(hash.to_string().parse::<BlobHash>(), Ok(hash));
        assert_eq!("AB".repeat(32).parse::<BlobHash>(), Err(NotABlobHash));
    }

    #[test]
    fn the_blob_fields_of_a_stored_value_are_found_by_name() -> Result<(), serde_json::Error> {
        let value = serde_json::to_vec(&serde_json::json!({
            "caption": "x",
            "original": blob(1),
            "lookalike": {"blake3": "nope", "size": 1, "mediaType": "a"},
        }))?;
        assert_eq!(Blob::in_field(&value, "original"), Some(blob(1)));
        assert_eq!(Blob::in_field(&value, "caption"), None);
        assert_eq!(Blob::fields_in(&value), [("original".to_owned(), blob(1))]);
        assert!(Blob::fields_in(br#"{"caption":"x"}"#).is_empty());
        Ok(())
    }
}
