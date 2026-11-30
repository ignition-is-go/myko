//! How a node comes to act for a principal, and what follows from it.
//!
//! A node carries at most one [`Slip`]. It gets one in one of the ways that
//! implement [`Establish`]: it creates a principal, or a node that already
//! acts for one vouches for it. A sign-in provider is a third way, and
//! implements the same trait.
//!
//! A node that carries a slip follows its principal's own list on every
//! linked peer: the principal, what it owns, its nodes and their presences,
//! and the notices of what it was given. It copies a thing in full only when
//! it watches it.

use std::{collections::BTreeSet, sync::LazyLock};

use myko::{
    CommandContext, CommandError, CommandHandler,
    entities::{
        node::{Node, NodeKey},
        principal::{
            Established, LocalNodeKey, OWNS, Principal, PrincipalId, SLIP_FOR, Slip, SlipId,
            SlipStanding, owner_edge,
        },
    },
    myko_command,
};
use myko_federation::{
    Follow, MykoEdge, MykoItem, PermissionRole, PresentedSlip, Walk,
    entry::{EdgeRef, EntityRef},
};

use crate::{
    describe::PresenceOf,
    peer_id,
    walks::{GIVEN, LinkedPeer, LinkedPeerId, settle},
};

/// The edges a principal's own list follows.
static OWN_LIST: LazyLock<Follow> =
    LazyLock::new(|| Follow::Only(BTreeSet::from([OWNS, PresenceOf::TYPE, GIVEN])));

fn principal_ref(principal: &PrincipalId) -> EntityRef {
    EntityRef::new(Principal::TYPE_NAME, principal.as_ref())
}

/// The walk that copies a principal's own list.
///
/// It reaches the principal, the record of each top-level thing it owns, its
/// slips, its nodes with their presences, and the notices of what it was
/// given. It copies nothing a thing contains.
#[must_use]
pub fn principal_walk(principal: &PrincipalId) -> Walk {
    Walk {
        start: principal_ref(principal),
        follow: OWN_LIST.clone(),
    }
}

/// Whether a walk is some principal's own list, and whose.
pub fn is_own_list(walk: &Walk, principal: &PrincipalId) -> bool {
    walk.follow == *OWN_LIST && walk.start == principal_ref(principal)
}

/// The edges a slip is read along.
static SLIP_AND_WHOM: LazyLock<Follow> = LazyLock::new(|| Follow::Only(BTreeSet::from([SLIP_FOR])));

fn slip_ref(node: &NodeKey) -> EntityRef {
    EntityRef::new(Slip::TYPE_NAME, node.as_ref())
}

/// The walk that copies one node's slip and whom it is for.
///
/// It reaches the slip written for the node and the record of the principal
/// it names, and nothing else. A node watches its own to be told when another
/// node vouches for it, and follows each linked node's to know whom that node
/// acts for.
#[must_use]
pub fn slip_walk(node: &NodeKey) -> Walk {
    Walk {
        start: slip_ref(node),
        follow: SLIP_AND_WHOM.clone(),
    }
}

/// Whether a walk is the one that copies one node's slip.
pub fn is_slip_walk(walk: &Walk, node: &NodeKey) -> bool {
    walk.follow == *SLIP_AND_WHOM && walk.start == slip_ref(node)
}

/// The slip a node shows the peers it asks, from the one it carries.
#[must_use]
pub fn presented(slip: &Slip) -> Option<PresentedSlip> {
    slip.acting_for().map(|principal| PresentedSlip {
        principal: myko_federation::PrincipalId::new(principal.as_ref()),
        role: slip.role,
    })
}

/// What a slip says, before it is written.
pub struct SlipTerms {
    pub node: NodeKey,
    pub principal: PrincipalId,
    pub role: PermissionRole,
    pub established: Established,
}

/// One way of establishing that a node acts for a principal.
///
/// A way decides the terms from what this node holds and whatever proof it
/// takes; [`establish`] writes the slip. Creating a principal and vouching
/// are the two built here.
pub trait Establish {
    /// # Errors
    ///
    /// Returns an error when this way does not allow the slip.
    fn terms(&self, context: &CommandContext) -> Result<SlipTerms, CommandError>;
}

fn own_key(context: &CommandContext) -> Result<NodeKey, CommandError> {
    context
        .resource::<LocalNodeKey>()
        .map(|key| key.0.clone())
        .map_err(|_| CommandError::reject("this node has no transport key"))
}

/// The slip this node carries, which must allow everything.
fn full_slip(context: &CommandContext, to: &str) -> Result<std::sync::Arc<Slip>, CommandError> {
    match context.slip()? {
        Some(slip) if slip.role == PermissionRole::Full => Ok(slip),
        Some(_) => Err(CommandError::reject(format!(
            "this node's slip only views, so it cannot {to}"
        ))),
        None => Err(CommandError::reject(format!(
            "this node acts for no principal, so it cannot {to}"
        ))),
    }
}

/// Writes the slip a way of establishing allows, inside its principal, with
/// the node it names.
///
/// # Errors
///
/// Returns an error when the way refuses, or when the node already carries a
/// slip for another principal: a node carries at most one.
pub fn establish(context: &CommandContext, way: &impl Establish) -> Result<Slip, CommandError> {
    let terms = way.terms(context)?;
    let id = SlipId::from(terms.node.as_ref());
    if let Some(carried) = context.get::<Slip>(&id)?
        && carried
            .acting_for()
            .is_some_and(|principal| *principal != terms.principal)
    {
        return Err(CommandError::reject(
            "that node already carries a slip for another principal",
        ));
    }
    for owned in [
        slip_ref(&terms.node),
        EntityRef::new(Node::TYPE_NAME, terms.node.as_ref()),
    ] {
        context.connect_named(owner_edge(&terms.principal, owned))?;
    }
    context.connect_named(EdgeRef {
        ty: SLIP_FOR,
        from: slip_ref(&terms.node),
        to: principal_ref(&terms.principal),
    })?;
    settle(
        context,
        Slip {
            id,
            principal: terms.principal,
            role: terms.role,
            standing: SlipStanding::Held,
            established: terms.established,
        },
    )
}

/// Creates a principal on a node that carries no slip, and gives the node a
/// slip for it that allows everything. This is how the first node of a
/// person, a family or a company starts.
#[myko_command(Slip)]
pub struct CreatePrincipal {
    pub principal: PrincipalId,
    pub name: String,
    pub label: Option<String>,
}

impl Establish for CreatePrincipal {
    fn terms(&self, context: &CommandContext) -> Result<SlipTerms, CommandError> {
        if context.slip()?.is_some() {
            return Err(CommandError::reject(
                "this node already acts for a principal",
            ));
        }
        Ok(SlipTerms {
            node: own_key(context)?,
            principal: self.principal.clone(),
            role: PermissionRole::Full,
            established: Established::Created,
        })
    }
}

impl CommandHandler for CreatePrincipal {
    fn execute(self, context: CommandContext) -> Result<Slip, CommandError> {
        let name = self.name.trim().to_owned();
        if name.is_empty() {
            return Err(CommandError::reject("a principal's name must not be empty"));
        }
        let slip = establish(&context, &self)?;
        settle(
            &context,
            Principal {
                id: self.principal,
                name,
                label: self.label,
            },
        )?;
        Ok(slip)
    }
}

/// Gives a linked node a slip for the principal this node acts for. The node
/// takes it when it watches its own [`slip_walk`].
#[myko_command(Slip)]
pub struct Vouch {
    pub node: NodeKey,
    pub role: PermissionRole,
}

impl Establish for Vouch {
    fn terms(&self, context: &CommandContext) -> Result<SlipTerms, CommandError> {
        let own = full_slip(context, "vouch for a node")?;
        let linked = self
            .node
            .as_ref()
            .parse()
            .ok()
            .map(|endpoint| LinkedPeerId::from(peer_id(endpoint).as_ref()));
        if !matches!(linked, Some(linked) if context.get::<LinkedPeer>(&linked)?.is_some()) {
            return Err(CommandError::reject("this node is not linked to that node"));
        }
        Ok(SlipTerms {
            node: self.node.clone(),
            principal: own.principal.clone(),
            role: self.role,
            established: Established::Vouched { by: own.node() },
        })
    }
}

impl CommandHandler for Vouch {
    fn execute(self, context: CommandContext) -> Result<Slip, CommandError> {
        establish(&context, &self)
    }
}

/// Removes a node's slip for the principal this node acts for, this node's
/// own included. The record stays and says so. What the node copied stays on
/// it.
#[myko_command]
pub struct RemoveSlip {
    pub node: NodeKey,
}

impl CommandHandler for RemoveSlip {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let own = full_slip(&context, "remove a slip")?;
        let Some(slip) = context.get::<Slip>(&SlipId::from(self.node.as_ref()))? else {
            return Err(CommandError::reject("no slip names that node"));
        };
        if slip.principal != own.principal {
            return Err(CommandError::reject(
                "that node's slip names another principal",
            ));
        }
        settle(
            &context,
            Slip {
                standing: SlipStanding::Removed,
                ..slip.as_ref().clone()
            },
        )
        .map(drop)
    }
}

/// Makes the principal this node acts for the owner of things that have
/// none, such as what a node made before it acted for anyone.
#[myko_command]
pub struct Adopt {
    pub things: Vec<EntityRef>,
}

impl CommandHandler for Adopt {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let own = full_slip(&context, "adopt a thing")?;
        for thing in self.things {
            context.connect_named(owner_edge(&own.principal, thing))?;
        }
        Ok(())
    }
}
