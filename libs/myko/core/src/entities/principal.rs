//! Principals, the slips nodes carry for them, and the owner edge.
//!
//! A [`Principal`] is anything that can own, be given something, or be acted
//! for. It has no kind. A node is not a principal: it acts for at most one
//! through a [`Slip`], and every top-level thing has exactly one owner, named
//! by an [`OWNS`] edge from the principal.

#[cfg(not(target_arch = "wasm32"))]
use myko_federation::{EdgeDeclaration, EdgePreset, EndType};
use myko_federation::{
    MykoItem, PermissionRole, TypeName,
    entry::{EdgeRef, EntityRef},
};
use serde::{Deserialize, Serialize};

use crate::{entities::node::NodeKey, myko_item};

/// Anything that can own, be given something, or be acted for: a person, a
/// family, a company. Nothing reads `label`; it is what a screen calls it.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct Principal {
    pub name: String,
    pub label: Option<String>,
}

/// Whether a slip stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SlipStanding {
    Held,
    /// The slip was removed. The record stays and says so, which is how the
    /// node it named and every other holder hear of it.
    Removed,
}

/// How a node came to act for its principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Established {
    /// The node created the principal.
    Created,
    /// A node that already acted for the principal vouched for this one.
    Vouched { by: NodeKey },
}

/// Says that a node's key acts for a principal, within a permission role.
///
/// Its id is the node's key, so a node has at most one. Nothing signs it:
/// `established` records what the writer said, and no holder can check it.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct Slip {
    pub principal: PrincipalId,
    pub role: PermissionRole,
    pub standing: SlipStanding,
    pub established: Established,
}

impl Slip {
    /// The node this slip is for.
    #[must_use]
    pub fn node(&self) -> NodeKey {
        NodeKey::from(self.id.as_ref())
    }

    /// The principal the slip's node acts for, while the slip stands.
    #[must_use]
    pub const fn acting_for(&self) -> Option<&PrincipalId> {
        match self.standing {
            SlipStanding::Held => Some(&self.principal),
            SlipStanding::Removed => None,
        }
    }
}

/// The edge from a principal to each top-level thing it owns, its slips and
/// its nodes among them.
///
/// It contains, so a thing has one owner, and a walk from the principal along
/// copying edges reaches everything the principal owns.
pub const OWNS: TypeName = TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::Owns"));

// NOTE(ts): a browser build declares no edges: it pays for no inventory
// constructors and follows no walks.
#[cfg(not(target_arch = "wasm32"))]
crate::inventory::submit! {
    EdgeDeclaration {
        ty: OWNS,
        preset: EdgePreset::Contains,
        from: EndType::Of(Principal::TYPE_NAME),
        to: EndType::Any,
    }
}

/// The edge from a slip to the principal it names. It points and copies
/// nothing, so a slip is read with whom it is for and nothing that principal
/// owns.
pub const SLIP_FOR: TypeName = TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::SlipFor"));

#[cfg(not(target_arch = "wasm32"))]
crate::inventory::submit! {
    EdgeDeclaration {
        ty: SLIP_FOR,
        preset: EdgePreset::Refers,
        from: EndType::Of(Slip::TYPE_NAME),
        to: EndType::Of(Principal::TYPE_NAME),
    }
}

/// Names the owner edge from a principal to a thing.
#[must_use]
pub fn owner_edge(owner: &PrincipalId, thing: EntityRef) -> EdgeRef {
    EdgeRef {
        ty: OWNS,
        from: EntityRef::new(Principal::TYPE_NAME, owner.as_ref()),
        to: thing,
    }
}

/// The key of the node a command runs on, where a transport gave it one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNodeKey(pub NodeKey);

/// Who owns a thing a command just made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    Owned(PrincipalId),
    /// The node carries no slip, so the thing has no owner and no other node
    /// is served it. The first principal the node acts for can adopt it.
    Ownerless,
}

#[cfg(not(target_arch = "wasm32"))]
impl crate::CommandContext {
    /// The slip this node carries, if one stands.
    ///
    /// # Errors
    ///
    /// Returns an error when the node's state cannot be read.
    pub fn slip(&self) -> Result<Option<std::sync::Arc<Slip>>, crate::CommandError> {
        let Ok(node) = self.resource::<LocalNodeKey>() else {
            return Ok(None);
        };
        Ok(self
            .get::<Slip>(&SlipId::from(node.0.as_ref()))?
            .filter(|slip| slip.acting_for().is_some()))
    }

    /// Makes the principal this node acts for the owner of a top-level
    /// entity. Call it once, in the command that creates the entity; a thing
    /// created inside another takes its container's owner and needs no call.
    ///
    /// # Errors
    ///
    /// Returns an error when another principal already owns the entity.
    pub fn own<T: MykoItem>(&self, id: &T::Id) -> Result<Ownership, crate::CommandError> {
        let Some(slip) = self.slip()? else {
            return Ok(Ownership::Ownerless);
        };
        self.connect_named(owner_edge(
            &slip.principal,
            EntityRef::new(T::TYPE_NAME, id.as_ref()),
        ))?;
        Ok(Ownership::Owned(slip.principal.clone()))
    }
}
