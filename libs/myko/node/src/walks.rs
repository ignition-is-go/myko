//! What this node watches, where it looks for it, and whom it serves.
//!
//! A watch names a walk to keep a copy of. A link names a place that may hold
//! things. Neither copies anything alone: the node follows every watched walk
//! on every linked peer. Watches and links are this node's own settings:
//! entities no edge leads to, so no walk from anything else reaches them.
//!
//! A caller is known by the principal its slip names. A node serves a thing
//! to the nodes of its owner with no grant, and to another principal when a
//! grant on the thing names it. The start contains its grants, so they travel
//! with every copy of the start, and every node that holds the start knows
//! whom to serve it to.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use myko::entities::{
    node::{Node, NodeConnection, NodeKey},
    principal::{Established, Principal, PrincipalId, Slip, SlipId, SlipStanding, owner_edge},
};
use myko::view::TypedViewCellMap;
use myko::{CommandContext, CommandError, CommandHandler, TypeName, myko_command, myko_item};
use myko_federation::{
    ActingFor, EdgeDeclaration, EdgePreset, EndType, EntityStore, Introduction, LogPosition,
    MadeFor, NodeHandle, NodeId, PermissionRole, PresentedSlip, ReplicationCursorStore, Says,
    Subject, Walk, WalkAccess, WalkCaller, WalkGate,
    entry::{Change, EdgeRef, EntityRef},
};
use myko_iroh::{
    EndpointAddr, EndpointId, IrohReplicator, NativePeerReference, WalkLinkState, WalkSync,
    WalkSyncStatus, principal_endpoint_id,
};
use myko_items::{MykoItem, walk::Follow};
use serde::{Deserialize, Serialize};
use tokio::{sync::Notify, task::JoinHandle};

use crate::{
    NodeError, PeerId,
    describe::{description, node_key},
    join::{Hearing, OwnSlipAsked},
    peer_id,
    principal::{is_own_list, is_slip_walk, presented, principal_walk, slip_walk},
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

/// Whether a grant stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    Given(PermissionRole),
    /// The grant was taken back. It stays inside its start saying so, which
    /// is how every other holder of the start hears of it.
    TakenBack,
}

/// What a grant tells the principal it names, which sees the grant without
/// holding the thing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
pub struct GrantNotice {
    /// The principal that gave the grant, and what it was called then.
    pub from: PrincipalId,
    pub from_name: String,
    /// What the giver called the thing when it gave the grant.
    pub what: String,
}

/// Lets a principal outside a thing's owner follow a walk from it along
/// edges that copy downward, on every node that holds the grant.
///
/// The start contains its grants through [`GRANTED_ON`], so a walk that
/// reaches the start copies them, and a walk from a grant reaches only the
/// grant. The grantee's own list reaches the grant through [`GIVEN`], which
/// is the notice that something was given.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct EntityGrant {
    /// The entity that contains this grant.
    pub start: EntityRef,
    pub grantee: PrincipalId,
    pub standing: Standing,
    /// Absent on a grant written before grants named principals.
    #[serde(default)]
    pub notice: Option<GrantNotice>,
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

/// The edge from a principal to each grant that names it: the notice.
///
/// It points and copies nothing, so only a principal's own list follows it.
pub const GIVEN: TypeName = TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::Given"));

myko_items::inventory::submit! {
    EdgeDeclaration {
        ty: GIVEN,
        preset: EdgePreset::Refers,
        from: EndType::Of(Principal::TYPE_NAME),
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

/// Lets another principal follow a walk from `start` on every node that
/// holds it, and tells that principal's nodes so.
///
/// The principal this node acts for gives it, and must own the start or have
/// been given everything on it.
#[myko_command(EntityGrant)]
pub struct Grant {
    pub start: EntityRef,
    pub grantee: PrincipalId,
    pub role: PermissionRole,
    /// What the notice calls the thing.
    pub what: String,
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
    notice: Option<GrantNotice>,
) -> Result<EntityGrant, CommandError> {
    Ok(EntityGrant {
        id: grant_id(&start, &grantee).map_err(|error| CommandError::reject(error.to_string()))?,
        start,
        grantee,
        standing,
        notice,
    })
}

fn grant_ref(grant: &EntityGrantId) -> EntityRef {
    EntityRef::new(EntityGrant::TYPE_NAME, grant.as_ref())
}

/// Saves a grant inside its start.
fn attach(context: &CommandContext, grant: EntityGrant) -> Result<EntityGrant, CommandError> {
    context.connect_named(EdgeRef {
        ty: GRANTED_ON,
        from: grant.start.clone(),
        to: grant_ref(&grant.id),
    })?;
    settle(context, grant)
}

/// Whether a principal may do everything to a start, as this command sees
/// it: it owns it, or a standing grant gives it everything.
fn may_do_everything(
    context: &CommandContext,
    principal: &PrincipalId,
    start: &EntityRef,
) -> Result<bool, CommandError> {
    if context.connected_named(owner_edge(principal, start.clone()))? {
        return Ok(true);
    }
    let id = grant_id(start, principal).map_err(|error| CommandError::reject(error.to_string()))?;
    Ok(context
        .get::<EntityGrant>(&id)?
        .is_some_and(|grant| grant.standing == Standing::Given(PermissionRole::Full)))
}

impl CommandHandler for Grant {
    fn execute(self, context: CommandContext) -> Result<EntityGrant, CommandError> {
        let Some(slip) = context
            .slip()?
            .filter(|slip| slip.role == PermissionRole::Full)
        else {
            return Err(CommandError::reject(
                "only a node that acts for a principal, for everything, gives a grant",
            ));
        };
        if self.grantee == slip.principal {
            return Err(CommandError::reject(
                "a principal's own nodes need no grant",
            ));
        }
        if !may_do_everything(&context, &slip.principal, &self.start)? {
            return Err(CommandError::reject(
                "only the owner, or a principal given everything, shares a thing",
            ));
        }
        let from_name = context
            .get::<Principal>(&slip.principal)?
            .map_or_else(String::new, |principal| principal.name.clone());
        // NOTE(ts): the owner edge leads from the principal, so it does not
        // travel with the thing. A holder outside the owner learns whom else
        // to serve from the grants inside the thing, so the first grant puts
        // the giver's own path there too. Only when the node holds none, so
        // giving a grant never changes what the giver itself was given.
        let own = grant_of(
            self.start.clone(),
            slip.principal.clone(),
            Standing::Given(PermissionRole::Full),
            None,
        )?;
        if context.get::<EntityGrant>(&own.id)?.is_none() {
            attach(&context, own)?;
        }
        let grant = grant_of(
            self.start,
            self.grantee,
            Standing::Given(self.role),
            Some(GrantNotice {
                from: slip.principal.clone(),
                from_name,
                what: self.what,
            }),
        )?;
        context.connect_named(EdgeRef {
            ty: GIVEN,
            from: EntityRef::new(Principal::TYPE_NAME, grant.grantee.as_ref()),
            to: grant_ref(&grant.id),
        })?;
        attach(&context, grant)
    }
}

impl CommandHandler for RemoveGrant {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let id = grant_id(&self.start, &self.grantee)
            .map_err(|error| CommandError::reject(error.to_string()))?;
        // NOTE(ts): a value, not a deletion. Deleting the grant would remove
        // the edge that contains it in the same commit, and a walk sends
        // nothing more about what a removed edge led to.
        if let Some(grant) = context.get::<EntityGrant>(&id)? {
            settle(
                &context,
                EntityGrant {
                    standing: Standing::TakenBack,
                    ..grant.as_ref().clone()
                },
            )?;
        }
        Ok(())
    }
}

/// Where this journal last recorded a change to a subject.
///
/// The latest change, not the first: a grant taken back and given again has
/// a gap in which the caller's cursor moved while nothing was sent.
fn last_changed(held: &EntityStore, subject: &Subject) -> Option<LogPosition> {
    held.history(subject)
        .iter()
        .map(|header| header.position)
        .max()
}

/// What a node holds of one slip.
enum HeldSlip {
    Never,
    Stands {
        principal: PrincipalId,
        role: PermissionRole,
        since: LogPosition,
    },
    Removed,
}

fn slip_subject(node: &NodeKey) -> Subject {
    Subject::Entity(EntityRef::new(Slip::TYPE_NAME, node.as_ref()))
}

impl HeldSlip {
    fn of(held: &EntityStore, slip: &Subject) -> Self {
        #[derive(Deserialize)]
        struct Held {
            principal: PrincipalId,
            role: PermissionRole,
            standing: SlipStanding,
        }
        let (Some(current), Some(since)) = (held.current(slip), last_changed(held, slip)) else {
            return Self::Never;
        };
        match &current.change {
            Change::Set { payload } => match serde_json::from_slice::<Held>(payload.as_bytes()) {
                Ok(Held {
                    principal,
                    role,
                    standing: SlipStanding::Held,
                }) => Self::Stands {
                    principal,
                    role,
                    since,
                },
                Ok(_) => Self::Removed,
                Err(_) => Self::Never,
            },
            Change::Removed => Self::Removed,
        }
    }
}

/// Says whom this node acts for: the principal its own standing slip names,
/// within the slip's role, or nobody.
pub struct NodeActing {
    /// This node's key.
    pub node: NodeKey,
}

impl ActingFor for NodeActing {
    fn made_for(&self, held: &EntityStore) -> MadeFor {
        match HeldSlip::of(held, &slip_subject(&self.node)) {
            HeldSlip::Stands {
                principal, role, ..
            } => MadeFor::principal(myko_federation::PrincipalId::new(principal.as_ref()), role),
            HeldSlip::Never | HeldSlip::Removed => MadeFor::Nobody,
        }
    }
}

/// What leads from a principal to a thing, as a node holds it.
enum Path {
    None,
    Stands {
        role: PermissionRole,
        /// Where this journal last recorded a change to the path.
        since: LogPosition,
    },
    /// A grant that was taken back, which is what tells its grantee so.
    TakenBack(Subject),
}

impl Path {
    /// Reads the owner edge from the principal to the start and, when none
    /// stands, the principal's grant on the start: two records by name,
    /// whatever else the principal owns and whomever else the start is
    /// granted to.
    fn of(held: &EntityStore, principal: &PrincipalId, start: &EntityRef) -> Self {
        #[derive(Deserialize)]
        struct Held {
            standing: Standing,
        }
        let owned = Subject::Edge(owner_edge(principal, start.clone()));
        let own_record = start.ty == Principal::TYPE_NAME && *start.id == *principal.as_ref();
        if own_record
            || matches!(
                held.current(&owned).map(|entry| &entry.change),
                Some(Change::Set { .. })
            )
        {
            return Self::Stands {
                role: PermissionRole::Full,
                since: last_changed(held, &owned).unwrap_or(LogPosition::FIRST),
            };
        }
        let Some(grant) = grant_subject(start, principal) else {
            return Self::None;
        };
        let (Some(current), Some(since)) = (held.current(&grant), last_changed(held, &grant))
        else {
            return Self::None;
        };
        match &current.change {
            Change::Set { payload } => {
                match serde_json::from_slice::<Held>(payload.as_bytes()).map(|held| held.standing) {
                    Ok(Standing::Given(role)) => Self::Stands { role, since },
                    Ok(Standing::TakenBack) => Self::TakenBack(grant),
                    Err(_) => Self::None,
                }
            }
            // NOTE(ts): a grant deleted with its start.
            Change::Removed => Self::TakenBack(grant),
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

/// Returns whether a walk stays inside what a path to its start covers: what
/// edges that copy downward reach.
fn within_a_path(follow: &Follow) -> bool {
    match follow {
        Follow::Copying => true,
        Follow::Only(types) => types.iter().all(|edge| Follow::Copying.follows(edge)),
    }
}

/// Decides whom this node serves, from the slips, owner edges and grants it
/// holds.
///
/// A caller is the principal its slip names. The slip this node holds for
/// the caller's key decides when it holds one, and a removed one is answered
/// with the removal. Otherwise the slip the caller presents is taken on
/// trust: nothing signs a slip yet.
///
/// Any caller is served the slip written for its own key, and this node's
/// own slip, which says whom it acts for. A node that carries a slip for
/// everything serves a principal its own list, and serves
/// a thing its own principal may do everything to, to a caller whose
/// principal owns it or is named by a standing grant on it.
///
/// A decision reads at most two slips, two owner edges and two grants, each
/// by name, whatever a principal owns, however many nodes it has, and
/// whatever the walk reaches.
pub struct NodeGate {
    /// This node's key.
    pub node: NodeKey,
    /// Where what callers say about joining goes. It changes no answer.
    pub hearing: Arc<Hearing>,
}

impl WalkGate for NodeGate {
    fn access(&self, caller: WalkCaller<'_>, walk: &Walk, held: &EntityStore) -> WalkAccess {
        let Some(calling) = principal_endpoint_id(caller.node).map(node_key) else {
            return WalkAccess::Denied;
        };
        let theirs = slip_subject(&calling);
        let asked = if is_slip_walk(walk, &calling) {
            Some(OwnSlipAsked::Theirs)
        } else if is_slip_walk(walk, &self.node) {
            Some(OwnSlipAsked::Mine)
        } else {
            None
        };
        if let Some(asked) = asked {
            if let Some(introduction) = caller.introduction {
                self.hearing
                    .heard(&calling, asked, caller.slip, introduction);
            }
            return WalkAccess::Granted {
                since: LogPosition::FIRST,
            };
        }
        let (them, known) = match HeldSlip::of(held, &theirs) {
            HeldSlip::Stands {
                principal, since, ..
            } => (principal, since),
            HeldSlip::Removed => return WalkAccess::Withdrawn { notice: theirs },
            HeldSlip::Never => match caller.slip {
                Some(slip) => (
                    PrincipalId::from(slip.principal.as_str()),
                    LogPosition::FIRST,
                ),
                None => return WalkAccess::Denied,
            },
        };
        let HeldSlip::Stands {
            principal: own,
            role: PermissionRole::Full,
            since: carried,
        } = HeldSlip::of(held, &slip_subject(&self.node))
        else {
            return WalkAccess::Denied;
        };
        // NOTE(ts): the latest of every record the answer depends on, because
        // the caller's cursor also moved while any one of them said no.
        let since = known.max(carried);
        if is_own_list(walk, &them) {
            return WalkAccess::Granted { since };
        }
        if !within_a_path(&walk.follow) {
            return WalkAccess::Denied;
        }
        let Path::Stands {
            role: PermissionRole::Full,
            since: able,
        } = Path::of(held, &own, &walk.start)
        else {
            return WalkAccess::Denied;
        };
        match Path::of(held, &them, &walk.start) {
            Path::Stands { since: given, .. } => WalkAccess::Granted {
                since: since.max(able).max(given),
            },
            Path::TakenBack(notice) => WalkAccess::Withdrawn { notice },
            Path::None => WalkAccess::Denied,
        }
    }
}

/// A walk followed on a linked peer, the slip shown to it, and what this
/// node says about itself with it.
type Asked = (EndpointAddr, Option<PresentedSlip>, Option<Introduction>);

type Followers = BTreeMap<(EndpointId, Walk), (Asked, WalkSync)>;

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
        let slips = node.entities::<Slip>()?;
        let nodes = node.entities::<Node>()?;
        let principals = node.entities::<Principal>()?;
        let held = node.clone();
        let own = node_key(replicator.address().id);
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
        let slip_changes = {
            let changed = Arc::clone(&changed);
            slips.subscribe_diffs(move |_| changed.notify_one())
        };
        let node_changes = {
            let changed = Arc::clone(&changed);
            nodes.subscribe_diffs(move |_| changed.notify_one())
        };
        let followers = Arc::new(Mutex::new(Followers::new()));
        let running = Arc::clone(&followers);
        let reconciler = tokio::spawn(async move {
            let _subscriptions = (watch_changes, link_changes, slip_changes, node_changes);
            let (own_slip, awaited) = (SlipId::from(own.as_ref()), slip_walk(&own));
            loop {
                changed.notified().await;
                let carried = slips
                    .snapshot()
                    .into_iter()
                    .find(|(id, _)| **id == *own_slip.as_ref())
                    .and_then(|(_, slip)| Some((presented(&slip)?, slip.principal.clone())));
                let shown = carried.as_ref().map(|(slip, _)| slip.clone());
                let introduce = |says: Says| {
                    let record = nodes.get_value(&Arc::<str>::from(own.as_ref()));
                    Some(Introduction {
                        reference: serde_json::to_string(&NativePeerReference::from(
                            replicator.descriptor(),
                        ))
                        .ok()?,
                        name: record
                            .as_ref()
                            .map_or_else(|| own.to_string(), |node| node.name.clone()),
                        hostname: record.and_then(|node| node.hardware.hostname.clone()),
                        principal_name: carried.as_ref().and_then(|(_, principal)| {
                            principals
                                .get_value(&Arc::<str>::from(principal.as_ref()))
                                .map(|principal| principal.name.clone())
                        }),
                        says,
                    })
                };
                let mut wanted = BTreeMap::new();
                for (_, link) in links.snapshot() {
                    let peer = node_key(link.endpoint.id);
                    let mut follow = |walk: Walk, introduction: Option<Introduction>| {
                        wanted.insert(
                            (link.endpoint.id, walk),
                            (link.endpoint.clone(), shown.clone(), introduction),
                        )
                    };
                    follow(description(&peer), None);
                    let vouched = carried.as_ref().and_then(|(_, principal)| {
                        vouched_at(&held, &slips, &own, principal, &peer)
                    });
                    follow(
                        slip_walk(&peer),
                        vouched.and_then(|at| introduce(Says::Vouched { at })),
                    );
                    if let Some((_, principal)) = &carried {
                        follow(principal_walk(principal), None);
                    }
                    for (_, watch) in watches.snapshot() {
                        // NOTE(ts): a node that carries a slip stops asking for
                        // one, so no other linked node can replace it.
                        match (&carried, watch.walk == awaited) {
                            (None, true) => {
                                follow(watch.walk.clone(), introduce(Says::AsksToJoin));
                            }
                            (_, false) => {
                                follow(watch.walk.clone(), None);
                            }
                            (Some(_), true) => {}
                        }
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

    /// Every watched walk followed on every linked peer. The walks this node
    /// follows without being asked are left out: each linked node's own
    /// record (see [`Self::connection`]) and a principal's own list.
    pub fn statuses(&self) -> Result<Vec<WalkSyncStatus>, NodeError> {
        Ok(locked(&self.followers)?
            .iter()
            .filter(|((peer, walk), ((_, slip, _), _))| {
                let own_list = slip.as_ref().is_some_and(|slip| {
                    is_own_list(walk, &PrincipalId::from(slip.principal.as_str()))
                });
                let peer = node_key(*peer);
                *walk != description(&peer) && !is_slip_walk(walk, &peer) && !own_list
            })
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

/// Where this journal last wrote the slip this node vouched for `peer` with,
/// while it stands for `principal`.
fn vouched_at(
    held: &NodeHandle,
    slips: &TypedViewCellMap<Slip>,
    own: &NodeKey,
    principal: &PrincipalId,
    peer: &NodeKey,
) -> Option<LogPosition> {
    let slip = slips.get_value(&Arc::<str>::from(peer.as_ref()))?;
    let ours = slip.acting_for() == Some(principal)
        && slip.established == (Established::Vouched { by: own.clone() });
    if !ours {
        return None;
    }
    held.read_entities(|held| last_changed(held, &slip_subject(peer)))
        .ok()
        .flatten()
}

/// Stops the followers nothing asks for any more and starts the missing
/// ones. Running it again with the same settings changes nothing.
async fn reconcile(
    followers: &Mutex<Followers>,
    wanted: BTreeMap<(EndpointId, Walk), Asked>,
    replicator: &IrohReplicator,
    checkpoints: &Arc<dyn ReplicationCursorStore>,
    retry_interval: Duration,
) -> Result<(), NodeError> {
    let stale = {
        let mut running = locked(followers)?;
        let (kept, stale): (Followers, Followers) = std::mem::take(&mut *running)
            .into_iter()
            .partition(|(key, (asked, _))| wanted.get(key) == Some(asked));
        *running = kept;
        drop(running);
        stale
    };
    for (_, follower) in stale.into_values() {
        follower.shutdown().await?;
    }
    let mut followers = locked(followers)?;
    for ((peer, walk), asked) in wanted {
        if followers.contains_key(&(peer, walk.clone())) {
            continue;
        }
        let follower = replicator.follow_walk(
            asked.0.clone(),
            walk.clone(),
            (asked.1.clone(), asked.2.clone()),
            Arc::clone(checkpoints),
            retry_interval,
        )?;
        followers.insert((peer, walk), (asked, follower));
    }
    drop(followers);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_written_before_principals_still_reads() -> Result<(), serde_json::Error> {
        let grant: EntityGrant = serde_json::from_str(
            r#"{"id":"g","start":{"ty":"photos::Album","id":"a"},"grantee":"iroh:abc","standing":{"given":"change"}}"#,
        )?;
        assert_eq!(grant.standing, Standing::Given(PermissionRole::Full));
        assert_eq!(grant.notice, None);
        let watch: EntityGrant = serde_json::from_str(
            r#"{"id":"g","start":{"ty":"photos::Album","id":"a"},"grantee":"iroh:abc","standing":{"given":"watch"}}"#,
        )?;
        assert_eq!(watch.standing, Standing::Given(PermissionRole::Viewer));
        Ok(())
    }
}
