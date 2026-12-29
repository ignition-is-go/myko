//! What is a change of a row here.
//!
//! A store holds entries that other nodes wrote. It keeps each one and hands
//! it on, whatever it says. Whether one is a change of a row that this server
//! shows is decided here and nowhere else. An entry counts when it passes every
//! line, and the first one that it does not pass is its [`Reason`]:
//!
//! | Line | Reason |
//! | --- | --- |
//! | The node accepted it. | [`Reason::NotAccepted`] |
//! | It is under a thing, or this node wrote it. | [`Reason::Private`] |
//! | This build has its type, under the name it has now or an earlier one. | [`Reason::NoType`] |
//! | The type is shared. | [`Reason::NotShared`] |
//! | It gives the row the id that it is written under. | [`Reason::OtherId`] |
//! | The thing is of a root type that the type is under. | [`Reason::OtherThing`] |
//! | It passes the parent line, see below. | [`Reason::Parent`] |
//! | Its root is the home of the row. | [`Reason::Elsewhere`] |
//!
//! Under the private root everything that this node wrote counts, and nothing
//! else does. So what another node sends takes no part in a local row.
//!
//! # The parent line
//!
//! What the owner of this store wrote under a root of its own passes the
//! line on every node of that owner, whatever it names and whatever comes
//! later. A write that the store took stays a change of its row. The line
//! judges entries of others.
//!
//! The owner of a root says where its rows are: a row keeps the root of its
//! first write there, whatever it names later (see [`crate::places`]). So an
//! entry of a node on the list of another owner passes the line with any
//! parent, or with none, as long as no parent that it names is under a root
//! of another owner than its own, the private root of this node included.
//! Nobody puts a row below a row of somebody else.
//!
//! An entry that rests on a grant is held to more: a holder puts no row
//! under a root that the row's parents are not under. A parent that it names
//! is under the root, and none is under another one. A parent under the
//! private root of this node decides nothing there.
//!
//! A parent that the node does not have decides nothing in either case.
//!
//! # The home of a row
//!
//! One type and one id can be written under several roots. The home of the row
//! is the root of the first of its entries, by position, that passes every
//! line but the last. A row is served from its home alone.
//!
//! # Later
//!
//! An entry can be accepted, or stop being accepted, long after it was stored.
//! It keeps its position, so the home can move to an earlier one or on to the
//! next. What this says is a function of the entries, their shelves and their
//! positions, and not of the order in which it was told of them. So it is the
//! same while a store runs and after a start.
//!
//! # Who asks
//!
//! The node leaves out what does not count, see [`myko_node::Node::leave_out`].
//! So all that is read from the node follows the rule: the rows of a load, what
//! a write is compared with, the forms of rows, and what a migration writes.
//! The history asks for each entry it reads. [`crate::places`] asks for the
//! home of a row before a write has its place.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use myko::{
    item::{TypeKind, item_origin, root_types, type_kind, ways},
    relationship::Way,
};
use myko_entry::{
    ActsBy, CONTROL, Content, Delivery, Edit, EntryId, Opened, PrincipalId, Root, Scope, Subject,
    ThingId, TypeName,
};
use myko_journal::{Record, Shelf};
use myko_node::HeldChange;

use crate::moves;

/// Why an entry is not a change of a row here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    NotAccepted,
    Private,
    NoType,
    NotShared,
    OtherId,
    OtherThing,
    Parent,
    Elsewhere,
}

impl Reason {
    /// As the status and the log say it.
    pub const fn text(self) -> &'static str {
        match self {
            Self::NotAccepted => "the node did not accept it",
            Self::Private => "another node wrote it under the private root",
            Self::NoType => "this build does not have its type",
            Self::NotShared => "its type is not shared",
            Self::OtherId => "it gives the row the id of another",
            Self::OtherThing => "its root is of another type",
            Self::Parent => "the parent that it names is not under its root",
            Self::Elsewhere => "the row is under another root",
        }
    }
}

/// A row, by the name that its type has now and its id.
pub type RowKey = (Arc<str>, Arc<str>);

/// What an entry says of the parents of its row: each field that leads to a
/// parent and that the entry sets, by the place of the field among the ways
/// of its type, with the parent that it names. `None` is a field that the
/// entry deletes or sets to no id. An entry that sets no such field says
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Parents(Box<[(u32, Option<RowKey>)]>);

impl Parents {
    /// The parents that it names, each by its type and its id.
    fn named(&self) -> impl Iterator<Item = &RowKey> {
        self.0.iter().filter_map(|(_, parent)| parent.as_ref())
    }

    /// Whether it sets a field that leads to a parent.
    fn is_asked(&self) -> bool {
        !self.0.is_empty()
    }

    /// Whether it names no parent, and deletes a field that leads to one or
    /// sets it to no id.
    fn is_broken(&self) -> bool {
        self.is_asked() && self.named().next().is_none()
    }
}

/// One change as this module takes it.
#[allow(
    clippy::struct_excessive_bools,
    reason = "four things that an entry says, none of which follows from another"
)]
pub struct Said {
    pub entry: EntryId,
    pub at: u64,
    pub root: Root,
    pub is_own: bool,
    pub is_accepted: bool,
    /// Whether it removes the row.
    pub removes: bool,
    pub ty: TypeName,
    /// `None` for an edge, which is no row of a server.
    pub id: Option<Arc<str>>,
    /// Whether it sets the field with the id to anything else than the id. The
    /// server would show it as the row with that id.
    pub names_another: bool,
    /// Whether a node of the owner of the root wrote it.
    pub by_owner: bool,
    pub parents: Parents,
}

/// What this build knows of a type that an entry names.
#[derive(Clone)]
struct Known {
    /// The name that it has now. An earlier one is not equal to what the
    /// entry names.
    now: Arc<str>,
    /// `None` for one that is not shared.
    shared: Option<SharedType>,
}

#[derive(Clone, Copy)]
struct SharedType {
    /// The types of the root rows that a row of the type can be under.
    roots: &'static [&'static str],
    /// The fields that name a parent.
    ways: &'static [Way],
}

struct Thing {
    /// The name that the type of the founding has now.
    ty: Option<Arc<str>>,
    /// Who owns it, when this node holds its founding.
    owner: Option<PrincipalId>,
}

/// What statements let this store write under a root that another principal
/// owns.
enum Granted {
    All,
    /// The types, by the names that they have now.
    Types(HashSet<Arc<str>>),
}

/// An entry that passes every line that does not look at another row.
struct Candidate {
    at: u64,
    entry: EntryId,
    /// The type as the entry names it, as an index into [`Counts::named`].
    named: u32,
    /// As an index into [`Counts::roots`].
    root: u32,
    parents: Parents,
    /// Whether a node of the owner of the root wrote it.
    by_owner: bool,
    /// Whether it removes the row.
    removes: bool,
    /// Whether it can be the one that decides the home of its row. The removal
    /// of a row that the store does not have is under the private root, and
    /// says nothing of where the row is.
    settles: bool,
}

#[derive(Default)]
struct Row {
    /// In the order of their positions.
    candidates: Vec<Candidate>,
    /// The root, and the position that decided it.
    home: Option<(u32, u64)>,
}

impl Row {
    fn find(&self, at: u64) -> Result<usize, usize> {
        match self.candidates.last() {
            Some(last) if last.at < at => Err(self.candidates.len()),
            _ => self.candidates.binary_search_by_key(&at, |held| held.at),
        }
    }

    fn put(&mut self, candidate: Candidate) {
        // Most rows have one change, and a list grows to four at once.
        if self.candidates.is_empty() {
            self.candidates.reserve_exact(1);
        }
        match self.find(candidate.at) {
            Ok(index) => {
                if let Some(held) = self.candidates.get_mut(index) {
                    *held = candidate;
                }
            }
            Err(index) => self.candidates.insert(index, candidate),
        }
    }
}

/// The private root is the first one.
const PRIVATE: u32 = 0;

/// An entry whose part in what the node shows is another one now, and whether
/// the node leaves it out.
pub type Turned = Vec<(EntryId, bool)>;

/// A row as an entry names it: an index into [`Counts::named`], and its id.
type Written = (u32, Arc<str>);

struct Out {
    entry: EntryId,
    reason: Reason,
    row: Option<Written>,
}

pub struct Counts {
    /// The root of the store's owner.
    private: Root,
    roots: Vec<Root>,
    root_at: HashMap<Root, u32>,
    things: HashMap<ThingId, Thing>,
    /// The things of this store's owner that a grant gives somebody else.
    lent: HashSet<ThingId>,
    granted: HashMap<ThingId, Granted>,
    /// The packages of this build that have no level under a thing that
    /// another principal owns and this store may write under. Only the
    /// owner gives a package its level there.
    unopened: HashMap<ThingId, HashSet<Arc<str>>>,
    /// Each type that an entry names, by its package and its name.
    types: HashMap<(Arc<str>, Arc<str>), u32>,
    named: Vec<Option<Known>>,
    rows: HashMap<RowKey, Row>,
    /// The rows with an entry that names a row as their parent.
    below: HashMap<RowKey, HashSet<RowKey>>,
    /// Every entry that does not count, by its position.
    out: HashMap<u64, Out>,
    /// How many of them each row has. Unlike [`Self::rows`], this has rows of
    /// every type, under the name that the entry gives it.
    left: HashMap<Written, u64>,
    /// How many of them there are for each reason.
    reasons: BTreeMap<Reason, u64>,
    /// The entries of this store under a root of somebody else that the node
    /// does not accept, by their position. The store was answered for each
    /// when it wrote it, and a statement of the owner took it out of force.
    own_out: BTreeMap<u64, OwnOut>,
    /// Those that are new since [`Self::take_own_out`] was last asked.
    own_fresh: Vec<u64>,
    /// Rows under the private root that may have a parent under a thing
    /// since they were last taken: the parent came after the row.
    late: Vec<RowKey>,
}

/// A change that this store wrote and that does not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnOut {
    pub root: Root,
    pub row: RowKey,
    pub entry: EntryId,
}

fn known(ty: &TypeName) -> Option<Known> {
    let is_here = item_origin(&ty.name).is_some_and(|here| here.package == &*ty.package);
    let now = if is_here {
        Arc::clone(&ty.name)
    } else {
        moves::now(&ty.package, &ty.name)?.1.into()
    };
    let shared = match type_kind(&now) {
        TypeKind::Shared(_) => Some(SharedType {
            roots: root_types(&now),
            ways: ways(&now),
        }),
        TypeKind::Local | TypeKind::Transient => None,
    };
    Some(Known { now, shared })
}

/// What an entry says of the parents of its row. `sets` gives the JSON that
/// the entry sets a field to: `None` when it does not name the field, and
/// `Some(None)` when it deletes it.
fn parents_in<'a>(ways: &[Way], sets: impl Fn(&str) -> Option<Option<&'a [u8]>>) -> Parents {
    let mut set = Vec::new();
    for (at, way) in ways.iter().enumerate() {
        let Some(value) = sets(way.field) else {
            continue;
        };
        let id = value.and_then(|value| serde_json::from_slice::<String>(value).ok());
        let parent = id.map(|id| (Arc::from(way.parent), Arc::from(id)));
        // NOTE(ts): a type has a field for each way, so more than fit here
        // are more than a type can have.
        set.push((u32::try_from(at).unwrap_or(u32::MAX), parent));
    }
    Parents(set.into())
}

impl Counts {
    fn new(private: Root) -> Self {
        Self {
            private,
            roots: vec![private],
            root_at: HashMap::from([(private, PRIVATE)]),
            things: HashMap::new(),
            lent: HashSet::new(),
            granted: HashMap::new(),
            unopened: HashMap::new(),
            types: HashMap::new(),
            named: Vec::new(),
            rows: HashMap::new(),
            below: HashMap::new(),
            out: HashMap::new(),
            left: HashMap::new(),
            reasons: BTreeMap::new(),
            own_out: BTreeMap::new(),
            own_fresh: Vec::new(),
            late: Vec::new(),
        }
    }

    pub const fn private(&self) -> Root {
        self.private
    }

    fn root(&mut self, root: Root) -> u32 {
        if let Some(at) = self.root_at.get(&root) {
            return *at;
        }
        // NOTE(ts): each root has a founding in the journal, so more than fit
        // here are more than the memory holds.
        let at = u32::try_from(self.roots.len()).unwrap_or(u32::MAX);
        self.roots.push(root);
        self.root_at.insert(root, at);
        at
    }

    fn named(&mut self, ty: &TypeName) -> u32 {
        let key = (Arc::clone(&ty.package), Arc::clone(&ty.name));
        if let Some(at) = self.types.get(&key) {
            return *at;
        }
        let at = u32::try_from(self.named.len()).unwrap_or(u32::MAX);
        self.named.push(known(ty));
        self.types.insert(key, at);
        at
    }

    fn known(&mut self, ty: &TypeName) -> Option<Known> {
        let at = self.named(ty);
        self.named.get(usize::try_from(at).ok()?)?.clone()
    }

    /// Notes what is known of a thing. `ty` is what its founding says.
    pub fn thing(&mut self, id: ThingId, ty: Option<&TypeName>, owner: Option<PrincipalId>) {
        let ty = ty.and_then(|ty| self.known(ty)).map(|known| known.now);
        self.things.insert(id, Thing { ty, owner });
    }

    /// Who owns the root at this index of [`Self::roots`].
    fn owner_at(&self, root: u32) -> Option<PrincipalId> {
        match self.roots.get(usize::try_from(root).ok()?)? {
            Root::Principal(owner) => Some(*owner),
            Root::Thing(id) => self.things.get(id)?.owner,
        }
    }

    /// Whether the owner of this store owns the root.
    pub fn writes_under(&self, root: &Root) -> bool {
        match root {
            Root::Principal(_) => *root == self.private,
            Root::Thing(id) => self.is_ours(id),
        }
    }

    /// Notes whether a node that is not of this store's owner may hold
    /// something of a thing of the owner now.
    pub fn lend(&mut self, thing: ThingId, is_lent: bool) {
        if is_lent {
            self.lent.insert(thing);
        } else {
            self.lent.remove(&thing);
        }
    }

    /// Whether a node that is not of this store's owner may hold something
    /// of the thing, which the owner of this store owns.
    pub fn is_lent(&self, thing: &ThingId) -> bool {
        self.lent.contains(thing)
    }

    /// Whether the owner of this store owns the thing.
    pub fn is_ours(&self, thing: &ThingId) -> bool {
        let owner = self.things.get(thing).and_then(|thing| thing.owner);
        owner.is_some() && owner == self.owner_at(PRIVATE)
    }

    /// Notes what the statements under a thing of another principal let this
    /// store write there now. A grant on one subject is not counted.
    ///
    /// `unopened` are the packages of this build that have no level under the
    /// thing.
    pub fn grant(&mut self, thing: ThingId, scopes: &[Scope], unopened: HashSet<Arc<str>>) {
        if scopes.is_empty() {
            self.granted.remove(&thing);
            self.unopened.remove(&thing);
            return;
        }
        if unopened.is_empty() {
            self.unopened.remove(&thing);
        } else {
            self.unopened.insert(thing, unopened);
        }
        let granted = if scopes.contains(&Scope::Root) {
            Granted::All
        } else {
            let types = scopes.iter().filter_map(|scope| match scope {
                Scope::Type(ty) => self.known(ty).map(|known| known.now),
                _ => None,
            });
            Granted::Types(types.collect())
        };
        self.granted.insert(thing, granted);
    }

    /// Whether this store writes rows of the type `ty` under the root: its
    /// owner owns the root, or a grant that stands lets it write the type.
    pub fn writes(&self, root: &Root, ty: &str) -> bool {
        let is_granted = |thing: &ThingId| match self.granted.get(thing) {
            Some(Granted::All) => true,
            Some(Granted::Types(types)) => types.contains(ty),
            None => false,
        };
        self.writes_under(root) || matches!(root, Root::Thing(thing) if is_granted(thing))
    }

    /// Whether another principal owns the root and has given the package no
    /// level there, so that this store cannot write a row of it there.
    pub fn is_unopened(&self, root: &Root, package: &str) -> bool {
        let Root::Thing(thing) = root else {
            return false;
        };
        let unopened = self.unopened.get(thing);
        unopened.is_some_and(|unopened| unopened.contains(package))
    }

    /// Whether the entry at `position` is a change of a row here.
    pub fn counts(&self, position: u64) -> bool {
        self.out.is_empty() || !self.out.contains_key(&position)
    }

    /// The root that the row is under. A row that was removed keeps it.
    pub fn home(&self, row: &RowKey) -> Option<Root> {
        let at = self.home_at(row)?;
        self.roots.get(usize::try_from(at).ok()?).copied()
    }

    fn home_at(&self, row: &RowKey) -> Option<u32> {
        self.rows.get(row)?.home.map(|(root, _)| root)
    }

    /// Whether the store knows that the row was removed: it has a home, and
    /// the newest change that counts there removes it. A row that is not here
    /// for another reason, as one that never came or one whose root this node
    /// reads no more, is not removed.
    pub fn is_removed(&self, row: &RowKey) -> bool {
        let Some(held) = self.rows.get(row) else {
            return false;
        };
        let Some((home, _)) = held.home else {
            return false;
        };
        let mut newest = held.candidates.iter().rev();
        let last = newest.find(|candidate| candidate.root == home && self.counts(candidate.at));
        last.is_some_and(|candidate| candidate.removes)
    }

    /// The rows with an entry under the thing that a node of its owner wrote
    /// while the row was not below a row of the thing: the row named a parent
    /// under another root, or none under this one. By type.
    ///
    /// Whoever is given the thing gets every entry under it, so such a row
    /// tells them what was written of it at that time. It stays such a row
    /// when it is removed, and when it names its first parent again.
    ///
    /// A parent counts where it is now: one that was not there when the entry
    /// was written and is under the thing now makes nothing of this.
    pub fn astray(&self, thing: &ThingId) -> BTreeMap<Arc<str>, HashSet<Arc<str>>> {
        let mut found: BTreeMap<Arc<str>, HashSet<Arc<str>>> = BTreeMap::new();
        let Some(root) = self.root_at.get(&Root::Thing(*thing)).copied() else {
            return found;
        };
        for (row, held) in &self.rows {
            if self.strays(root, held) {
                let rows = found.entry(Arc::clone(&row.0)).or_default();
                rows.insert(Arc::clone(&row.1));
            }
        }
        found
    }

    /// Whether an entry of the owner under `root` left the row with no parent
    /// under it, or with one under another root.
    fn strays(&self, root: u32, held: &Row) -> bool {
        // The parent that each way names, as the entries so far leave it.
        let mut names: Vec<Option<&RowKey>> = Vec::new();
        let mut is_first = true;
        for candidate in held.candidates.iter().filter(|held| held.root == root) {
            if !candidate.by_owner && !self.counts(candidate.at) {
                continue;
            }
            if self.ways_at(candidate.named).is_empty() {
                // A row of a root type is the root itself.
                return false;
            }
            if candidate.removes {
                names.clear();
                is_first = true;
                continue;
            }
            Self::name(&mut names, &candidate.parents);
            let is_judged = candidate.by_owner && (is_first || candidate.parents.is_asked());
            is_first = false;
            if !is_judged {
                continue;
            }
            let mut homes = names.iter().flatten().map(|parent| self.home_at(parent));
            let is_out = homes
                .clone()
                .any(|home| home.is_some_and(|home| home != root && home != PRIVATE));
            if is_out || !homes.any(|home| home == Some(root)) {
                return true;
            }
        }
        false
    }

    /// The ways of the type at this index of [`Self::named`].
    fn ways_at(&self, named: u32) -> &'static [Way] {
        let known = usize::try_from(named)
            .ok()
            .and_then(|at| self.named.get(at));
        let shared = known.and_then(|known| known.as_ref()?.shared);
        shared.map_or(&[], |shared| shared.ways)
    }

    /// Whether an entry of the row does not count. `name` is the one that the
    /// entries give its type.
    pub fn leaves_out(&self, package: &str, name: &str, id: &str) -> bool {
        if self.left.is_empty() {
            return false;
        }
        let named = self.types.get(&(package.into(), name.into()));
        named.is_some_and(|named| self.left.contains_key(&(*named, id.into())))
    }

    /// How many entries do not count, for each reason.
    pub const fn reasons(&self) -> &BTreeMap<Reason, u64> {
        &self.reasons
    }

    /// Every accepted entry that does not count, for a node that was opened
    /// again.
    pub fn left_out(&self) -> Turned {
        let left = self.out.values();
        left.filter(|out| out.reason != Reason::NotAccepted)
            .map(|out| (out.entry, true))
            .collect()
    }

    /// Why the entry takes no part, as far as it says so by itself.
    fn alone(&self, said: &Said, known: Option<&Known>) -> Option<Reason> {
        if !said.is_accepted {
            return Some(Reason::NotAccepted);
        }
        if &*said.ty.package == CONTROL {
            // What was decided is no row, and the node's rule reads it.
            return None;
        }
        let thing = match said.root {
            Root::Principal(_) if said.is_own && said.root == self.private => return None,
            Root::Principal(_) => return Some(Reason::Private),
            Root::Thing(id) => self.things.get(&id),
        };
        let (Some(known), Some(_)) = (known, &said.id) else {
            return Some(Reason::NoType);
        };
        let Some(shared) = known.shared else {
            return Some(Reason::NotShared);
        };
        if said.names_another {
            return Some(Reason::OtherId);
        }
        let ty = thing.and_then(|thing| thing.ty.as_deref());
        if !ty.is_some_and(|ty| shared.roots.contains(&ty)) {
            return Some(Reason::OtherThing);
        }
        // A row with one field that leads to a parent has none without it. A
        // row with several can still name one in a field that this entry
        // does not set.
        // The owner of a root says where its rows are, so a row of its node
        // can name no parent at all.
        let is_broken = !said.by_owner && said.parents.is_broken();
        (shared.ways.len() == 1 && is_broken).then_some(Reason::Parent)
    }

    /// Whether an entry of this node under the private root needs no look: it
    /// counts, and no other row asks for the root of its row.
    pub fn is_plain(&mut self, root: &Root, is_own: bool, ty: &TypeName) -> bool {
        *root == self.private && is_own && self.known(ty).is_none_or(|known| known.shared.is_none())
    }

    /// The changes of this store under roots of others that do not count.
    pub fn own_out(&self) -> impl Iterator<Item = &OwnOut> {
        self.own_out.values()
    }

    /// Those that came since this was last asked.
    pub fn take_own_out(&mut self) -> Vec<OwnOut> {
        let fresh = std::mem::take(&mut self.own_fresh).into_iter();
        fresh
            .filter_map(|at| self.own_out.get(&at).cloned())
            .collect()
    }

    /// The rows under the private root whose parent came after them and is
    /// under a thing, as far as they came to be so since this was last asked.
    /// Such a row stays under the private root: a row keeps the root of its
    /// first write. Its parents are under one thing, as [`crate::places`]
    /// asks of a row that it counts.
    pub fn take_late(&mut self) -> Vec<RowKey> {
        let mut late = std::mem::take(&mut self.late);
        late.sort_unstable();
        late.dedup();
        late.retain(|row| self.is_behind(row));
        late
    }

    /// Whether the row is live under the private root, and the parents that
    /// it names now are under one thing.
    fn is_behind(&self, row: &RowKey) -> bool {
        let Some(held) = self.rows.get(row) else {
            return false;
        };
        if held.home.map(|(home, _)| home) != Some(PRIVATE) {
            return false;
        }
        // The parent that each way names, as the entries that count leave it.
        let mut names: Vec<Option<&RowKey>> = Vec::new();
        let mut is_live = false;
        for candidate in &held.candidates {
            if candidate.root != PRIVATE || !self.counts(candidate.at) {
                continue;
            }
            is_live = !candidate.removes;
            if candidate.removes {
                names.clear();
            }
            Self::name(&mut names, &candidate.parents);
        }
        let homes = names
            .iter()
            .flatten()
            .filter_map(|parent| self.home_at(parent));
        let mut things = homes.filter(|home| *home != PRIVATE);
        let first = things.next();
        is_live && first.is_some() && things.all(|home| Some(home) == first)
    }

    /// Puts the parents that an entry names in the place of those that the
    /// entries before it named, each way for itself.
    fn name<'a>(names: &mut Vec<Option<&'a RowKey>>, parents: &'a Parents) {
        for (way, parent) in &parents.0 {
            let way = usize::try_from(*way).unwrap_or(usize::MAX);
            if names.len() <= way {
                names.resize(way.saturating_add(1), None);
            }
            if let Some(name) = names.get_mut(way) {
                *name = parent.as_ref();
            }
        }
    }

    fn note_own(&mut self, said: &Said, known: Option<&Known>) {
        let is_foreign = said.root != self.private;
        let is_out = said.is_own && !said.is_accepted && is_foreign;
        let Some(id) = said.id.as_ref().filter(|_| is_out) else {
            if !self.own_out.is_empty() {
                self.own_out.remove(&said.at);
            }
            return;
        };
        let name = known.map_or_else(|| Arc::clone(&said.ty.name), |known| Arc::clone(&known.now));
        let out = OwnOut {
            root: said.root,
            row: (name, Arc::clone(id)),
            entry: said.entry,
        };
        if self.own_out.insert(said.at, out).is_none() {
            self.own_fresh.push(said.at);
        }
    }

    /// Takes one stored change, or takes it again when it is on another shelf.
    /// `turned` gets the entries that the node has to leave out or take in.
    pub fn take(&mut self, said: Said, turned: &mut Turned) {
        let named = self.named(&said.ty);
        let known = self.known(&said.ty);
        let written = said.id.as_ref().map(|id| (named, Arc::clone(id)));
        self.note_own(&said, known.as_ref());
        let alone = self.alone(&said, known.as_ref());
        let row = known
            .as_ref()
            .filter(|known| known.shared.is_some())
            .and_then(|known| Some((Arc::clone(&known.now), Arc::clone(said.id.as_ref()?))));
        let Some(row) = row else {
            self.turn(said.at, said.entry, written, alone, turned);
            return;
        };
        if let Some(reason) = alone {
            let decided = self.rows.get_mut(&row).is_some_and(|held| {
                held.find(said.at).is_ok_and(|index| {
                    held.candidates.remove(index);
                    held.home.is_some_and(|(_, at)| at == said.at)
                })
            });
            self.turn(said.at, said.entry, written, Some(reason), turned);
            if decided {
                self.look_again(row, turned);
            }
            return;
        }
        for parent in said.parents.named() {
            let below = self.below.entry(parent.clone()).or_default();
            below.insert(row.clone());
        }
        let root = self.root(said.root);
        // A parent that is under a thing by now came before this entry was
        // counted and after its row was placed.
        let is_thing = |home: Option<u32>| home.is_some_and(|home| home != PRIVATE);
        if root == PRIVATE
            && said
                .parents
                .named()
                .any(|parent| is_thing(self.home_at(parent)))
        {
            self.late.push(row.clone());
        }
        let candidate = Candidate {
            at: said.at,
            entry: said.entry,
            named,
            root,
            parents: said.parents,
            by_owner: said.by_owner,
            removes: said.removes,
            settles: !(said.removes && root == PRIVATE),
        };
        let passes = self.passes(&candidate);
        let settles = passes && candidate.settles;
        let held = self.rows.entry(row.clone()).or_default();
        held.put(candidate);
        let decides = match held.home {
            Some((home, at)) => at == said.at || (settles && said.at < at && home != root),
            None => settles,
        };
        if decides {
            self.look_again(row, turned);
            return;
        }
        if settles
            && let Some((_, at)) = &mut held.home
            && said.at < *at
        {
            *at = said.at;
        }
        let home = held.home.map(|(home, _)| home);
        let why = reason(passes, home, root);
        self.turn(said.at, said.entry, written, why, turned);
    }

    /// Whether the entry passes the parent line, see the [module](self).
    fn passes(&self, candidate: &Candidate) -> bool {
        // Under the private root the parent decides nothing.
        if candidate.root == PRIVATE {
            return true;
        }
        if candidate.parents.named().next().is_none() {
            return true;
        }
        let owner = self.owner_at(candidate.root);
        // What the owner of this store wrote under a root of its own counts
        // on its nodes, whatever comes later.
        if candidate.by_owner && owner.is_some() && owner == self.owner_at(PRIVATE) {
            return true;
        }
        let mut is_under = false;
        for parent in candidate.parents.named() {
            match self.home_at(parent) {
                None => {}
                Some(root) if root == candidate.root => is_under = true,
                // A node that holds a root can name a row of its own.
                Some(PRIVATE) if !candidate.by_owner => {}
                // Nobody puts a row below a row of another owner.
                Some(root) if self.owner_at(root) != owner => return false,
                Some(_) if candidate.by_owner => {}
                Some(_) => return false,
            }
        }
        candidate.by_owner || is_under
    }

    /// Finds the home of a row again, and what counts of it. A row whose home
    /// is another one has the rows below it looked at too. A path of types
    /// ends at a root type, so this ends.
    fn look_again(&mut self, row: RowKey, turned: &mut Turned) {
        let mut rows = vec![row];
        while let Some(row) = rows.pop() {
            let Some(held) = self.rows.get(&row) else {
                continue;
            };
            let passes: Vec<bool> = held
                .candidates
                .iter()
                .map(|candidate| self.passes(candidate))
                .collect();
            let mut all = held.candidates.iter().zip(&passes);
            let home = all.find(|(candidate, passes)| **passes && candidate.settles);
            let home = home.map(|(candidate, _)| (candidate.root, candidate.at));
            let before = held.home.map(|(root, _)| root);
            let root = home.map(|(root, _)| root);
            let found: Vec<_> = held
                .candidates
                .iter()
                .zip(passes)
                .map(|(held, passes)| {
                    let written = (held.named, Arc::clone(&row.1));
                    let why = reason(passes, root, held.root);
                    (held.at, held.entry, written, why)
                })
                .collect();
            for (at, entry, written, why) in found {
                self.turn(at, entry, Some(written), why, turned);
            }
            if let Some(held) = self.rows.get_mut(&row) {
                held.home = home;
            }
            if before != root
                && let Some(below) = self.below.get(&row)
            {
                rows.extend(below.iter().cloned());
                if root.is_some_and(|root| root != PRIVATE) {
                    // Rows that were written before this one have their
                    // parent now. Those under the private root stay there.
                    let is_private = |row: &&RowKey| self.home_at(row) == Some(PRIVATE);
                    let late: Vec<_> = below.iter().filter(is_private).cloned().collect();
                    self.late.extend(late);
                }
            }
        }
    }

    fn turn(
        &mut self,
        at: u64,
        entry: EntryId,
        row: Option<Written>,
        reason: Option<Reason>,
        turned: &mut Turned,
    ) {
        if reason.is_none() && self.out.is_empty() {
            return;
        }
        let before = self.out.remove(&at);
        if let Some(before) = &before {
            if let Some(count) = self.reasons.get_mut(&before.reason) {
                *count = count.saturating_sub(1);
            }
            if let Some(row) = &before.row
                && let Some(count) = self.left.get_mut(row)
            {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.left.remove(row);
                }
            }
        }
        if let Some(reason) = reason {
            let count = self.reasons.entry(reason).or_default();
            *count = count.saturating_add(1);
            if let Some(row) = &row {
                let count = self.left.entry(row.clone()).or_default();
                *count = count.saturating_add(1);
            }
            self.out.insert(at, Out { entry, reason, row });
        }
        // The node shows nothing of one that it did not accept.
        let is_left = |reason: Reason| reason != Reason::NotAccepted;
        let was = before.is_some_and(|out| is_left(out.reason));
        let is = reason.is_some_and(is_left);
        if was != is {
            turned.push((entry, is));
        }
    }

    /// One change that the node holds, as this module takes it.
    pub fn of_held(&mut self, change: &HeldChange<'_>, at: u64, is_own: bool) -> Said {
        let ty = change.ty();
        let ways = self.ways(ty);
        Said {
            entry: change.entry(),
            at,
            root: change.root(),
            is_own,
            is_accepted: true,
            removes: change.removes(),
            ty: ty.clone(),
            names_another: change
                .sets(ID)
                .is_some_and(|value| is_other(value, change.subject())),
            id: id_of(change.subject()),
            by_owner: change.is_by_owner(),
            parents: parents_in(ways, |field| change.sets(field)),
        }
    }

    /// The change in `record`. `None` when it holds none that is of a row, as
    /// a statement of a node.
    pub fn of_record(
        &mut self,
        record: &Record,
        (at, root, is_own): (u64, Root, bool),
    ) -> Option<Said> {
        let Delivery::Full(entry) = record.delivery() else {
            return None;
        };
        let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
            return None;
        };
        let by_owner = matches!(change.by, ActsBy::Designation(_));
        let ways = self.ways(&change.ty);
        let sets = |field: &str| match &change.edit {
            Edit::Fields(edits) => edits
                .edits()
                .iter()
                .find(|edit| *edit.field == *field)
                .map(|edit| edit.value.as_ref().map(myko_entry::Payload::as_bytes)),
            Edit::Remove(_) => None,
        };
        let parents = parents_in(ways, sets);
        let names_another = sets(ID).is_some_and(|value| is_other(value, &change.subject));
        Some(Said {
            entry: record.header().id(),
            at,
            root,
            is_own,
            is_accepted: record.shelf == Shelf::Accepted,
            removes: matches!(change.edit, Edit::Remove(_)),
            id: id_of(&change.subject),
            names_another,
            ty: change.ty,
            by_owner,
            parents,
        })
    }

    /// The fields of the type that the parent line reads from an entry.
    fn ways(&mut self, ty: &TypeName) -> &'static [Way] {
        let shared = self.known(ty).and_then(|known| known.shared);
        shared.map_or(&[], |shared| shared.ways)
    }
}

/// Why an entry under `root` of a row does not count, whose home is `home`.
fn reason(passes: bool, home: Option<u32>, root: u32) -> Option<Reason> {
    if !passes {
        Some(Reason::Parent)
    } else if home.is_some_and(|home| home != root) {
        Some(Reason::Elsewhere)
    } else {
        None
    }
}

/// The field that holds the id of a row.
const ID: &str = "id";

/// Whether `value` is not the id of `subject`.
fn is_other(value: Option<&[u8]>, subject: &Subject) -> bool {
    let Subject::Entity(id) = subject else {
        return false;
    };
    value
        .and_then(|value| serde_json::from_slice::<Cow<'_, str>>(value).ok())
        .is_none_or(|named| *named != **id)
}

fn id_of(subject: &Subject) -> Option<Arc<str>> {
    match subject {
        Subject::Entity(id) => Some(Arc::clone(id)),
        Subject::Edge { .. } => None,
    }
}

/// One [`Counts`] for the callers, the node's thread and the history.
#[derive(Clone)]
pub struct Shared(Arc<RwLock<Counts>>);

impl Shared {
    pub fn new(private: Root) -> Self {
        Self(Arc::new(RwLock::new(Counts::new(private))))
    }

    pub fn read(&self) -> RwLockReadGuard<'_, Counts> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn write(&self) -> RwLockWriteGuard<'_, Counts> {
        self.0.write().unwrap_or_else(PoisonError::into_inner)
    }
}
