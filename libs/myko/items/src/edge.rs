//! A typed relationship between two entities.
//!
//! An application declares an edge type, its two ends, a preset, and the data
//! the relationship carries, if any. The engine owns the ends, the identity
//! and the history: an edge is named by its type and both ends, so two nodes
//! that connect the same pair write to the same edge.

use std::{collections::HashMap, fmt, sync::LazyLock};

use crate::{
    MykoItem,
    entry::{EdgeRef, EntityRef, Payload, TypeName},
};

/// What an edge type means for the entity it leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EdgePreset {
    /// The child has at most one parent. Removing the parent removes the
    /// child, and a copy of the parent brings the child.
    Contains,
    /// Many to many. Removing either end removes only the edge, and a copy of
    /// the source brings the member.
    Member,
    /// A pointer. It copies nothing and carries no authority.
    Refers,
}

/// What following an edge of a preset copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copies {
    Downward,
    Nothing,
}

impl EdgePreset {
    /// Returns what a copy of the source end brings along this edge.
    #[must_use]
    pub const fn copies(self) -> Copies {
        match self {
            Self::Contains | Self::Member => Copies::Downward,
            Self::Refers => Copies::Nothing,
        }
    }

    /// Returns the preset this build declared for an edge type, or `None` for
    /// a type this build does not declare.
    #[must_use]
    pub fn declared(ty: &TypeName) -> Option<Self> {
        static DECLARED: LazyLock<HashMap<&'static TypeName, EdgePreset>> = LazyLock::new(|| {
            inventory::iter::<EdgeDeclaration>()
                .map(|edge| (&edge.ty, edge.preset))
                .collect()
        });
        DECLARED.get(ty).copied()
    }
}

/// An edge type declared with `#[myko_edge(From => To, preset)]`.
///
/// The type is the edge's payload. A unit struct carries none, and its edges
/// are written and read without encoding or decoding anything.
pub trait MykoEdge: Clone + fmt::Debug + PartialEq + Send + Sync + 'static {
    type From: MykoItem;
    type To: MykoItem;

    /// Identity of this edge type: the declaring crate and the type name,
    /// unless the declaration pins another.
    const TYPE: TypeName;
    const PRESET: EdgePreset;

    /// Encodes what the relationship carries.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload cannot be encoded.
    fn to_payload(&self) -> Result<Payload, serde_json::Error>;

    /// Decodes what the relationship carries.
    ///
    /// # Errors
    ///
    /// Returns an error when the bytes are not this type's payload.
    fn from_payload(payload: &Payload) -> Result<Self, serde_json::Error>;
}

impl EdgeRef {
    /// Names the edge of type `E` between two entities.
    #[must_use]
    pub fn of<E: MykoEdge>(from: &<E::From as MykoItem>::Id, to: &<E::To as MykoItem>::Id) -> Self {
        Self {
            ty: E::TYPE,
            from: EntityRef::new(<E::From as MykoItem>::TYPE_NAME, from.as_ref()),
            to: EntityRef::new(<E::To as MykoItem>::TYPE_NAME, to.as_ref()),
        }
    }
}

/// One edge as an application reads it: both ends and what it carries.
pub struct EdgeRow<E: MykoEdge> {
    pub from: <E::From as MykoItem>::Id,
    pub to: <E::To as MykoItem>::Id,
    pub payload: E,
}

impl<E: MykoEdge> EdgeRow<E> {
    /// Builds the row of an edge from the ids its name carries.
    #[must_use]
    pub fn new(from: &str, to: &str, payload: E) -> Self {
        Self {
            from: id_of::<E::From>(from),
            to: id_of::<E::To>(to),
            payload,
        }
    }
}

fn id_of<T: MykoItem>(id: &str) -> T::Id {
    <T::Id as From<String>>::from(id.to_owned())
}

impl<E: MykoEdge> Clone for EdgeRow<E> {
    fn clone(&self) -> Self {
        Self {
            from: self.from.clone(),
            to: self.to.clone(),
            payload: self.payload.clone(),
        }
    }
}

impl<E: MykoEdge> PartialEq for EdgeRow<E> {
    fn eq(&self, other: &Self) -> bool {
        self.from == other.from && self.to == other.to && self.payload == other.payload
    }
}

impl<E: MykoEdge> fmt::Debug for EdgeRow<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EdgeRow")
            .field("from", &self.from)
            .field("to", &self.to)
            .field("payload", &self.payload)
            .finish()
    }
}

/// The entity type at one end of a declared edge type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndType {
    /// Every edge of the type has an entity of this type at this end.
    Of(TypeName),
    /// The end is named when the edge is written, as the anchor of a work
    /// offer is.
    Any,
}

/// One edge type this build declares, collected from every linked crate.
#[derive(Debug)]
pub struct EdgeDeclaration {
    pub ty: TypeName,
    pub preset: EdgePreset,
    pub from: EndType,
    pub to: EndType,
}

impl EdgeDeclaration {
    #[doc(hidden)]
    #[must_use]
    pub const fn of<E: MykoEdge>() -> Self {
        Self {
            ty: E::TYPE,
            preset: E::PRESET,
            from: EndType::Of(<E::From as MykoItem>::TYPE_NAME),
            to: EndType::Of(<E::To as MykoItem>::TYPE_NAME),
        }
    }

    /// Returns every edge type this build declares.
    pub fn all() -> impl Iterator<Item = &'static Self> {
        inventory::iter::<Self>()
    }
}

inventory::collect!(EdgeDeclaration);
