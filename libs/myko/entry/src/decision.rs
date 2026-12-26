//! One decision of an owner's sequence, and what proves one change of it.
//!
//! The hash of a decision is over the list that it is made under, the hash of
//! the one below and a tree with one leaf for each change. So whoever may read
//! one root gets its changes, each with its path in the tree, and learns
//! nothing of the others. No form here holds the number of a place.
//!
//! A decision has one list, since the list is in its hash. Votes of another
//! list are for another decision or for none.

use std::sync::Arc;

use crate::{
    bytes::{Malformed, Reader, Writer},
    content::Salt,
    hash::Digest,
    id::{DecisionId, PrincipalId, Root},
    key_removal::KeyRemoval,
    list_change::{Beside, ListChange},
    rounds::{Motion, RecordId},
    strict::{Ballot, MajorityRefused, NodeList, Proof, RecordVersion},
};

const CHANGE: &str = "change";
const LIST: &str = "list";
const BESIDE: &str = "beside-a-list";
const REMOVAL: &str = "removal-of-a-key";

/// An ordinary change, or a level: one record, and the change of it that this
/// one follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordChange {
    /// The decision that changed the record last. The founding when none did.
    pub last: DecisionId,
    /// One more than the version that `last` made current.
    pub version: RecordVersion,
    pub motion: Motion,
}

/// What a leaf says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Change(Box<RecordChange>),
    List(Box<ListChange>),
    /// The part of a change of the list that is for one root.
    Beside(Beside),
    Removal(Box<KeyRemoval>),
    /// A kind that this build does not read, or a form of one that it does. A
    /// voter holds a decision with it, hands it on, and signs nothing above.
    Unknown(Unknown),
}

/// A leaf that this build does not read, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    kind: Arc<str>,
    name: Arc<[u8]>,
    body: Arc<[u8]>,
}

impl Unknown {
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.kind
    }
}

/// One change of a decision, under one root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaf {
    pub root: Root,
    /// The decision that changed anything under `root` last. The founding when
    /// none did.
    pub last_in_root: DecisionId,
    pub act: Act,
}

impl Leaf {
    fn kind(&self) -> &str {
        match &self.act {
            Act::Change(_) => CHANGE,
            Act::List(_) => LIST,
            Act::Beside(_) => BESIDE,
            Act::Removal(_) => REMOVAL,
            Act::Unknown(unknown) => &unknown.kind,
        }
    }

    /// The name of what it changes. A decision has one leaf for each root,
    /// kind and name, in their order, so it changes nothing twice.
    fn name(&self) -> Arc<[u8]> {
        match &self.act {
            Act::Change(change) => change.motion.record(self.root).to_bytes().into(),
            Act::List(_) | Act::Beside(_) => Arc::default(),
            Act::Removal(removal) => removal.key.to_string().into_bytes().into(),
            Act::Unknown(unknown) => Arc::clone(&unknown.name),
        }
    }

    fn body(&self) -> Arc<[u8]> {
        let mut writer = Writer::new("myko/decision-leaf-body/1");
        match &self.act {
            Act::Change(change) => {
                writer.text(&change.last.to_string()).u64(change.version.0);
                change.motion.write(&mut writer);
            }
            Act::List(change) => change.write(&mut writer),
            Act::Beside(beside) => beside.write(&mut writer),
            Act::Removal(removal) => removal.write(&mut writer),
            Act::Unknown(unknown) => return Arc::clone(&unknown.body),
        }
        writer.finish().into()
    }

    fn order(&self) -> (Root, Arc<str>, Arc<[u8]>) {
        (self.root, self.kind().into(), self.name())
    }

    /// The record that it changes, when it is a change of one.
    #[must_use]
    pub fn record(&self) -> Option<RecordId> {
        match &self.act {
            Act::Change(change) => Some(change.motion.record(self.root)),
            _ => None,
        }
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.root.to_string())
            .text(&self.last_in_root.to_string())
            .text(self.kind())
            .bytes(&self.name())
            .bytes(&self.body());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let root = Root::parse(reader.text("a change's root")?)?;
        let last_in_root = DecisionId::parse(reader.text("the last decision of the root")?)?;
        let kind = reader.text("a change's kind")?;
        let name = reader.bytes("the name of what it changes")?;
        let body = reader.bytes("a change")?;
        let unknown = || {
            Act::Unknown(Unknown {
                kind: kind.into(),
                name: name.into(),
                body: body.into(),
            })
        };
        let act = match Act::read(kind, body) {
            Ok(Some(act)) => act,
            Ok(None) => unknown(),
            Err(malformed)
                if malformed.unknown_form().is_some()
                    || matches!(malformed, Malformed::UnknownFormat(_)) =>
            {
                unknown()
            }
            Err(malformed) => return Err(malformed),
        };
        let leaf = Self {
            root,
            last_in_root,
            act,
        };
        if *leaf.name() == *name {
            Ok(leaf)
        } else {
            Err(Malformed::Invalid("a change is named for what it changes"))
        }
    }

    fn hash(&self, salt: Salt) -> Digest {
        let mut writer = Writer::new("myko/decision-leaf/1");
        writer.bytes(&salt.0);
        self.write(&mut writer);
        Digest::of("myko/decision-leaf-hash/1", &writer.finish())
    }
}

impl Act {
    fn read(kind: &str, body: &[u8]) -> Result<Option<Self>, Malformed> {
        if ![CHANGE, LIST, BESIDE, REMOVAL].contains(&kind) {
            return Ok(None);
        }
        let mut reader = Reader::new(body, "myko/decision-leaf-body/1")?;
        let act = match kind {
            CHANGE => Self::Change(Box::new(RecordChange {
                last: DecisionId::parse(reader.text("the last change of the record")?)?,
                version: RecordVersion(reader.u64("the record version")?),
                motion: Motion::read(&mut reader)?,
            })),
            LIST => Self::List(Box::new(ListChange::read(&mut reader)?)),
            BESIDE => Self::Beside(Beside::read(&mut reader)?),
            _ => Self::Removal(Box::new(KeyRemoval::read(&mut reader)?)),
        };
        reader.finish()?;
        Ok(Some(act))
    }
}

/// The hash of two branches of the tree.
fn joined(left: Digest, right: Digest) -> Digest {
    let mut both = left.as_bytes().to_vec();
    both.extend_from_slice(right.as_bytes());
    Digest::of("myko/decision-tree/1", &both)
}

/// One decision: the list that it is made under, the hash of the one below, and
/// the changes. It may have none. Its random seed gives every leaf its own salt, so a holder of one
/// leaf cannot confirm a guess at another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    owner: PrincipalId,
    under: DecisionId,
    below: DecisionId,
    seed: Salt,
    leaves: Vec<Leaf>,
    id: DecisionId,
}

/// One step down the line of decisions: the list of a decision, what it names
/// below it, and the hash of its changes. With the owner that gives the
/// decision's own name, so nobody can make one up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepDown {
    pub(crate) under: DecisionId,
    pub below: DecisionId,
    pub(crate) tree: Digest,
}

impl StepDown {
    /// About how much one takes in a message.
    pub const BYTES: usize = 240;

    /// The decision that this is the step from.
    #[must_use]
    pub fn from(&self, owner: PrincipalId) -> DecisionId {
        Decision::named(owner, self.under, self.below, self.tree)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.under.to_string())
            .text(&self.below.to_string())
            .text(&self.tree.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            under: DecisionId::parse(reader.text("the list")?)?,
            below: DecisionId::parse(reader.text("the decision below")?)?,
            tree: Digest::parse(reader.text("the hash of the changes")?)?,
        })
    }
}

impl Decision {
    /// The decision right above `below`, made under the list named `under`.
    /// `None` when two leaves change the same thing.
    #[must_use]
    pub fn new(
        owner: PrincipalId,
        under: DecisionId,
        below: DecisionId,
        seed: Salt,
        mut leaves: Vec<Leaf>,
    ) -> Option<Self> {
        leaves.sort_by_cached_key(Leaf::order);
        Self::ordered(owner, under, below, seed, leaves)
    }

    fn ordered(
        owner: PrincipalId,
        under: DecisionId,
        below: DecisionId,
        seed: Salt,
        leaves: Vec<Leaf>,
    ) -> Option<Self> {
        let names: Vec<_> = leaves.iter().map(Leaf::order).collect();
        if !names
            .windows(2)
            .all(|pair| matches!(pair, [left, right] if left < right))
        {
            return None;
        }
        let tree = Self::top(Self::base(seed, &leaves));
        Some(Self {
            owner,
            under,
            below,
            seed,
            leaves,
            id: Self::named(owner, under, below, tree),
        })
    }

    fn named(owner: PrincipalId, under: DecisionId, below: DecisionId, tree: Digest) -> DecisionId {
        let mut writer = Writer::new("myko/decision/2");
        writer
            .text(&owner.to_string())
            .text(&under.to_string())
            .text(&below.to_string())
            .text(&tree.to_string());
        DecisionId(Digest::of("myko/decision-id/1", &writer.finish()))
    }

    fn salt(seed: Salt, at: usize) -> Salt {
        let mut writer = Writer::new("myko/decision-salt/1");
        writer
            .bytes(&seed.0)
            .u64(u64::try_from(at).unwrap_or(u64::MAX));
        Salt(*Digest::of("myko/decision-salt-hash/1", &writer.finish()).as_bytes())
    }

    /// The lowest row of the tree. It is filled up to a power of two with
    /// values that look like leaves, so a path tells how many changes there
    /// are within a factor of two and no better.
    fn base(seed: Salt, leaves: &[Leaf]) -> Vec<Digest> {
        let width = leaves.len().max(1).next_power_of_two();
        (0..width)
            .map(|at| {
                let salt = Self::salt(seed, at);
                leaves.get(at).map_or_else(
                    || Digest::of("myko/decision-no-leaf/1", &salt.0),
                    |leaf| leaf.hash(salt),
                )
            })
            .collect()
    }

    fn row_above(row: &[Digest]) -> Vec<Digest> {
        row.chunks(2)
            .filter_map(|pair| match pair {
                [left, right] => Some(joined(*left, *right)),
                _ => None,
            })
            .collect()
    }

    fn top(mut row: Vec<Digest>) -> Digest {
        while row.len() > 1 {
            row = Self::row_above(&row);
        }
        // NOTE(ts): the row has at least one value, by `Decision::base`.
        row.first()
            .copied()
            .unwrap_or_else(|| Digest::of("myko/decision-tree/1", &[]))
    }

    /// The step from this decision down to the one below.
    #[must_use]
    pub fn step(&self) -> StepDown {
        StepDown {
            under: self.under,
            below: self.below,
            tree: Self::top(Self::base(self.seed, &self.leaves)),
        }
    }

    #[must_use]
    pub const fn id(&self) -> DecisionId {
        self.id
    }

    #[must_use]
    pub const fn owner(&self) -> PrincipalId {
        self.owner
    }

    /// The name of the list that it is made under. Only that list's voters can
    /// finish it.
    #[must_use]
    pub const fn under(&self) -> DecisionId {
        self.under
    }

    #[must_use]
    pub const fn below(&self) -> DecisionId {
        self.below
    }

    #[must_use]
    pub const fn seed(&self) -> Salt {
        self.seed
    }

    #[must_use]
    pub fn leaves(&self) -> &[Leaf] {
        &self.leaves
    }

    /// Whether this build reads every change of it.
    #[must_use]
    pub fn is_read(&self) -> bool {
        !self
            .leaves
            .iter()
            .any(|leaf| matches!(leaf.act, Act::Unknown(_)))
    }

    /// The list that it makes, when it changes the list.
    #[must_use]
    pub fn list(&self) -> Option<&ListChange> {
        self.leaves.iter().find_map(|leaf| match &leaf.act {
            Act::List(change) => Some(&**change),
            _ => None,
        })
    }

    /// Each leaf with what proves it once `proof` is a majority: what an entry
    /// carries to those who may read its root.
    #[must_use]
    pub fn shown(&self, proof: &Proof) -> Vec<(Leaf, Backing)> {
        let mut rows = vec![Self::base(self.seed, &self.leaves)];
        while let Some(row) = rows.last().filter(|row| row.len() > 1) {
            rows.push(Self::row_above(row));
        }
        self.leaves
            .iter()
            .enumerate()
            .map(|(at, leaf)| {
                let path = rows
                    .iter()
                    .scan(at, |at, row| {
                        let is_right = *at % 2 == 1;
                        let beside = if is_right {
                            at.checked_sub(1)
                        } else {
                            at.checked_add(1)
                        };
                        *at /= 2;
                        beside
                            .and_then(|beside| row.get(beside))
                            .map(|digest| Turn {
                                is_right,
                                beside: *digest,
                            })
                    })
                    .collect();
                let backing = Backing {
                    under: self.under,
                    below: self.below,
                    salt: Self::salt(self.seed, at),
                    path,
                    proof: proof.sealed(),
                };
                (leaf.clone(), backing)
            })
            .collect()
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.owner.to_string())
            .text(&self.under.to_string())
            .text(&self.below.to_string())
            .bytes(&self.seed.0)
            .list(&self.leaves, |writer, leaf| leaf.write(writer));
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let owner = PrincipalId::parse(reader.text("the owner")?)?;
        let under = DecisionId::parse(reader.text("the list")?)?;
        let below = DecisionId::parse(reader.text("the decision below")?)?;
        let seed = Salt::read(reader)?;
        let leaves = reader.list("the changes", Leaf::read)?;
        Self::ordered(owner, under, below, seed, leaves).ok_or(Malformed::Invalid(
            "a decision changes each thing once, in order",
        ))
    }
}

/// One step of a path: the hash beside, and whether the way comes from the
/// right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Turn {
    is_right: bool,
    beside: Digest,
}

/// What proves to a reader that one change is in a finished decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backing {
    /// The name of the list that the decision is made under.
    pub under: DecisionId,
    pub below: DecisionId,
    salt: Salt,
    path: Vec<Turn>,
    pub proof: Proof,
}

impl Backing {
    /// The decision that `leaf` is a change of, by this path.
    #[must_use]
    pub fn decision(&self, owner: PrincipalId, leaf: &Leaf) -> DecisionId {
        let tree = self.path.iter().fold(leaf.hash(self.salt), |below, turn| {
            if turn.is_right {
                joined(turn.beside, below)
            } else {
                joined(below, turn.beside)
            }
        });
        Decision::named(owner, self.under, self.below, tree)
    }

    /// Checks that `leaf` is in a decision of `owner` that a majority of
    /// `nodes`, the list that it is made under, signed. Answers which one.
    ///
    /// # Errors
    ///
    /// As [`NodeList::verify_majority`].
    pub fn verify(
        &self,
        owner: PrincipalId,
        leaf: &Leaf,
        nodes: &NodeList,
    ) -> Result<DecisionId, MajorityRefused> {
        let decision = self.decision(owner, leaf);
        let ballot = self.proof.ballot(owner, self.under, decision);
        nodes.verify_majority(&ballot, self.proof.votes())?;
        Ok(decision)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.under.to_string())
            .text(&self.below.to_string())
            .bytes(&self.salt.0)
            .list(&self.path, |writer, turn| {
                writer
                    .tag(u8::from(turn.is_right))
                    .bytes(turn.beside.as_bytes());
            });
        self.proof.write(writer);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            under: DecisionId::parse(reader.text("the list")?)?,
            below: DecisionId::parse(reader.text("the decision below")?)?,
            salt: Salt::read(reader)?,
            path: reader.list("the path", |reader| {
                Ok(Turn {
                    is_right: match reader.tag("a side")? {
                        0 => false,
                        1 => true,
                        _ => return Err(Malformed::Invalid("a side is left or right")),
                    },
                    beside: Digest::of_bytes(reader.bytes("a hash of the path")?)?,
                })
            })?,
            proof: Proof::read(reader)?,
        })
    }
}

/// A decision with the votes that finished it. Whoever holds the list that it is
/// made under checks it alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub decision: Decision,
    pub proof: Proof,
}

impl Finished {
    /// Checks the votes against `nodes`, which is the list named `list`.
    ///
    /// # Errors
    ///
    /// Refuses a decision that is made under another list, and what
    /// [`NodeList::verify_majority`] refuses.
    pub fn verify(&self, list: DecisionId, nodes: &NodeList) -> Result<(), MajorityRefused> {
        if self.decision.under != list {
            return Err(MajorityRefused::OtherList(self.decision.under));
        }
        nodes.verify_majority(&self.ballot(), self.proof.votes())
    }

    /// What each of the votes signs.
    #[must_use]
    pub const fn ballot(&self) -> Ballot {
        let Decision {
            owner, under, id, ..
        } = self.decision;
        self.proof.ballot(owner, under, id)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        self.decision.write(writer);
        self.proof.write(writer);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            decision: Decision::read(reader)?,
            proof: Proof::read(reader)?,
        })
    }

    /// The name a node stores the decision at `place` of the line of `owner`
    /// under. The number is this node's own, and no message holds it.
    #[must_use]
    pub fn name(owner: PrincipalId, place: u64) -> Vec<u8> {
        let mut writer = Writer::new(FINISHED_NAME);
        writer.text(&owner.to_string()).u64(place);
        writer.finish()
    }

    /// The owner and the place that `name` is for. `None` when it is another
    /// kind of name.
    ///
    /// # Errors
    ///
    /// Refuses a name of this kind that [`Finished::name`] did not give.
    pub fn place_of(name: &[u8]) -> Result<Option<(PrincipalId, u64)>, Malformed> {
        let Ok(mut reader) = Reader::new(name, FINISHED_NAME) else {
            return Ok(None);
        };
        let owner = PrincipalId::parse(reader.text("the owner")?)?;
        let place = reader.u64("the place")?;
        reader.finish()?;
        Ok(Some((owner, place)))
    }

    /// The bytes a journal stores, which end in their own hash.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/finished-decision/2");
        self.write(&mut writer);
        crate::rounds::seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(crate::rounds::unseal(bytes)?, "myko/finished-decision/2")?;
        let finished = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(finished)
    }
}

const FINISHED_NAME: &str = "myko/line-decision/1";

/// A change of the list or a removal of a key, as an entry carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub owner: PrincipalId,
    pub leaf: Leaf,
    pub backing: Backing,
}

impl Decided {
    /// The decision that this is a change of.
    #[must_use]
    pub fn decision(&self) -> DecisionId {
        self.backing.decision(self.owner, &self.leaf)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.text(&self.owner.to_string());
        self.leaf.write(writer);
        self.backing.write(writer);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let owner = PrincipalId::parse(reader.text("the owner")?)?;
        let leaf = Leaf::read(reader)?;
        if matches!(leaf.act, Act::Change(_)) {
            return Err(Malformed::Invalid(
                "a change of a record is carried as a change",
            ));
        }
        Ok(Self {
            owner,
            leaf,
            backing: Backing::read(reader)?,
        })
    }
}

/// What a decided change of a record says beside the change: where it stands
/// in its record, and what proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strict {
    pub last_in_root: DecisionId,
    pub last: DecisionId,
    pub version: RecordVersion,
    pub backing: Backing,
}

impl Strict {
    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.last_in_root.to_string())
            .text(&self.last.to_string())
            .u64(self.version.0);
        self.backing.write(writer);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            last_in_root: DecisionId::parse(reader.text("the last decision of the root")?)?,
            last: DecisionId::parse(reader.text("the last change of the record")?)?,
            version: RecordVersion(reader.u64("the record version")?),
            backing: Backing::read(reader)?,
        })
    }

    /// The leaf that this and `motion` are, under `root`.
    #[must_use]
    pub fn leaf(&self, root: Root, motion: Motion) -> Leaf {
        Leaf {
            root,
            last_in_root: self.last_in_root,
            act: Act::Change(Box::new(RecordChange {
                last: self.last,
                version: self.version,
                motion,
            })),
        }
    }
}
