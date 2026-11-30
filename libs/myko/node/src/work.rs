//! Work: nothing has a home node, and any node holding a copy may do what is
//! missing.
//!
//! A node offers a resource on an anchor, at a cost. Every holder orders the
//! offers on an item's anchor into the same line. The first in line claims
//! the item and does it; the next steps in when no claim appears, or when a
//! claim it saw has gone unanswered for too long by its own clock. An offer
//! is contained by its anchor and a claim by its item, so both travel with
//! any walk that copies them.

use std::sync::Arc;

use myko::{CommandContext, CommandError, CommandHandler, TypeName, myko_command, myko_item};
use myko_federation::{
    EdgeDeclaration, EdgePreset, EndType, NodeId,
    entry::{EdgeRef, EntityRef},
};
use myko_items::MykoItem;

use crate::walks::settle;

mod board;
mod runner;

pub use board::WorkPace;
pub use runner::{WorkContext, WorkError, WorkRunner, WorkTally, start};

/// A node's standing offer to do one kind of work for what an anchor holds,
/// with one resource, at a cost.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct WorkOffer {
    /// The entity that contains this offer.
    pub anchor: EntityRef,
    pub node: NodeId,
    pub work: TypeName,
    pub resource: Arc<str>,
    pub cost: u32,
}

/// The latest claim on one item for one kind of work. A claim says who took
/// the item up; it stops nobody, and a later claim replaces it.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct WorkClaim {
    pub work: TypeName,
    /// The entity that contains this claim.
    pub item: EntityRef,
    pub node: NodeId,
    pub resource: Arc<str>,
}

/// The edge from an anchor to each offer made on it.
pub const OFFERED_ON: TypeName = TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::OfferedOn"));

/// The edge from an item to the claim on it.
pub const CLAIMED_ON: TypeName = TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::ClaimedOn"));

myko_items::inventory::submit! {
    EdgeDeclaration {
        ty: OFFERED_ON,
        preset: EdgePreset::Contains,
        from: EndType::Any,
        to: EndType::Of(WorkOffer::TYPE_NAME),
    }
}

myko_items::inventory::submit! {
    EdgeDeclaration {
        ty: CLAIMED_ON,
        preset: EdgePreset::Contains,
        from: EndType::Any,
        to: EndType::Of(WorkClaim::TYPE_NAME),
    }
}

/// Offers this node's resource for one kind of work on what an anchor holds.
/// Offering again with another cost replaces the offer.
#[myko_command(WorkOffer)]
pub struct OfferWork {
    pub anchor: EntityRef,
    pub work: TypeName,
    pub resource: Arc<str>,
    pub cost: u32,
}

/// Records that this node took an item up.
#[myko_command(WorkClaim)]
pub struct ClaimWork {
    pub work: TypeName,
    pub item: EntityRef,
    pub resource: Arc<str>,
}

fn derived_id<K: serde::Serialize>(key: &K) -> Result<String, CommandError> {
    serde_json::to_string(key).map_err(|error| CommandError::reject(error.to_string()))
}

/// Names the one claim an item has for a kind of work, so a second claim
/// replaces the first instead of standing beside it.
pub fn claim_id(work: &TypeName, item: &EntityRef) -> Result<WorkClaimId, serde_json::Error> {
    serde_json::to_string(&(work, item)).map(WorkClaimId::from)
}

impl CommandHandler for OfferWork {
    fn execute(self, context: CommandContext) -> Result<WorkOffer, CommandError> {
        let node = context.node_id();
        let id = WorkOfferId::from(derived_id(&(
            &self.anchor,
            &self.work,
            node,
            &self.resource,
        ))?);
        context.connect_named(EdgeRef {
            ty: OFFERED_ON,
            from: self.anchor.clone(),
            to: EntityRef::new(WorkOffer::TYPE_NAME, id.as_ref()),
        })?;
        settle(
            &context,
            WorkOffer {
                id,
                anchor: self.anchor,
                node,
                work: self.work,
                resource: self.resource,
                cost: self.cost,
            },
        )
    }
}

impl CommandHandler for ClaimWork {
    fn execute(self, context: CommandContext) -> Result<WorkClaim, CommandError> {
        let id = claim_id(&self.work, &self.item)
            .map_err(|error| CommandError::reject(error.to_string()))?;
        context.connect_named(EdgeRef {
            ty: CLAIMED_ON,
            from: self.item.clone(),
            to: EntityRef::new(WorkClaim::TYPE_NAME, id.as_ref()),
        })?;
        settle(
            &context,
            WorkClaim {
                id,
                work: self.work,
                item: self.item,
                node: context.node_id(),
                resource: self.resource,
            },
        )
    }
}
