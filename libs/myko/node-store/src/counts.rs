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
//! | The thing is of the root type that the type is under. | [`Reason::OtherThing`] |
//! | The parent that it names is under the same root. | [`Reason::Parent`] |
//! | Its root is the home of the row. | [`Reason::Elsewhere`] |
//!
//! Under the private root everything that this node wrote counts, and nothing
//! else does. So what another node sends takes no part in a local row.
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

use myko::item::{SharedAt, TypeKind, item_origin, root_type, type_kind};
use myko_entry::{
    CONTROL, Content, Delivery, Edit, EntryId, Opened, Root, Scope, Subject, ThingId, TypeName,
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

/// What an entry says of its row's parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parent {
    /// It does not name the field that leads to the parent.
    Unsaid,
    Named(Arc<str>),
    /// It deletes the field, or sets it to no id.
    Broken,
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
    pub parent: Parent,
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
    root: &'static str,
    /// The type of the parent, and the field that names it.
    below: Option<(&'static str, &'static str)>,
}

struct Thing {
    /// The name that the type of the founding has now.
    ty: Option<Arc<str>>,
    /// Whether the owner of this store owns it.
    is_ours: bool,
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
    parent: Parent,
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
        TypeKind::Shared(at) => root_type(&now).map(|root| SharedType {
            root,
            below: match at {
                SharedAt::Root => None,
                SharedAt::Below { parent, field, .. } => Some((parent, field)),
            },
        }),
        TypeKind::Local | TypeKind::Transient => None,
    };
    Some(Known { now, shared })
}

/// The id in the JSON of a field.
fn parent_in(value: Option<&[u8]>) -> Parent {
    value
        .and_then(|value| serde_json::from_slice::<String>(value).ok())
        .map_or(Parent::Broken, |id| Parent::Named(id.into()))
}

impl Counts {
    fn new(private: Root) -> Self {
        Self {
            private,
            roots: vec![private],
            root_at: HashMap::from([(private, PRIVATE)]),
            things: HashMap::new(),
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
    pub fn thing(&mut self, id: ThingId, ty: Option<&TypeName>, is_ours: bool) {
        let ty = ty.and_then(|ty| self.known(ty)).map(|known| known.now);
        self.things.insert(id, Thing { ty, is_ours });
    }

    /// Whether the owner of this store owns the root.
    pub fn writes_under(&self, root: &Root) -> bool {
        match root {
            Root::Principal(_) => *root == self.private,
            Root::Thing(id) => self.things.get(id).is_some_and(|thing| thing.is_ours),
        }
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

    /// The parent that the last change which names one names.
    pub fn parent_of(&self, row: &RowKey) -> Option<Arc<str>> {
        let mut last = self.rows.get(row)?.candidates.iter().rev();
        last.find_map(|held| match &held.parent {
            Parent::Named(id) if self.counts(held.at) => Some(Arc::clone(id)),
            _ => None,
        })
    }

    /// Whether the last change of the row that counts removed it.
    pub fn is_removed(&self, row: &RowKey) -> bool {
        self.rows.get(row).is_some_and(|row| {
            let mut last = row.candidates.iter().rev();
            last.find(|held| self.counts(held.at))
                .is_some_and(|last| last.removes)
        })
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
        if ty != Some(shared.root) {
            return Some(Reason::OtherThing);
        }
        (shared.below.is_some() && said.parent == Parent::Broken).then_some(Reason::Parent)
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
        if let (Parent::Named(id), Some((parent, _))) =
            (&said.parent, known.and_then(|known| known.shared?.below))
        {
            let parent: RowKey = (parent.into(), Arc::clone(id));
            self.below.entry(parent).or_default().insert(row.clone());
        }
        let root = self.root(said.root);
        let candidate = Candidate {
            at: said.at,
            entry: said.entry,
            named,
            root,
            parent: said.parent,
            // The removal under an earlier name follows the write under the new
            // one.
            removes: said.removes && said.ty.name == row.0,
            settles: !(said.removes && root == PRIVATE),
        };
        let passes = self.passes(&row, &candidate);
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

    /// Whether the parent that the entry names is under its root.
    fn passes(&self, (ty, _): &RowKey, candidate: &Candidate) -> bool {
        // Under the private root the parent decides nothing.
        if candidate.root == PRIVATE {
            return true;
        }
        let Parent::Named(id) = &candidate.parent else {
            return true;
        };
        let TypeKind::Shared(SharedAt::Below { parent, .. }) = type_kind(ty) else {
            return true;
        };
        self.home_at(&(parent.into(), Arc::clone(id))) == Some(candidate.root)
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
                .map(|candidate| self.passes(&row, candidate))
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
        let field = self.parent_field(ty);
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
            parent: field
                .and_then(|field| change.sets(field))
                .map_or(Parent::Unsaid, parent_in),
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
        let field = self.parent_field(&change.ty);
        let sets = |field: &str| match &change.edit {
            Edit::Fields(edits) => edits
                .edits()
                .iter()
                .find(|edit| *edit.field == *field)
                .map(|edit| edit.value.as_ref().map(myko_entry::Payload::as_bytes)),
            Edit::Remove(_) => None,
        };
        let parent = field.and_then(sets).map_or(Parent::Unsaid, parent_in);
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
            parent,
        })
    }

    fn parent_field(&mut self, ty: &TypeName) -> Option<&'static str> {
        Some(self.known(ty)?.shared?.below?.1)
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
