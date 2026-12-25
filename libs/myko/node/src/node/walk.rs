//! Walks: what a node copies, how it finds what it lacks, and how it knows
//! that its copy is complete.
//!
//! A node wants parts of a root. It is given every header of the chains that
//! have something of them, and the content of what is of the parts. A header
//! that it holds alone may hide a change of a part, so it is a gap until the
//! node knows better.
//!
//! What it learns of a header is a fact about that one entry: that it is
//! outside a part that never changes what it covers, or which entity it
//! changes and where it places it. That stays true whatever happens later,
//! so it does not matter what the source had seen, nor in which order
//! sources were walked. No source says how far it is, and none is asked to.
//!
//! What an entity contains is worked out here, from the entries held here.
//! So that this can be done, a node follows every entity that any entry it
//! knows of ever placed in the start, whoever knows where it is now.
//!
//! Only a node on the owner's list is believed about what a header hides.
//! Every other source gives entries, which carry their own proof, and
//! what it says serves to ask it for more and is not noted. What a walk may
//! cost the asker is set by [`Limits`], whatever a source says.
//!
//! A source keeps nothing about its askers. An asker works out what to ask
//! from what it holds, and notes after each reply how far it came. So a walk
//! that stops anywhere goes on from there, and one that is always cut still
//! comes to every chain.

mod asker;
mod facts;
mod run;
mod source;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Bound,
    sync::Arc,
};

use myko_entry::{
    Bookmark, ChainHead, ChainId, Change, Content, EntityRef, EntryId, Extent, Malformed, Part,
    PublicKey, Root, Scope, Sequence, Signer, Spots, Statement, Subject, TypeName, decode_labels,
};
use myko_journal::{Journal, JournalError, Note, NoteEdit};

use self::facts::Labels;
use super::Node;
use crate::{
    standing::{Body, Kept},
    verdict::{Awaiting, Verdict},
};

/// Something a node knows it lacks, so an answer over a part of a root may
/// not be the whole one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    /// The journal failed and the node is stopped, so it knows nothing now.
    Stopped,
    /// This node did not found the root, and walked no node of the owner to
    /// its end that did or that walked one in turn.
    NeverWalked,
    /// The first entry of the chain that is held as a header alone and may
    /// be of the part.
    Withheld { chain: ChainId, number: Sequence },
    /// A receipt names an entry that this node does not hold.
    Behind(ChainHead),
    /// An entry that waits for another one, or for a build that reads it.
    Unjudged(EntryId),
    /// This was in the start of the part at some time, and not all of its
    /// history is held. Of the start itself it can also say that this build
    /// does not know what any entity is contained in.
    Moving(EntityRef),
}

/// An answer, with what the node knows it lacks to be sure of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer<T> {
    pub value: T,
    /// Empty when the answer is complete.
    pub gaps: Vec<Gap>,
}

impl<T> Answer<T> {
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.gaps.is_empty()
    }
}

/// How the node judged one entry that a walk brought.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    pub entry: EntryId,
    pub chain: ChainId,
    pub number: Option<Sequence>,
    pub verdict: Verdict,
}

/// What a source that is not believed yet may cost the node that asks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// How many replies of a walk may bring nothing that this node believes.
    /// An entry that it believes gives one back.
    pub idle: u64,
    /// The bytes of entries that this node keeps of one source and does not
    /// believe: those of a signer that nothing names, those that are refused
    /// or held, and those that wait. Another walk from the same source has
    /// what the last one left of it, and what is believed by then takes none.
    /// What a source says of headers takes as much again while a walk is open.
    pub unproved: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            idle: 1_024,
            unproved: 8 << 20,
        }
    }
}

/// What a source did that no node does which answers as it should.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// It used up the replies that may bring nothing this node believes, as
    /// [`Limits::idle`] has it.
    NothingBelieved,
    /// It answered with something that is no answer to what it was asked.
    NoAnswer,
}

/// Why a walk is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The source was asked for everything this node lacked when the last
    /// pass over it began. What [`Node::missing`] still names, this source
    /// did not give. [`Walk::is_resumed`] says whether an earlier walk began
    /// that pass.
    Through,
    /// The source answers nothing of the root. It may do so later.
    Refused,
    /// The node went past a chain that it did not take the entries of, or the
    /// source did not give again what the node could not take at first, or it
    /// was told to copy nothing more of the root. No fault of the source
    /// shows. A later walk begins again.
    BrokenOff,
    /// The source gave more that this node does not believe than
    /// [`Limits::unproved`] has room for, and the walk went on without it. No
    /// fault of the source shows. It may be that another one gives what the
    /// entries rest on, or that the room is too small.
    Full,
    /// The source does not answer as a node does. Another one is worth
    /// asking.
    Fault(Fault),
}

/// How much of what it asks a walk goes through until it comes to the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// All of it, by this walk alone.
    First,
    /// It began where another one was cut. A pass over all of it follows.
    Rest,
    /// All of it, once more. It is the last one.
    Again,
    /// The same, begun by an earlier walk that was cut in it.
    Resumed,
}

#[derive(Debug, Clone, Default)]
struct Owed {
    /// Whether each was given whole.
    named: BTreeMap<EntryId, bool>,
    /// Whether there were more than there was room to name.
    is_more: bool,
}

/// The entries of one chain that come before the ends of its branches.
#[derive(Debug, Clone, Default)]
struct Passed {
    all: BTreeSet<EntryId>,
    /// How far back that goes from each end.
    upto: BTreeMap<EntryId, EntryId>,
}

/// One walk from one source, on the asker's side. A new one goes on where a
/// lost one stopped, after the last reply that the node took.
#[derive(Debug)]
pub struct Walk {
    root: Root,
    source: PublicKey,
    limits: Limits,
    stage: Stage,
    pass: Pass,
    /// The source gave what it has of the chains up to this one.
    after: Option<ChainId>,
    /// The last chain of the current ask. `None` is up to the last there is.
    until: Option<ChainId>,
    /// Whether the last ask was for the foundings too. They come before the
    /// chains, so where such a reply ends says nothing of a chain.
    bare: bool,
    /// Whether the asker did not take what the source gave of a chain, and
    /// went on with the next one.
    skipped: bool,
    /// The bytes of the least entry that there was no room for.
    unfit: Option<usize>,
    /// How many of the queue the next ask names at the most, by what the last
    /// reply got through.
    pace: Option<usize>,
    /// The entries to list for a chain of which the source knew no entry
    /// this node listed: older ones too, and at last none.
    known: BTreeMap<ChainId, Vec<EntryId>>,
    /// The entries this source gave of a chain where it lacks some that this
    /// node listed. It knows these, so they are listed too.
    shared: BTreeMap<ChainId, BTreeSet<EntryId>>,
    /// What comes before those, as far as it was looked at.
    passed: BTreeMap<ChainId, Passed>,
    /// Chains whose signer nothing names, that the source gave all the same
    /// and this node holds an entry of.
    strange: BTreeSet<ChainId>,
    /// The entries that the last ask listed.
    tips: BTreeMap<ChainId, BTreeSet<EntryId>>,
    /// The parts that the last ask was for.
    parts: Vec<Part>,
    /// What the source answers next if it goes on by itself after the last
    /// reply.
    next: Option<run::Next>,
    /// The parts that the source knows from the founding on, by every reply
    /// so far.
    walked: Option<BTreeSet<Part>>,
    /// The replies so far that brought nothing.
    spent: u64,
    /// The bytes that this node still keeps of the source without believing
    /// them.
    room: usize,
    /// Entries that the source gave and this node could not take, for want of
    /// the one before them or of room. It has to give them again before the
    /// walk is through.
    owed: Owed,
    /// Whether the room was counted anew for the current reply.
    recounted: bool,
    /// The bytes that are left for what the source says of headers, and for
    /// what it still owes.
    says: usize,
    /// What is left to ask about.
    queue: VecDeque<Item>,
    asked: Vec<Item>,
    /// What a source that is not believed said of headers. It serves to ask
    /// for them and explains nothing.
    labels: Labels,
    /// What it, or a label it gave, placed in what.
    placed: BTreeMap<EntityRef, BTreeSet<EntityRef>>,
    /// Headers whose source does not know what places the entity they
    /// change, and this node does.
    blind: Spots,
    /// How many entities were followed when they were last asked for.
    followed: Option<usize>,
    /// The chains that counted here, and what receipts named, when the
    /// headers were last gone through.
    named: (BTreeSet<ChainId>, BTreeSet<EntryId>),
    /// The chains that counted when the pass began, with an entry that lacks
    /// the one before it.
    apart: BTreeSet<ChainId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The entries past the newest held.
    Entries,
    /// The headers that nothing explains.
    Headers,
    /// The headers known to be of an entity that is followed.
    Follow,
    /// The entries that wait for what they rest on.
    Rests,
    Done(End),
}

/// Something to name to a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Run(ChainId, Sequence, Sequence),
    Lacks(EntryId),
    Rests(EntryId),
}

impl Walk {
    /// Whether there is nothing more to ask this source.
    #[must_use]
    pub const fn is_done(&self) -> bool {
        matches!(self.stage, Stage::Done(_))
    }

    /// Why the walk is over. `None` while it goes on.
    #[must_use]
    pub const fn end(&self) -> Option<End> {
        match self.stage {
            Stage::Done(end) => Some(end),
            _ => None,
        }
    }

    /// Whether an earlier walk began the pass that this one goes through. Then
    /// [`End::Through`] speaks of what the source held at that time, and one
    /// more walk says it of now.
    #[must_use]
    pub const fn is_resumed(&self) -> bool {
        matches!(self.pass, Pass::Resumed)
    }
}

/// The entries kept of one source without believing them, and their bytes.
type Charges = BTreeMap<EntryId, usize>;

type Places = BTreeSet<(ChainId, Sequence, EntryId)>;

#[derive(Debug, Default)]
pub(super) struct Walks {
    wants: BTreeMap<Root, BTreeSet<Part>>,
    held: BTreeMap<Root, BTreeMap<Part, Extent>>,
    /// The chains that a node on the owner's list gave an entry of. This
    /// node may not be shown what names the signer of one, and a header there
    /// can hide a change all the same.
    given: BTreeMap<Root, BTreeSet<ChainId>>,
    /// Which entity the headers change, as nodes on the owner's list said.
    labels: BTreeMap<Root, Labels>,
    /// Where the walks go on that did not come to their end, by the source.
    bookmarks: BTreeMap<Root, BTreeMap<PublicKey, Bookmark>>,
    /// What each source gave that was not believed when it came.
    charged: BTreeMap<Root, BTreeMap<PublicKey, Charges>>,
    /// The entries held whole, by each part they are of.
    index: BTreeMap<(Root, Part), Places>,
    /// The chains with an entry held whole that is no change.
    stating: BTreeMap<Root, BTreeSet<ChainId>>,
}

/// The parts one entry is listed under.
fn parts_of(content: &Content) -> Vec<Part> {
    let mut parts = Vec::new();
    if content.is_open_evidence() {
        parts.push(Part::Evidence);
    }
    if let Content::Change(change) = content {
        parts.push(Part::Of(Scope::Type(change.ty.plain())));
        parts.push(Part::subject(&change.ty, &change.subject));
        if change.entity().is_some() {
            parts.push(Part::Of(Scope::Root));
        }
    }
    parts
}

pub(super) const fn change_of(kept: &Kept) -> Option<&Change> {
    match &kept.body {
        Body::Read(Content::Change(change)) => Some(change),
        _ => None,
    }
}

/// Whether `kept`, held whole, is of `part`. `members` is what a
/// [`Part::Under`] is taken to cover.
fn is_of(kept: &Kept, part: &Part, members: &BTreeSet<EntityRef>) -> bool {
    match (part, &kept.body) {
        (_, Body::Withheld) => false,
        (Part::All, _) => true,
        (Part::Evidence, Body::Read(content)) => content.is_open_evidence(),
        (Part::Of(scope), Body::Read(Content::Change(change))) => {
            scope.covers(&change.ty, &change.subject)
        }
        (Part::Under(_), Body::Read(Content::Change(change))) => change
            .entity()
            .is_some_and(|entity| members.contains(&entity)),
        (Part::These(these), Body::Read(Content::Change(change))) => change
            .entity()
            .is_some_and(|entity| these.contains(&entity)),
        _ => false,
    }
}

/// Whether one of `rights` covers all of `part`.
fn may_read(rights: &[Part], part: &Part) -> bool {
    let covered = |part: &Part| rights.iter().any(|right| part.is_within(right));
    match part {
        Part::Evidence | Part::Mine => !rights.is_empty(),
        Part::These(these) => these.iter().all(|entity| {
            covered(&Part::subject(
                &entity.ty,
                &Subject::Entity(entity.id.clone()),
            ))
        }),
        part => covered(part),
    }
}

/// The key of a note about `part` of `root`.
fn note_key(root: &Root, kind: u8, part: Option<&Part>) -> Vec<u8> {
    let mut key = root.to_string().into_bytes();
    key.push(0);
    key.push(kind);
    if let Some(part) = part {
        key.extend(Part::encode_all(&BTreeSet::from([part.clone()])));
    }
    key
}

const WANTS: u8 = b'w';
const GIVEN: u8 = b'g';
const EXTENT: u8 = b'e';
const LABELS: u8 = b'l';
const BOOKMARK: u8 = b'b';
const CHARGED: u8 = b'c';

pub(super) const fn keep(name: Vec<u8>, value: Vec<u8>) -> NoteEdit {
    NoteEdit::Keep(Note { name, value })
}

/// The root that a note of a walk starts with, and the rest of its name.
/// `None` for every other note of a node. Those start with the length of
/// their kind in eight bytes, so with a zero, and a root never does.
fn split_key(key: &[u8]) -> Option<(Root, &[u8])> {
    let split = key.iter().position(|byte| *byte == 0)?;
    let (root, rest) = key.split_at(split);
    let root = Root::parse(std::str::from_utf8(root).ok()?).ok()?;
    Some((root, rest.get(1..)?))
}

/// What a note that was written says that others may want to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Learned {
    /// What the node copies of the root changed.
    Wants(Root),
    /// The node knows more of what the headers of the root hide, or how far
    /// its copy goes.
    Knows(Root),
}

impl Learned {
    /// What a note with this name says. `None` for one that only this node
    /// has a use for: where a walk goes on, what a source cost, what a voter
    /// signed, and when a peer was seen.
    #[must_use]
    pub fn of_note(name: &[u8]) -> Option<Self> {
        let (root, rest) = split_key(name)?;
        match *rest.first()? {
            WANTS => Some(Self::Wants(root)),
            GIVEN | EXTENT | LABELS => Some(Self::Knows(root)),
            _ => None,
        }
    }
}

/// What the notes of a node say of its walks.
fn read_note(walks: &mut Walks, key: &[u8], value: &[u8]) -> Result<(), Malformed> {
    let unknown = || Malformed::Invalid("a note of a known kind");
    let (root, rest) = split_key(key).ok_or_else(unknown)?;
    let (kind, part) = rest.split_first().ok_or_else(unknown)?;
    match *kind {
        WANTS => {
            walks.wants.insert(root, Part::decode_all(value)?);
        }
        GIVEN => {
            let chain = std::str::from_utf8(part).map_err(|_| Malformed::NotUtf8("a chain"))?;
            let chain = ChainId::parse(chain)?;
            walks.given.entry(root).or_default().insert(chain);
        }
        EXTENT => {
            let part = Part::decode_all(part)?.pop_first().ok_or_else(unknown)?;
            let extent = Extent::decode(value)?;
            walks.held.entry(root).or_default().insert(part, extent);
        }
        BOOKMARK => {
            let source = std::str::from_utf8(part).map_err(|_| Malformed::NotUtf8("a key"))?;
            walks
                .bookmarks
                .entry(root)
                .or_default()
                .insert(PublicKey::parse(source)?, Bookmark::decode(value)?);
        }
        CHARGED => {
            let name = std::str::from_utf8(part).map_err(|_| Malformed::NotUtf8("a charge"))?;
            let (source, entry) = name.split_once(' ').ok_or_else(unknown)?;
            let bytes = <[u8; 8]>::try_from(value).map_err(|_| unknown())?;
            walks
                .charged
                .entry(root)
                .or_default()
                .entry(PublicKey::parse(source)?)
                .or_default()
                .insert(
                    EntryId::parse(entry)?,
                    usize::try_from(u64::from_be_bytes(bytes)).unwrap_or(usize::MAX),
                );
        }
        LABELS => {
            let labels = walks.labels.entry(root).or_default();
            labels.notes.insert(key.to_vec());
            labels.unread.extend(decode_labels(value)?);
        }
        _ => return Err(unknown()),
    }
    Ok(())
}

impl Walks {
    /// Takes what the walks noted out of the notes of a journal, and leaves
    /// the others.
    pub(super) fn take_from(notes: &mut Vec<Note>) -> Result<Self, JournalError> {
        let mut walks = Self::default();
        for note in notes.extract_if(.., |note| split_key(&note.name).is_some()) {
            read_note(&mut walks, &note.name, &note.value)
                .map_err(|malformed| JournalError(format!("a note is damaged: {malformed}")))?;
        }
        Ok(walks)
    }

    /// Lists an entry held whole under each part it is of.
    pub(super) fn index(&mut self, kept: &Kept) {
        let place = (kept.chain, kept.number, kept.id);
        match &kept.body {
            Body::Read(content) => {
                for part in parts_of(content) {
                    self.index
                        .entry((kept.root, part))
                        .or_default()
                        .insert(place);
                }
                if !matches!(content, Content::Change(_)) {
                    self.stating
                        .entry(kept.root)
                        .or_default()
                        .insert(kept.chain);
                }
            }
            Body::Withheld | Body::Unread(_) | Body::Malformed(_) => {}
        }
    }

    /// The entries held whole that are of `part`.
    fn places(&self, root: &Root, part: &Part) -> Option<&Places> {
        self.index.get(&(*root, part.clone()))
    }

    fn parts(&self, root: &Root) -> impl Iterator<Item = (&Part, &Extent)> {
        self.held.get(root).into_iter().flatten()
    }

    /// The parts to ask for: those wanted, the evidence, and what is about
    /// this node itself.
    fn asked_parts(&self, root: &Root) -> Vec<Part> {
        let wants = self.wants.get(root).into_iter().flatten();
        std::iter::once(&Part::Evidence)
            .chain(wants)
            .chain([&Part::Mine])
            .cloned()
            .collect()
    }
}

/// What a node lacks.
impl<J: Journal, S: Signer> Node<J, S> {
    /// Whether this node founded `root`, so there was nothing before it.
    fn founded(&self, root: &Root) -> bool {
        self.engine
            .foundings(root)
            .first()
            .and_then(|id| self.engine.kept(id))
            .is_some_and(|founding| founding.root == *root && founding.key == self.key())
    }

    /// Whether `kept` waits for a statement that this node was not shown, and
    /// is itself about that statement alone, as a removal is. It can decide
    /// nothing but changes that rest on the same statement, and each of those
    /// waits too.
    fn waits_harmlessly(&self, kept: &Kept) -> bool {
        kept.statement().is_some()
            && self
                .engine
                .standing(&kept.id)
                .is_some_and(|now| matches!(now.verdict, Verdict::Pending(Awaiting::Statement(_))))
    }

    /// Whether this node keeps entries under `root`: it founded it, or it was
    /// told to copy it.
    ///
    /// Nothing under a root brings the root in. Anyone can found one, list
    /// this node's key in it and sign a grant to it, so a grant is a reason to
    /// ask a person and none to store anything.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn copies(&self, root: &Root) -> Result<bool, JournalError> {
        self.running()?;
        Ok(self.is_copied(root))
    }

    pub(super) fn is_copied(&self, root: &Root) -> bool {
        self.walks.wants.contains_key(root) || self.founded(root)
    }

    /// The root of the lender, when `kept` is an offer that nobody here asked
    /// for. Anyone can found a principal and offer its node to anyone. An
    /// offer is taken when this node was told to copy the lender's root, as
    /// when a person takes up an invitation, or when a node of the owner gave
    /// it in a walk.
    pub(super) fn uninvited(&self, kept: &Kept) -> Option<Root> {
        let Some(Statement::Lending(lending)) = kept.statement() else {
            return None;
        };
        let lender = Root::Principal(lending.lender);
        let is_given = self.is_given(&kept.root, &kept.chain);
        (!is_given && kept.key != self.key() && !self.is_copied(&lender)).then_some(lender)
    }

    /// The chains whose entries can change an answer: those whose signer
    /// something names, and those a node of the owner gave.
    ///
    /// Anyone can sign a chain under a root. One that nothing names would
    /// make every answer unsure for good, and every ask longer.
    fn told_chains(&self, root: &Root) -> BTreeSet<ChainId> {
        let mut chains: BTreeSet<ChainId> = self.engine.chains_under(root).into_iter().collect();
        chains.extend(self.walks.given.get(root).into_iter().flatten());
        chains
    }

    /// Whether `chain` is one of these.
    fn tells(&self, root: &Root, chain: &ChainId) -> bool {
        self.engine.is_under(root, chain) || self.is_given(root, chain)
    }

    /// Whether a node of the owner gave something of `chain` in a walk.
    fn is_given(&self, root: &Root, chain: &ChainId) -> bool {
        let given = self.walks.given.get(root);
        given.is_some_and(|given| given.contains(chain))
    }

    /// The same chains from the first one after `after` on, by their id. An
    /// ask is of few of them, so nothing here looks at all.
    fn told_after(&self, root: &Root, after: Option<ChainId>) -> impl Iterator<Item = ChainId> {
        let given = self.walks.given.get(root);
        merged(self.engine.chains_after(root, after), past(given, after))
    }

    fn gap_set(&self, root: &Root, part: &Part) -> BTreeSet<Gap> {
        static NONE: BTreeSet<EntityRef> = BTreeSet::new();
        if self.failure.is_some() {
            return BTreeSet::from([Gap::Stopped]);
        }
        let facts = self.facts(root, part);
        let mut gaps = BTreeSet::new();
        if !facts.walked {
            gaps.insert(Gap::NeverWalked);
        }
        let spots = facts.spots();
        let members = facts.entities.as_deref().unwrap_or(&NONE);
        for chain in &self.told_chains(root) {
            if let Some((number, _)) = self.unexplained(&spots, chain).next() {
                gaps.insert(Gap::Withheld {
                    chain: *chain,
                    number,
                });
            }
            // NOTE(ts): an entry held whole that is not of the part leaves no
            // gap in it. One that is not linked, or that this build does not
            // read, may hide one that is.
            gaps.extend(
                self.engine
                    .unjudged(chain)
                    .filter(|id| {
                        self.engine.kept(id).is_some_and(|kept| {
                            !self.engine.is_linked(id)
                                || kept.is_full() && kept.is_hidden()
                                || is_of(kept, part, members) && !self.waits_harmlessly(kept)
                        })
                    })
                    .map(|id| Gap::Unjudged(*id)),
            );
        }
        for (entity, (chain, number, _)) in self.lacking_of(&facts) {
            gaps.insert(match part {
                Part::Under(_) => Gap::Moving(entity.clone()),
                _ => Gap::Withheld { chain, number },
            });
        }
        if let Part::Under(start) = part
            && !self.build.has_containers()
        {
            gaps.insert(Gap::Moving(start.clone()));
        }
        gaps.extend(
            self.engine
                .reported(root)
                .filter(|head| {
                    !self.engine.is_linked(&head.entry) && !self.is_told_of(&spots, head)
                })
                .map(|head| Gap::Behind(*head)),
        );
        if *part != Part::Evidence && *part != Part::All {
            gaps.extend(self.gap_set(root, &Part::Evidence));
        }
        gaps
    }

    /// What this node knows it lacks to know all of `part` of `root`.
    ///
    /// It is empty when the node holds everything of the part that comes
    /// before any entry it holds or a receipt it holds names. That is as much
    /// as the sources it walked held, of whichever of them had more. What no
    /// source it reached had seen, no gap can name.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn gaps(&self, root: &Root, part: &Part) -> Result<Vec<Gap>, JournalError> {
        self.running()?;
        Ok(self.gaps_in(root, part))
    }

    /// As [`Node::gaps`]. Of a stopped node it says that it is stopped.
    pub(super) fn gaps_in(&self, root: &Root, part: &Part) -> Vec<Gap> {
        self.gap_set(root, &part.plain()).into_iter().collect()
    }

    /// For each part this node wants of `root`, what it lacks. Empty when it
    /// lacks nothing. After a walk it says what the source could not give, so
    /// another one is worth asking.
    ///
    /// A statement about this node itself that it was not given changes no
    /// answer here. [`Node::gaps`] of [`Part::Mine`] says where one can be.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn missing(&self, root: &Root) -> Result<Vec<(Part, Vec<Gap>)>, JournalError> {
        self.running()?;
        Ok(self
            .walks
            .asked_parts(root)
            .into_iter()
            .filter(|part| *part != Part::Mine)
            .map(|part| {
                let gaps = self.gaps_in(root, &part);
                (part, gaps)
            })
            .filter(|(_, gaps)| !gaps.is_empty())
            .collect())
    }

    /// The entities and edges of `part` that have a value in any field, each
    /// with its type at the root's level.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn list(
        &self,
        root: Root,
        part: &Part,
    ) -> Result<Answer<Vec<(TypeName, Subject)>>, JournalError> {
        self.running()?;
        let part = part.plain();
        let members = match &part {
            Part::Under(start) => self.tree.under(root, start),
            Part::These(these) => Arc::new(these.clone()),
            _ => Arc::default(),
        };
        let value = self
            .state
            .subjects(root)
            .filter(|(ty, subject)| match &part {
                Part::All => true,
                Part::Evidence | Part::Mine => false,
                Part::Of(scope) => scope.covers(ty, subject),
                Part::Under(_) | Part::These(_) => {
                    let Subject::Entity(id) = subject else {
                        return false;
                    };
                    members.contains(&EntityRef {
                        ty: (*ty).clone(),
                        id: id.clone(),
                    })
                }
            })
            .filter_map(|(ty, subject)| {
                let at = self.levels.of(&root, &ty.package)?;
                self.state
                    .is_live(root, ty, subject, at)
                    .then(|| (at_major(ty, at.level), subject.clone()))
            })
            .collect();
        Ok(Answer {
            value,
            gaps: self.gaps_in(&root, &part),
        })
    }

    /// Writes notes, and then lets `then` take them into memory. A node whose
    /// journal fails here is stopped, so what it answers is never ahead of
    /// what is stored, and never behind it for good.
    pub(super) fn note(
        &mut self,
        notes: Vec<NoteEdit>,
        then: impl FnOnce(&mut Self),
    ) -> Result<(), JournalError> {
        self.running()?;
        self.store(notes)?;
        then(self);
        Ok(())
    }
}

fn at_major(ty: &TypeName, major: u32) -> TypeName {
    TypeName {
        major,
        ..ty.clone()
    }
}

/// The chains of `all` after `after`.
fn past(
    all: Option<&BTreeSet<ChainId>>,
    after: Option<ChainId>,
) -> impl Iterator<Item = ChainId> + '_ {
    let from = after.map_or(Bound::Unbounded, Bound::Excluded);
    all.into_iter()
        .flat_map(move |all| all.range((from, Bound::Unbounded)))
        .copied()
}

/// The chains of two lists that are in order, in order and each once.
fn merged(
    one: impl Iterator<Item = ChainId>,
    other: impl Iterator<Item = ChainId>,
) -> impl Iterator<Item = ChainId> {
    let (mut one, mut other) = (one.peekable(), other.peekable());
    std::iter::from_fn(move || {
        let least = match (one.peek(), other.peek()) {
            (Some(one), Some(other)) => *one.min(other),
            (Some(only), None) | (None, Some(only)) => *only,
            (None, None) => return None,
        };
        one.next_if_eq(&least);
        other.next_if_eq(&least);
        Some(least)
    })
}
