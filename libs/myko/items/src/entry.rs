//! What one history entry is about and what it did, split so a node that only
//! copies an entry reads the subject and the kind of change and never the
//! value.
//!
//! A [`Subject`] names an entity or an edge, with both ends of an edge in the
//! name. A [`Change`] carries the value as a [`Payload`] of opaque bytes that
//! only a node using the value decodes.

use std::{
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    sync::Arc,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Identity of an entity or edge type: the declaring crate and the type name.
///
/// A declared name borrows a static string, so a generated constant costs
/// nothing; a name read from a journal or a peer is shared. The two compare,
/// order, and hash by their text.
#[derive(Clone)]
pub struct TypeName(Name);

#[derive(Clone)]
enum Name {
    Declared(&'static str),
    Received(Arc<str>),
}

impl TypeName {
    /// Names a type declared in this build.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self(Name::Declared(name))
    }

    /// Names a type read from a journal or a peer.
    #[must_use]
    pub fn received(name: impl Into<Arc<str>>) -> Self {
        Self(Name::Received(name.into()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Name::Declared(name) => name,
            Name::Received(name) => name,
        }
    }
}

impl PartialEq for TypeName {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for TypeName {}

impl PartialOrd for TypeName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TypeName {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for TypeName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for TypeName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), formatter)
    }
}

impl fmt::Display for TypeName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for TypeName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TypeName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Arc::<str>::deserialize(deserializer).map(Self::received)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for TypeName {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        String::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

/// One entity, named by its type and id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct EntityRef {
    pub ty: TypeName,
    pub id: Arc<str>,
}

impl EntityRef {
    #[must_use]
    pub fn new(ty: TypeName, id: impl Into<Arc<str>>) -> Self {
        Self { ty, id: id.into() }
    }
}

/// One edge, named by its type and both ends. Two nodes that connect the same
/// pair with the same edge type name the same edge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EdgeRef {
    pub ty: TypeName,
    pub from: EntityRef,
    pub to: EntityRef,
}

/// What an entry changes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    Entity(EntityRef),
    Edge(EdgeRef),
}

impl Subject {
    /// Returns the entity or edge type.
    #[must_use]
    pub const fn ty(&self) -> &TypeName {
        match self {
            Self::Entity(entity) => &entity.ty,
            Self::Edge(edge) => &edge.ty,
        }
    }
}

/// What an entry did to its subject.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Set { payload: Payload },
    Removed,
}

/// An entity or edge value as the writer encoded it.
///
/// The buffer is shared, so holding, storing, and sending an entry never copy
/// or decode the value. It encodes through [`crate::bytes`]: an array of
/// numbers by default, base64 text or native bytes inside
/// [`crate::bytes::compact`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Payload(Arc<[u8]>);

impl Payload {
    #[must_use]
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self(bytes.into())
    }

    /// The value of something that carries no data.
    #[must_use]
    pub fn empty() -> Self {
        Self(Arc::from([]))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns whether both payloads are the same buffer, not merely equal.
    #[must_use]
    pub fn shares_buffer_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for Payload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Payload({} bytes)", self.0.len())
    }
}

impl Serialize for Payload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::bytes::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for Payload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::bytes::deserialize(deserializer).map(Self::new)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    const ALBUM: TypeName = TypeName::new("photos::Album");

    fn json<T: Serialize>(value: &T) -> String {
        serde_json::to_string(value).unwrap_or_default()
    }

    #[test]
    fn declared_and_received_type_names_are_one_name() {
        let received: Option<TypeName> = serde_json::from_str(r#""photos::Album""#).ok();
        assert_eq!(received.as_ref(), Some(&ALBUM));
        assert_eq!(json(&ALBUM), r#""photos::Album""#);
        let names = HashSet::from([ALBUM]);
        assert!(received.is_some_and(|received| names.contains(&received)));
    }

    #[test]
    fn subject_and_change_put_the_value_last_and_opaque() {
        let subject = Subject::Edge(EdgeRef {
            ty: TypeName::new("photos::InAlbum"),
            from: EntityRef::new(ALBUM, "a"),
            to: EntityRef::new(TypeName::new("photos::Photo"), "p"),
        });
        assert_eq!(
            json(&subject),
            concat!(
                r#"{"edge":{"ty":"photos::InAlbum","#,
                r#""from":{"ty":"photos::Album","id":"a"},"#,
                r#""to":{"ty":"photos::Photo","id":"p"}}}"#
            )
        );
        let change = Change::Set {
            payload: Payload::new(vec![0, 1, 2]),
        };
        assert_eq!(json(&change), r#"{"set":{"payload":[0,1,2]}}"#);
        assert_eq!(
            crate::bytes::compact(|| json(&change)),
            r#"{"set":{"payload":"AAEC"}}"#
        );
        assert_eq!(json(&Change::Removed), r#""removed""#);
    }

    #[test]
    fn payload_decodes_both_forms_to_the_same_bytes() {
        let payload = Payload::new(vec![255, 0, 123]);
        for encoded in [json(&payload), crate::bytes::compact(|| json(&payload))] {
            let decoded: Option<Payload> = serde_json::from_str(&encoded).ok();
            assert_eq!(decoded.as_ref(), Some(&payload), "{encoded}");
        }
    }
}
