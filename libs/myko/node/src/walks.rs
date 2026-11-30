//! What this node watches, where it looks for it, and whom it serves.
//!
//! A watch names a walk to keep a copy of. A link names a place that may hold
//! things. Neither copies anything alone: the node follows every watched walk
//! on every linked peer. Watches and links are this node's own settings:
//! entities no edge leads to, so no walk from anything else reaches them.
//!
//! A grant lets one principal follow a walk from one starting entity. The
//! start contains it, so it travels with every copy of the start, and every
//! node that holds the start knows whom to serve it to.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use myko::entities::node::{NodeConnection, NodeKey};
use myko::{CommandContext, CommandError, CommandHandler, TypeName, myko_command, myko_item};
use myko_federation::{
    EdgeDeclaration, EdgePreset, EndType, EntityStore, LogPosition, NodeHandle, NodeId,
    PrincipalId, ReplicationCursorStore, Subject, Walk, WalkAccess, WalkGate,
    entry::{Change, EdgeRef, EntityRef},
};
use myko_iroh::{
    EndpointAddr, EndpointId, IrohReplicator, NativePeerReference, WalkLinkState, WalkSync,
    WalkSyncStatus,
};
use myko_items::{MykoItem, walk::Follow};
use serde::{Deserialize, Serialize};
use tokio::{sync::Notify, task::JoinHandle};

use crate::{
    NodeError, PeerId,
    describe::{description, node_key},
    peer_id,
};

/// A walk this node keeps a copy of.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct WatchedWalk {
    pub walk: Walk,
}

/// A place that may hold things this node watches.
#[myko_item(filters = false, deletes = false)]
pub struct LinkedPeer {
    #[cfg_attr(
        feature = "schema",
        schemars(schema_with = "myko_iroh::schema::endpoint_addr_schema")
    )]
    pub endpoint: EndpointAddr,
    /// The history expected behind the endpoint.
    pub source_node: NodeId,
}

impl Eq for LinkedPeer {}

/// What a grant lets its grantee do with what a walk from the start reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
#[serde(rename_all = "snake_case")]
pub enum Share {
    /// Keep a copy and see it change. A node whose principal may only watch
    /// serves the start to nobody, so what it changes in its copy stays on
    /// it.
    Watch,
    /// Keep a copy and serve it to every principal a held grant names, which
    /// is how this principal's changes reach the others. No node checks who
    /// wrote an entry it is sent, so only the grantee's own node keeps it to
    /// this.
    Change,
}

/// Whether a grant stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    Given(Share),
    /// The grant was taken back. It stays inside its start saying so, which
    /// is how every other holder of the start hears of it.
    TakenBack,
}

/// Lets one principal follow a walk from one starting entity along edges that
/// copy downward, on every node that holds the grant.
///
/// The start contains its grants through [`GRANTED_ON`], so a walk that
/// reaches the start copies them, and a walk from a grant reaches only the
/// grant.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct EntityGrant {
    /// The entity that contains this grant.
    pub start: EntityRef,
    pub grantee: PrincipalId,
    pub standing: Standing,
}

/// The edge from a granted entity to each grant on it.
pub const GRANTED_ON: TypeName = TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::GrantedOn"));

myko_items::inventory::submit! {
    EdgeDeclaration {
        ty: GRANTED_ON,
        preset: EdgePreset::Contains,
        from: EndType::Any,
        to: EndType::Of(EntityGrant::TYPE_NAME),
    }
}

/// Starts keeping a copy of what a walk reaches, from every linked peer.
#[myko_command(WatchedWalk)]
pub struct Watch {
    pub walk: Walk,
}

/// Stops following a walk. What was copied stays.
#[myko_command]
pub struct Unwatch {
    pub walk: Walk,
}

/// Remembers a place that may hold things. A link copies nothing by itself.
#[myko_command(LinkedPeer)]
pub struct Link {
    pub reference: NativePeerReference,
}

/// Forgets a linked place.
#[myko_command]
pub struct Unlink {
    pub peer_id: PeerId,
}

/// Lets a principal follow a walk from `start` on every node that holds it.
#[myko_command(EntityGrant)]
pub struct Grant {
    pub start: EntityRef,
    /// The principal giving the grant. Unless a grant already names it, it is
    /// granted [`Share::Change`] on the start too, so the grantee's node
    /// serves it and changes come back. Nothing checks that it is the caller.
    pub granter: PrincipalId,
    pub grantee: PrincipalId,
    pub share: Share,
}

/// Takes back what [`Grant`] gave, on this node at once and on every other
/// holder when the removal reaches it. What the grantee already copied stays.
#[myko_command]
pub struct RemoveGrant {
    pub start: EntityRef,
    pub grantee: PrincipalId,
}

/// Saves `item` unless the node already holds exactly it, so repeating a
/// setting writes nothing.
pub fn settle<T>(context: &CommandContext, item: T) -> Result<T, CommandError>
where
    T: MykoItem + PartialEq,
{
    if context.get::<T>(item.item_id())?.as_deref() != Some(&item) {
        context.emit_set(&item)?;
    }
    Ok(item)
}

fn encoded<T: Serialize>(key: &T) -> Result<String, CommandError> {
    serde_json::to_string(key).map_err(|error| CommandError::reject(error.to_string()))
}

impl CommandHandler for Watch {
    fn execute(self, context: CommandContext) -> Result<WatchedWalk, CommandError> {
        settle(
            &context,
            WatchedWalk {
                id: WatchedWalkId::from(encoded(&self.walk)?),
                walk: self.walk,
            },
        )
    }
}

impl CommandHandler for Unwatch {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let id = WatchedWalkId::from(encoded(&self.walk)?);
        if context.get::<WatchedWalk>(&id)?.is_some() {
            context.emit_delete::<WatchedWalk>(&id)?;
        }
        Ok(())
    }
}

impl CommandHandler for Link {
    fn execute(self, context: CommandContext) -> Result<LinkedPeer, CommandError> {
        let descriptor = self.reference.into_descriptor();
        descriptor.validate().map_err(CommandError::reject)?;
        if descriptor.node_id == context.node_id() {
            return Err(CommandError::reject("a node cannot link to itself"));
        }
        settle(
            &context,
            LinkedPeer {
                id: LinkedPeerId::from(peer_id(descriptor.endpoint.id).as_ref()),
                endpoint: descriptor.endpoint,
                source_node: descriptor.node_id,
            },
        )
    }
}

impl CommandHandler for Unlink {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let id = LinkedPeerId::from(self.peer_id.as_ref());
        if context.get::<LinkedPeer>(&id)?.is_some() {
            context.emit_delete::<LinkedPeer>(&id)?;
        }
        Ok(())
    }
}

/// Names the grant of one start to one principal, so serving a walk looks
/// its grant up without reading any other.
fn grant_id(start: &EntityRef, grantee: &PrincipalId) -> Result<EntityGrantId, serde_json::Error> {
    serde_json::to_string(&(start, grantee)).map(EntityGrantId::from)
}

fn grant_of(
    start: EntityRef,
    grantee: PrincipalId,
    standing: Standing,
) -> Result<EntityGrant, CommandError> {
    Ok(EntityGrant {
        id: grant_id(&start, &grantee).map_err(|error| CommandError::reject(error.to_string()))?,
        start,
        grantee,
        standing,
    })
}

/// Saves a grant inside its start.
fn attach(context: &CommandContext, grant: EntityGrant) -> Result<EntityGrant, CommandError> {
    context.connect_named(EdgeRef {
        ty: GRANTED_ON,
        from: grant.start.clone(),
        to: EntityRef::new(EntityGrant::TYPE_NAME, grant.id.as_ref()),
    })?;
    settle(context, grant)
}

impl CommandHandler for Grant {
    fn execute(self, context: CommandContext) -> Result<EntityGrant, CommandError> {
        let granter = grant_of(
            self.start.clone(),
            self.granter,
            Standing::Given(Share::Change),
        )?;
        // NOTE(ts): only when the node holds none, so giving a grant never
        // changes what the granter itself was given or lost.
        if context.get::<EntityGrant>(&granter.id)?.is_none() {
            attach(&context, granter)?;
        }
        attach(
            &context,
            grant_of(self.start, self.grantee, Standing::Given(self.share))?,
        )
    }
}

impl CommandHandler for RemoveGrant {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let grant = grant_of(self.start, self.grantee, Standing::TakenBack)?;
        // NOTE(ts): a value, not a deletion. Deleting the grant would remove
        // the edge that contains it in the same commit, and a walk sends
        // nothing more about what a removed edge led to.
        if context.get::<EntityGrant>(&grant.id)?.is_some() {
            settle(&context, grant)?;
        }
        Ok(())
    }
}

/// Serves a walk to a caller that a grant this node holds names for its
/// start, whether the grant was given here or copied with the start, as long
/// as this node's own principal may change the start.
///
/// The decision reads two grants by id, the caller's and this node's own,
/// whatever else the start is granted to and whatever the walk reaches.
pub struct EntityGrants {
    /// The principal this node is to the nodes it calls.
    pub holder: PrincipalId,
}

/// What a node holds of one grant.
enum HeldGrant {
    Never,
    Stands {
        share: Share,
        /// Where this journal last recorded a change to the grant.
        since: LogPosition,
    },
    TakenBack,
}

impl HeldGrant {
    fn of(held: &EntityStore, grant: &Subject) -> Self {
        #[derive(Deserialize)]
        struct Held {
            standing: Standing,
        }
        // NOTE(ts): the latest change to the grant, not the first. A grant taken
        // back and given again has a gap in which the caller's cursor moved
        // while nothing was sent.
        let since = held
            .history(grant)
            .iter()
            .map(|header| header.position)
            .max();
        let (Some(current), Some(since)) = (held.current(grant), since) else {
            return Self::Never;
        };
        match &current.change {
            Change::Set { payload } => {
                match serde_json::from_slice::<Held>(payload.as_bytes()).map(|held| held.standing) {
                    Ok(Standing::Given(share)) => Self::Stands { share, since },
                    Ok(Standing::TakenBack) => Self::TakenBack,
                    Err(_) => Self::Never,
                }
            }
            // NOTE(ts): a grant deleted with its start.
            Change::Removed => Self::TakenBack,
        }
    }
}

fn grant_subject(start: &EntityRef, grantee: &PrincipalId) -> Option<Subject> {
    let id = grant_id(start, grantee).ok()?;
    Some(Subject::Entity(EntityRef::new(
        EntityGrant::TYPE_NAME,
        id.as_ref(),
    )))
}

/// Returns whether a walk stays inside what a grant on its start covers: what
/// edges that copy downward reach.
fn within_a_grant(follow: &Follow) -> bool {
    match follow {
        Follow::Copying => true,
        Follow::Only(types) => types.iter().all(|edge| Follow::Copying.follows(edge)),
    }
}

impl WalkGate for EntityGrants {
    fn access(&self, caller: &PrincipalId, walk: &Walk, held: &EntityStore) -> WalkAccess {
        if !within_a_grant(&walk.follow) {
            return WalkAccess::Denied;
        }
        let (Some(own), Some(theirs)) = (
            grant_subject(&walk.start, &self.holder),
            grant_subject(&walk.start, caller),
        ) else {
            return WalkAccess::Denied;
        };
        let HeldGrant::Stands {
            share: Share::Change,
            since: able,
        } = HeldGrant::of(held, &own)
        else {
            return WalkAccess::Denied;
        };
        match HeldGrant::of(held, &theirs) {
            // NOTE(ts): the later of the two, because the caller's cursor also
            // moved while this node was not yet allowed to serve.
            HeldGrant::Stands { since, .. } => WalkAccess::Granted {
                since: since.max(able),
            },
            HeldGrant::TakenBack => WalkAccess::Withdrawn { notice: theirs },
            HeldGrant::Never => WalkAccess::Denied,
        }
    }
}

/// Serves this node's own description to whoever asks, and every other walk
/// as the grants this node holds decide.
pub struct NodeGate {
    pub description: Walk,
    pub grants: EntityGrants,
}

impl WalkGate for NodeGate {
    fn access(&self, caller: &PrincipalId, walk: &Walk, held: &EntityStore) -> WalkAccess {
        if *walk == self.description {
            // NOTE(ts): any caller that can dial this node learns what it
            // would also learn from its LAN advertisement, plus the presence.
            // Until a slip names a principal, there is nobody narrower to
            // serve it to.
            return WalkAccess::Granted {
                since: LogPosition::FIRST,
            };
        }
        self.grants.access(caller, walk, held)
    }
}

type Followers = BTreeMap<(EndpointId, Walk), (EndpointAddr, WalkSync)>;

/// Keeps one follower running for every watched walk on every linked peer.
pub struct WalkSupervisor {
    reconciler: JoinHandle<()>,
    followers: Arc<Mutex<Followers>>,
}

fn locked(followers: &Mutex<Followers>) -> Result<std::sync::MutexGuard<'_, Followers>, NodeError> {
    followers
        .lock()
        .map_err(|_| NodeError::State("walk follower state is poisoned".to_owned()))
}

impl WalkSupervisor {
    /// Starts following what the node's settings ask for, and keeps to them
    /// as they change.
    pub fn start(
        node: &NodeHandle,
        replicator: IrohReplicator,
        checkpoints: Arc<dyn ReplicationCursorStore>,
        retry_interval: Duration,
    ) -> Result<Self, NodeError> {
        let watches = node.entities::<WatchedWalk>()?;
        let links = node.entities::<LinkedPeer>()?;
        let changed = Arc::new(Notify::new());
        changed.notify_one();
        let watch_changes = {
            let changed = Arc::clone(&changed);
            watches.subscribe_diffs(move |_| changed.notify_one())
        };
        let link_changes = {
            let changed = Arc::clone(&changed);
            links.subscribe_diffs(move |_| changed.notify_one())
        };
        let followers = Arc::new(Mutex::new(Followers::new()));
        let running = Arc::clone(&followers);
        let reconciler = tokio::spawn(async move {
            let _subscriptions = (watch_changes, link_changes);
            loop {
                changed.notified().await;
                let mut wanted = BTreeMap::new();
                for (_, link) in links.snapshot() {
                    wanted.insert(
                        (link.endpoint.id, description(&node_key(link.endpoint.id))),
                        link.endpoint.clone(),
                    );
                    for (_, watch) in watches.snapshot() {
                        wanted.insert(
                            (link.endpoint.id, watch.walk.clone()),
                            link.endpoint.clone(),
                        );
                    }
                }
                if let Err(error) =
                    reconcile(&running, wanted, &replicator, &checkpoints, retry_interval).await
                {
                    tracing::error!(%error, "walk followers could not be reconciled");
                }
            }
        });
        Ok(Self {
            reconciler,
            followers,
        })
    }

    /// Whether the walk this node follows for a linked node's own record is
    /// open right now.
    pub fn connection(&self, key: &NodeKey) -> Result<NodeConnection, NodeError> {
        let Ok(endpoint) = key.as_ref().parse::<EndpointId>() else {
            return Ok(NodeConnection::Absent);
        };
        let link = locked(&self.followers)?
            .get(&(endpoint, description(key)))
            .map(|(_, follower)| follower.status().link);
        Ok(match link {
            Some(WalkLinkState::Following) => NodeConnection::Connected,
            Some(WalkLinkState::Away) | None => NodeConnection::Absent,
        })
    }

    /// Every watched walk followed on every linked peer. The walks that copy
    /// linked nodes' own records are left out: see [`Self::connection`].
    pub fn statuses(&self) -> Result<Vec<WalkSyncStatus>, NodeError> {
        Ok(locked(&self.followers)?
            .iter()
            .filter(|((peer, walk), _)| *walk != description(&node_key(*peer)))
            .map(|(_, (_, follower))| follower.status())
            .collect())
    }

    pub async fn shutdown(self) -> Result<(), NodeError> {
        self.reconciler.abort();
        let _stopped = self.reconciler.await;
        let followers = std::mem::take(&mut *locked(&self.followers)?);
        for (_, follower) in followers.into_values() {
            follower.shutdown().await?;
        }
        Ok(())
    }
}

/// Stops the followers nothing asks for any more and starts the missing
/// ones. Running it again with the same settings changes nothing.
async fn reconcile(
    followers: &Mutex<Followers>,
    wanted: BTreeMap<(EndpointId, Walk), EndpointAddr>,
    replicator: &IrohReplicator,
    checkpoints: &Arc<dyn ReplicationCursorStore>,
    retry_interval: Duration,
) -> Result<(), NodeError> {
    let stale = {
        let mut running = locked(followers)?;
        let (kept, stale): (Followers, Followers) = std::mem::take(&mut *running)
            .into_iter()
            .partition(|(key, (endpoint, _))| wanted.get(key) == Some(endpoint));
        *running = kept;
        drop(running);
        stale
    };
    for (_, follower) in stale.into_values() {
        follower.shutdown().await?;
    }
    let mut followers = locked(followers)?;
    for ((peer, walk), endpoint) in wanted {
        if followers.contains_key(&(peer, walk.clone())) {
            continue;
        }
        let follower = replicator.follow_walk(
            endpoint.clone(),
            walk.clone(),
            Arc::clone(checkpoints),
            retry_interval,
        )?;
        followers.insert((peer, walk), (endpoint, follower));
    }
    drop(followers);
    Ok(())
}
