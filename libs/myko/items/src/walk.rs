//! What a node asks for: a starting entity and the edge types to follow from
//! it.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    MykoItem,
    edge::{Copies, EdgePreset, MykoEdge},
    entry::{EntityRef, TypeName},
};

/// A starting entity and the edges to follow from it. What the walk reaches,
/// with the edges it follows to get there, is what a copy or a watch brings.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Walk {
    pub start: EntityRef,
    pub follow: Follow,
}

/// Which edge types a walk follows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Follow {
    /// Every edge type whose declared preset copies downward. A type the
    /// following build does not declare is not followed, because only a
    /// declaration says what an edge copies.
    Copying,
    /// Exactly the named edge types, whatever their presets and whether or
    /// not the following build declares them.
    Only(BTreeSet<TypeName>),
}

impl Follow {
    /// Returns whether a walk follows edges of this type.
    #[must_use]
    pub fn follows(&self, edge: &TypeName) -> bool {
        match self {
            Self::Copying => {
                EdgePreset::declared(edge).is_some_and(|preset| preset.copies() == Copies::Downward)
            }
            Self::Only(types) => types.contains(edge),
        }
    }
}

impl Walk {
    /// Walks from one entity along every edge that copies downward.
    #[must_use]
    pub fn from<T: MykoItem>(id: &T::Id) -> Self {
        Self {
            start: EntityRef::new(T::TYPE_NAME, id.as_ref()),
            follow: Follow::Copying,
        }
    }

    /// Narrows the walk to named edge types: the first call replaces "every
    /// copying edge" with `E`, and each further call adds another type.
    #[must_use]
    pub fn only<E: MykoEdge>(mut self) -> Self {
        match &mut self.follow {
            Follow::Copying => self.follow = Follow::Only(BTreeSet::from([E::TYPE])),
            Follow::Only(types) => {
                types.insert(E::TYPE);
            }
        }
        self
    }

    /// Returns whether this walk follows edges of a type.
    #[must_use]
    pub fn follows(&self, edge: &TypeName) -> bool {
        self.follow.follows(edge)
    }
}
