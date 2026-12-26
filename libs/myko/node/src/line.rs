//! The line: the finished decisions of one owner that a voter holds, each
//! above the one before, and what they come to.
//!
//! Everything a voter asks before it signs is answered from here and from the
//! proposal. So two voters that hold the same line judge a proposal alike.
//! The decisions themselves lie in the journal.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    Act, Beside, ChainHead, ChainId, Chains, Decision, DecisionId, Finished, Following,
    ListRefused, MajorityRefused, Majors, Malformed, NodeId, NodeList, PrincipalId, PublicKey,
    RecordChange, RecordId, RecordVersion, RemovalRefused, Root,
};

/// Why a finished decision is not the next one of a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotTaken {
    /// The line holds it.
    Held,
    /// It is above a decision that the line does not hold.
    AboveUnknown,
    /// It is above an older decision, and is not the one that the line holds
    /// there.
    ///
    /// TODO(ts): with recovery there are two lines then, and the rule of the
    /// higher key says which stands.
    OtherLine,
    Unproved(MajorityRefused),
}

/// Why no voter signs a decision as the next one of its line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecisionRefused {
    #[error("the decision is made under another list than the one in force for its place")]
    OtherList,
    #[error("no node reads a change of it: {0}")]
    Unsound(Malformed),
    #[error("a change does not name the last decision under its root")]
    NotTheLastOfItsRoot(Root),
    #[error("a change does not name the last change of its record")]
    NotTheLastOfItsRecord(Box<RecordId>),
    #[error("the change lowers a level that is decided")]
    LowersALevel,
    #[error("no majority said that it reads the level: {0}")]
    NotReady(MajorityRefused),
    #[error("the change of the list is not valid: {0}")]
    List(#[from] ListRefused),
    #[error("the part of a change of the list comes without it, or under another root")]
    Misplaced,
    #[error("the removal of a key is not valid: {0}")]
    Removal(#[from] RemovalRefused),
}

/// The last change of one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastChange {
    pub decision: DecisionId,
    pub version: RecordVersion,
}

pub struct Line {
    owner: PrincipalId,
    newest: DecisionId,
    /// The place of each decision, counted from the founding, which is at 0.
    places: BTreeMap<DecisionId, u64>,
    /// The founding's list.
    first: (DecisionId, NodeList),
    /// Every later list, by the place of the decision that made it.
    lists: BTreeMap<u64, (DecisionId, NodeList)>,
    roots: BTreeMap<Root, DecisionId>,
    records: BTreeMap<RecordId, LastChange>,
    levels: BTreeMap<Root, BTreeMap<Arc<str>, u32>>,
    /// The heads that changes of the list name, by chain. They bind every
    /// later voter as its own receipts do.
    bound: BTreeMap<ChainId, BTreeSet<ChainHead>>,
    /// The keys that a decision removed, for every root of the owner.
    removed: BTreeSet<PublicKey>,
    /// The first decision that this build does not read. It signs nothing
    /// above one.
    unread: Option<DecisionId>,
}

impl Line {
    /// The line that has the founding and nothing above it.
    pub fn founded(owner: PrincipalId, nodes: NodeList) -> Self {
        let founding = DecisionId::founding(&owner);
        Self {
            owner,
            newest: founding,
            places: BTreeMap::from([(founding, 0)]),
            first: (founding, nodes),
            lists: BTreeMap::new(),
            roots: BTreeMap::new(),
            records: BTreeMap::new(),
            levels: BTreeMap::new(),
            bound: BTreeMap::new(),
            removed: BTreeSet::new(),
            unread: None,
        }
    }

    pub const fn owner(&self) -> PrincipalId {
        self.owner
    }

    pub const fn newest(&self) -> DecisionId {
        self.newest
    }

    /// The place of the newest decision.
    pub fn height(&self) -> u64 {
        self.places.get(&self.newest).copied().unwrap_or(0)
    }

    pub fn place_of(&self, decision: &DecisionId) -> Option<u64> {
        self.places.get(decision).copied()
    }

    /// The list in force for the next place, and its name.
    pub fn list(&self) -> (DecisionId, &NodeList) {
        self.list_at(self.height())
    }

    /// The list that is in force once the decision at `place` is finished.
    pub fn list_at(&self, place: u64) -> (DecisionId, &NodeList) {
        self.lists
            .range(..=place)
            .next_back()
            .map_or((self.first.0, &self.first.1), |(_, (name, nodes))| {
                (*name, nodes)
            })
    }

    /// The list with this name.
    pub fn list_named(&self, name: &DecisionId) -> Option<&NodeList> {
        if *name == self.first.0 {
            return Some(&self.first.1);
        }
        self.lists
            .get(self.places.get(name)?)
            .map(|(_, nodes)| nodes)
    }

    pub const fn unread(&self) -> Option<DecisionId> {
        self.unread
    }

    /// The decision that changed anything under `root` last.
    pub fn last_in(&self, root: &Root) -> DecisionId {
        self.roots
            .get(root)
            .copied()
            .unwrap_or_else(|| DecisionId::founding(&self.owner))
    }

    /// The last change of `record`. The founding at version 0 when none was.
    pub fn last_of(&self, record: &RecordId) -> LastChange {
        self.records
            .get(record)
            .copied()
            .unwrap_or_else(|| LastChange {
                decision: DecisionId::founding(&self.owner),
                version: RecordVersion(0),
            })
    }

    /// Every root that a decision changed.
    pub fn roots(&self) -> impl Iterator<Item = &Root> {
        self.roots.keys()
    }

    /// The heads of `chain` that changes of the list name.
    pub fn bound_in(&self, chain: &ChainId) -> Vec<ChainHead> {
        self.bound
            .get(chain)
            .into_iter()
            .flatten()
            .copied()
            .collect()
    }

    /// Whether a decision removed `key`.
    pub fn is_removed(&self, key: &PublicKey) -> bool {
        self.removed.contains(key)
    }

    /// Whether `node` was a voter for some place after `place`, or is one now.
    /// What it lacks is what it is owed up to there.
    pub fn is_owed(&self, node: &NodeId, place: u64) -> bool {
        self.list_at(place).1.voter(node).is_some()
    }

    /// Takes `finished` as the next decision, once its votes are checked.
    /// Its changes are not judged again: a majority of its list did.
    pub fn take(&mut self, finished: &Finished) -> Result<u64, NotTaken> {
        let decision = &finished.decision;
        if self.places.contains_key(&decision.id()) {
            return Err(NotTaken::Held);
        }
        if decision.owner() != self.owner || !self.places.contains_key(&decision.below()) {
            return Err(NotTaken::AboveUnknown);
        }
        if decision.below() != self.newest {
            return Err(NotTaken::OtherLine);
        }
        let (name, nodes) = self.list();
        finished.verify(name, nodes).map_err(NotTaken::Unproved)?;
        Ok(self.add(decision))
    }

    /// Adds a decision whose votes are known to hold: one of this node's own
    /// journal, or one that it finished itself.
    pub fn add(&mut self, decision: &Decision) -> u64 {
        let id = decision.id();
        // NOTE(ts): a place is a count of commits, so it never gets there.
        let place = self.height().saturating_add(1);
        self.places.insert(id, place);
        self.newest = id;
        if !decision.is_read() {
            self.unread.get_or_insert(id);
        }
        for leaf in decision.leaves() {
            self.roots.insert(leaf.root, id);
            match &leaf.act {
                Act::Change(change) => self.add_change(leaf.root, change, id),
                Act::List(change) => {
                    self.lists.insert(place, (id, change.nodes.clone()));
                }
                Act::Beside(beside) => self.bind(beside),
                Act::Removal(removal) => {
                    self.removed.insert(removal.key);
                }
                Act::Unknown(_) => {}
            }
        }
        place
    }

    fn add_change(&mut self, root: Root, change: &RecordChange, id: DecisionId) {
        self.records.insert(
            change.motion.record(root),
            LastChange {
                decision: id,
                version: change.version,
            },
        );
        for (package, level) in change.motion.levels().iter().flat_map(Majors::get) {
            self.levels
                .entry(root)
                .or_default()
                .insert(Arc::clone(package), *level);
        }
    }

    fn bind(&mut self, beside: &Beside) {
        for head in beside.heads() {
            self.bound.entry(head.chain).or_default().insert(*head);
        }
    }

    /// Whether `decision`, which this build reads, may be the next one. It is
    /// judged by the decision and by this line. A removal of a key is judged by
    /// the entries that it names as well, which `chains` holds or lacks.
    pub fn admits(&self, decision: &Decision, chains: &dyn Chains) -> Result<(), DecisionRefused> {
        if decision.under() != self.list().0 {
            return Err(DecisionRefused::OtherList);
        }
        for leaf in decision.leaves() {
            if leaf.last_in_root != self.last_in(&leaf.root) {
                return Err(DecisionRefused::NotTheLastOfItsRoot(leaf.root));
            }
            match &leaf.act {
                Act::Change(change) => self.admits_change(leaf.root, change)?,
                Act::List(_) if leaf.root != Root::Principal(self.owner) => {
                    return Err(DecisionRefused::Misplaced);
                }
                Act::List(_) => self.admits_list(decision)?,
                Act::Beside(_) if decision.list().is_none() => {
                    return Err(DecisionRefused::Misplaced);
                }
                Act::Removal(removal) => {
                    let has_own_root = decision.leaves().iter().any(|other| {
                        other.root == Root::Principal(self.owner)
                            && matches!(&other.act, Act::Removal(it) if it.key == removal.key)
                    });
                    if !has_own_root {
                        return Err(RemovalRefused::OwnRootLeftOut.into());
                    }
                    let chain = ChainId::of(&removal.key, &leaf.root);
                    removal.verify(
                        self.owner,
                        leaf.root,
                        self.newest,
                        self.list().1,
                        &self.bound_in(&chain),
                        chains,
                    )?;
                }
                Act::Beside(_) | Act::Unknown(_) => {}
            }
        }
        Ok(())
    }

    fn admits_change(&self, root: Root, change: &RecordChange) -> Result<(), DecisionRefused> {
        let motion = &change.motion;
        motion.check().map_err(DecisionRefused::Unsound)?;
        let record = motion.record(root);
        let last = self.last_of(&record);
        if change.last != last.decision || Some(change.version) != last.version.next() {
            return Err(DecisionRefused::NotTheLastOfItsRecord(Box::new(record)));
        }
        if self.lowers(&root, change) {
            return Err(DecisionRefused::LowersALevel);
        }
        let following = Following {
            owner: self.owner,
            root,
            last: last.decision,
        };
        motion
            .verify_ready(&following, self.list().1)
            .map_err(DecisionRefused::NotReady)
    }

    /// The level of `package` under `root` that a decision set last.
    pub fn level_of(&self, root: &Root, package: &str) -> Option<u32> {
        self.levels.get(root)?.get(package).copied()
    }

    fn lowers(&self, root: &Root, change: &RecordChange) -> bool {
        change
            .motion
            .levels()
            .iter()
            .flat_map(Majors::get)
            .any(|(package, to)| self.level_of(root, package).is_some_and(|was| *to < was))
    }

    fn admits_list(&self, decision: &Decision) -> Result<(), DecisionRefused> {
        let Some(change) = decision.list() else {
            return Ok(());
        };
        let beside: BTreeMap<Root, &Beside> = decision
            .leaves()
            .iter()
            .filter_map(|leaf| match &leaf.act {
                Act::Beside(beside) => Some((leaf.root, beside)),
                _ => None,
            })
            .collect();
        if self.roots().any(|root| !beside.contains_key(root)) {
            return Err(ListRefused::RootLeftOut.into());
        }
        let (name, nodes) = self.list();
        change.verify(self.owner, self.newest, name, nodes, beside)?;
        Ok(())
    }

    /// Whether `node`, with `key`, is on the list in force under `admission`.
    pub fn names(&self, node: &NodeId, key: &PublicKey, admission: myko_entry::Admission) -> bool {
        self.list()
            .1
            .member(node)
            .is_some_and(|member| member.key == *key && member.admission == admission)
    }
}
