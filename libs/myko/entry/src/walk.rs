//! What two nodes say to each other when one copies from the other.
//!
//! A node asks for the entries of one root that it lacks, and then about the
//! headers it cannot explain. A reply carries deliveries, and says of single
//! entries that they are outside a part, or which entity they change. That is
//! as true later as it was then, whatever the source had not seen. None of
//! this is signed. The connection says who sent it.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    bytes::{Listed, Malformed, Reader, Writer, strictly_ascending},
    content::{Change, Content},
    hash::Digest,
    header::{ChainHead, Sequence},
    id::{ChainId, EntryId, Root},
    level::{CONTROL, Control},
    statement::{Scope, Statement},
    subject::{EntityRef, Subject, TypeName},
};

pub const ENTRIES: &str = "myko/walk/ask-entries/1";
pub const NAMED: &str = "myko/walk/ask-named/1";
const ONWARD: &str = "myko/walk/onward/1";
const NOTHING: &str = "myko/walk/nothing/1";
const GIVES: &str = "myko/walk/entries/1";
const ANSWERS: &str = "myko/walk/named/1";
const EXTENT: &str = "myko/walk/extent/1";
const LABELS: &str = "myko/walk/labels/1";
const TOLD: &str = "myko/walk/told/1";
const NEWEST: &str = "myko/walk/newest/1";
const PARTS: &str = "myko/walk/parts/1";
const BOOKMARK: &str = "myko/walk/bookmark/3";

/// A part of what one root holds: what a node copies, and what it may read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    /// Every entry under the root.
    All,
    /// What every reader of the root needs to judge the rest: the foundings,
    /// the receipts, the removals, the accepted lendings, the word of a voter
    /// on a proof and the decisions of control types. A grant, a delegation
    /// and a lending name who they are for, and what a sign-in rests on names
    /// an account, so they are no part of it.
    Evidence,
    /// The statements that are about the node that asks: the grants, the
    /// delegations and the lendings to it or to a principal it is a node of.
    /// Two nodes that name this part mean different entries.
    Mine,
    /// The changes of what a grant with this scope covers.
    Of(Scope),
    /// The changes of an entity and of every entity contained in it, at any
    /// depth. What is contained moves, so it is a set each node works out.
    Under(EntityRef),
    /// The changes of each of these entities.
    These(BTreeSet<EntityRef>),
}

impl TypeName {
    /// The type whatever major it is named at. Each form of a control type
    /// is a type of its own.
    #[must_use]
    pub fn plain(&self) -> Self {
        Self {
            major: if &*self.package == CONTROL {
                self.major
            } else {
                0
            },
            ..self.clone()
        }
    }
}

impl EntityRef {
    /// The entity whatever major its type is named at.
    #[must_use]
    pub fn plain(&self) -> Self {
        Self {
            ty: self.ty.plain(),
            id: self.id.clone(),
        }
    }
}

impl Subject {
    /// The subject whatever major the types of an edge's ends are named at.
    #[must_use]
    pub fn plain(&self) -> Self {
        match self {
            Self::Entity(_) => self.clone(),
            Self::Edge { from, to } => Self::Edge {
                from: from.plain(),
                to: to.plain(),
            },
        }
    }
}

impl Change {
    /// The entity this changes. `None` for a change of an edge.
    #[must_use]
    pub fn entity(&self) -> Option<EntityRef> {
        match &self.subject {
            Subject::Entity(id) => Some(EntityRef {
                ty: self.ty.plain(),
                id: id.clone(),
            }),
            Subject::Edge { .. } => None,
        }
    }
}

impl Content {
    /// Whether every reader of the root is given this, as [`Part::Evidence`].
    #[must_use]
    pub fn is_open_evidence(&self) -> bool {
        match self {
            Self::FoundPrincipal(_)
            | Self::FoundThing(_)
            | Self::ChangeNodes(_)
            | Self::Receipt(_) => true,
            Self::Statement(statement) => is_evidence(statement),
            // NOTE(ts): with the proof in it. Whoever may not see that could
            // not tell a removal from a claim of one.
            Self::Through(through) => is_evidence(&through.statement),
            Self::Change(change) => {
                matches!(
                    Control::of(change),
                    Ok(Some(Control::Levels(_) | Control::Other(_)))
                )
            }
            // NOTE(ts): it names users and their transactions, which one who
            // reads a part only may not know. They are told that its header is
            // no change, as they are of a grant.
            Self::FinishedTransactions(_) | Self::FinishedInSession(_) | Self::Commands(_) => false,
        }
    }
}

/// Whether every reader of a root needs `statement` to judge the rest. How a
/// person signs in is none of it. It names their account with a provider, so
/// it goes to those who read all, and with an entry that rests on it.
const fn is_evidence(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Removal(_) | Statement::LendingAccepted(_) | Statement::ProofAccepted(_)
    )
}

impl Part {
    /// One entity or one edge.
    #[must_use]
    pub fn subject(ty: &TypeName, subject: &Subject) -> Self {
        Self::Of(Scope::Subject {
            ty: ty.clone(),
            subject: subject.clone(),
        })
        .plain()
    }

    /// The part whatever major it names a type at, so a part has one form.
    #[must_use]
    pub fn plain(&self) -> Self {
        match self {
            Self::All | Self::Evidence | Self::Mine | Self::Of(Scope::Root) => self.clone(),
            Self::Of(Scope::Type(ty)) => Self::Of(Scope::Type(ty.plain())),
            Self::Of(Scope::Subject { ty, subject }) => Self::Of(Scope::Subject {
                ty: ty.plain(),
                subject: subject.plain(),
            }),
            Self::Under(start) => Self::Under(start.plain()),
            Self::These(these) => Self::These(these.iter().map(EntityRef::plain).collect()),
        }
    }

    /// Whether everything in this is in `other`, whatever a root holds. What
    /// is contained in an entity is known to a node and not to this.
    #[must_use]
    pub fn is_within(&self, other: &Self) -> bool {
        let entity = |entity: &EntityRef, scope: &Scope| {
            scope.covers(&entity.ty, &Subject::Entity(entity.id.clone()))
        };
        match (self, other) {
            (_, Self::All) => true,
            (one, two) if one == two => true,
            (Self::Of(Scope::Subject { ty, subject }), Self::Of(scope)) => {
                scope.covers(ty, subject)
            }
            (Self::Under(_), Self::Of(scope)) => *scope == Scope::Root,
            (Self::These(these), Self::Of(scope)) => these.iter().all(|one| entity(one, scope)),
            _ => false,
        }
    }

    fn write(&self, writer: &mut Writer) {
        match self {
            Self::All => {
                writer.tag(1);
            }
            Self::Evidence => {
                writer.tag(2);
            }
            Self::Of(scope) => {
                writer.tag(3);
                scope.write(writer);
            }
            Self::Under(start) => {
                writer.tag(4);
                start.write(writer);
            }
            Self::These(these) => {
                writer.tag(5);
                write_refs(writer, these);
            }
            Self::Mine => {
                writer.tag(6);
            }
        }
    }

    /// How many entities follow, when what follows is a [`Part::These`]. Reads
    /// nothing otherwise.
    pub(crate) fn read_these(reader: &mut Reader<'_>) -> Result<Option<u64>, Malformed> {
        let mut ahead = *reader;
        if ahead.tag("the part")? != 5 {
            return Ok(None);
        }
        let count = ahead.u64("the entities")?;
        *reader = ahead;
        Ok(Some(count))
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let part = match reader.tag("the part")? {
            1 => Self::All,
            2 => Self::Evidence,
            3 => Self::Of(Scope::read(reader)?),
            4 => Self::Under(EntityRef::read(reader)?),
            5 => Self::These(read_refs(reader)?),
            6 => Self::Mine,
            tag => return Err(Malformed::UnknownTag { what: "part", tag }),
        };
        if part.plain() == part {
            Ok(part)
        } else {
            Err(Malformed::Invalid("a part names no major"))
        }
    }

    /// The bytes of a list of parts, as a node stores what it copies.
    #[must_use]
    pub fn encode_all(parts: &BTreeSet<Self>) -> Vec<u8> {
        let mut writer = Writer::new(PARTS);
        let parts: Vec<_> = parts.iter().collect();
        writer.list(&parts, |writer, part| part.write(writer));
        writer.finish()
    }

    /// The bytes that these take in an ask.
    #[must_use]
    pub fn size_all(parts: &[Self]) -> usize {
        let mut writer = Writer::new(PARTS);
        let none = writer.len();
        parts.iter().fold(0, |sum: usize, part| {
            part.write(writer.truncate(none));
            sum.saturating_add(writer.len().saturating_sub(none))
        })
    }

    /// Reads what [`Part::encode_all`] wrote.
    ///
    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn decode_all(bytes: &[u8]) -> Result<BTreeSet<Self>, Malformed> {
        let mut reader = Reader::new(bytes, PARTS)?;
        let parts = reader.list("the parts", Self::read)?;
        reader.finish()?;
        strictly_ascending(&parts, Clone::clone, "the parts are in order")?;
        Ok(parts.into_iter().collect())
    }
}

fn write_refs(writer: &mut Writer, refs: &BTreeSet<EntityRef>) {
    let refs: Vec<_> = refs.iter().collect();
    writer.list(&refs, |writer, one| one.write(writer));
}

fn read_refs(reader: &mut Reader<'_>) -> Result<BTreeSet<EntityRef>, Malformed> {
    let refs = reader.list("the entities", EntityRef::read)?;
    strictly_ascending(&refs, Clone::clone, "the entities are in order")?;
    Ok(refs.into_iter().collect())
}

/// Entries that something is known of: runs of numbers in a chain, and single
/// ids for those past a fork, where a number says nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spots {
    runs: BTreeMap<ChainId, BTreeMap<Sequence, Sequence>>,
    ids: BTreeSet<EntryId>,
}

impl Spots {
    /// The last number of the run that `number` of `chain` is in.
    #[must_use]
    pub fn run_end(&self, chain: &ChainId, number: Sequence) -> Option<Sequence> {
        let (_, end) = self.runs.get(chain)?.range(..=number).next_back()?;
        (*end >= number).then_some(*end)
    }

    /// What of the numbers `from` to `to` of `chain` is in no run, as runs.
    #[must_use]
    pub fn outside(
        &self,
        chain: &ChainId,
        from: Sequence,
        to: Sequence,
    ) -> Vec<(Sequence, Sequence)> {
        let mut found = Vec::new();
        let mut at = Some(from);
        while let Some(start) = at.filter(|at| *at <= to) {
            if let Some(end) = self.run_end(chain, start) {
                at = end.next();
                continue;
            }
            let runs = self.runs.get(chain);
            let next = runs.and_then(|runs| runs.range(start..=to).next());
            let end = next.and_then(|(next, _)| next.previous()).unwrap_or(to);
            found.push((start, end));
            at = end.next();
        }
        found
    }

    #[must_use]
    pub fn has_id(&self, id: &EntryId) -> bool {
        self.ids.contains(id)
    }

    /// Adds the numbers `from` to `to` of `chain`. `joins` says whether there
    /// is nothing to tell apart between two numbers, so that the runs that
    /// end and start there are one.
    pub fn add_run(
        &mut self,
        chain: ChainId,
        from: Sequence,
        to: Sequence,
        joins: impl Fn(Sequence, Sequence) -> bool,
    ) {
        if from > to {
            return;
        }
        let runs = self.runs.entry(chain).or_default();
        let (mut from, mut to) = (from, to);
        let is_one = |end: Sequence, start: Sequence| {
            end >= start || end.next() == Some(start) || joins(end, start)
        };
        while let Some((start, end)) = runs.range(..=from).next_back().map(|(a, b)| (*a, *b)) {
            if !is_one(end, from) {
                break;
            }
            runs.remove(&start);
            (from, to) = (start, to.max(end));
        }
        while let Some((start, end)) = runs.range(from..).next().map(|(a, b)| (*a, *b)) {
            if !is_one(to, start) {
                break;
            }
            runs.remove(&start);
            to = to.max(end);
        }
        runs.insert(from, to);
    }

    pub fn add_id(&mut self, id: EntryId) {
        self.ids.insert(id);
    }

    /// Every run, by chain and number.
    pub fn runs(&self) -> impl Iterator<Item = (ChainId, Sequence, Sequence)> + '_ {
        self.runs
            .iter()
            .flat_map(|(chain, runs)| runs.iter().map(|(from, to)| (*chain, *from, *to)))
    }

    pub fn ids(&self) -> impl Iterator<Item = &EntryId> {
        self.ids.iter()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.ids.is_empty()
    }

    fn write(&self, writer: &mut Writer) {
        let runs: Vec<_> = self.runs.iter().collect();
        writer.list(&runs, |writer, (chain, runs)| {
            let runs: Vec<_> = runs.iter().map(|(from, to)| (*from, *to)).collect();
            writer.text(&chain.to_string());
            write_runs(writer, &runs);
        });
        let ids: Vec<_> = self.ids.iter().copied().collect();
        write_ids(writer, &ids);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let runs = reader.list("the chains", |reader| {
            Ok((
                read_chain(reader)?,
                read_runs(reader)?.into_iter().collect(),
            ))
        })?;
        let ids = reader.list("the entries", read_entry)?;
        Ok(Self {
            runs: runs.into_iter().collect(),
            ids: ids.into_iter().collect(),
        })
    }
}

/// What a node knows of the headers it holds, for one part of a root.
///
/// Each header is noted by itself, so nothing here says that a source had
/// seen everything, and nothing that is learned later takes any of it back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extent {
    /// The entries that a source of the owner said are outside the part.
    pub outside: Spots,
    /// Whether the node walked a source of the owner to its end that had
    /// done the same, back to the one that founded the root.
    pub walked: bool,
}

impl Extent {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(EXTENT);
        self.outside.write(writer.tag(u8::from(self.walked)));
        writer.finish()
    }

    /// Reads what [`Extent::encode`] wrote.
    ///
    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, EXTENT)?;
        let walked = read_flag(&mut reader, "whether it was walked")?;
        let outside = Spots::read(&mut reader)?;
        reader.finish()?;
        Ok(Self { outside, walked })
    }
}

/// What a node was told of the first entries of a chain that it does not hold,
/// from a source of the owner that holds `head` there.
///
/// A number says something of one branch alone. So what is said by number of an
/// entry that is not held is kept with the entry that ends its branch, and
/// explains no header that comes later. Of each part there is one number, so
/// this does not grow with what is said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    pub head: ChainHead,
    /// The entries up to this one are outside the part.
    pub outside: BTreeMap<Part, Sequence>,
    /// The entries up to this one change no entity.
    pub no_entity: Option<Sequence>,
}

impl Told {
    #[must_use]
    pub const fn of(head: ChainHead) -> Self {
        Self {
            head,
            outside: BTreeMap::new(),
            no_entity: None,
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(TOLD);
        write_heads(&mut writer, &[self.head]);
        let outside: Vec<_> = self.outside.iter().collect();
        writer.list(&outside, |writer, (part, upto)| {
            part.write(writer);
            writer.u64(upto.get());
        });
        writer.u64(self.no_entity.map_or(0, Sequence::get));
        writer.finish()
    }

    /// Reads what [`Told::encode`] wrote.
    ///
    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, TOLD)?;
        let [head] = reader.list("the heads", read_head)?[..] else {
            return Err(Malformed::Invalid("one entry ends a branch"));
        };
        let outside = reader.list("the parts", |reader| {
            Ok((Part::read(reader)?, read_number(reader)?))
        })?;
        let no_entity = Sequence::new(reader.u64("a number")?);
        reader.finish()?;
        Ok(Self {
            head,
            outside: outside.into_iter().collect(),
            no_entity,
        })
    }
}

/// What a change does to where things are: the entity it is of, and the one
/// it places that entity in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Placing {
    pub entity: EntityRef,
    pub into: Option<EntityRef>,
    /// Whether the build that read the change knows what the entity's type is
    /// contained in. When it does not, `into` says nothing.
    pub is_known: bool,
}

impl Placing {
    fn write(what: Option<&Self>, writer: &mut Writer) {
        let Some(placing) = what else {
            writer.tag(0);
            return;
        };
        let has_container = match (&placing.into, placing.is_known) {
            (_, false) => 1,
            (None, true) => 2,
            (Some(_), true) => 3,
        };
        placing.entity.write(writer.tag(has_container));
        if let (Some(into), true) = (&placing.into, placing.is_known) {
            into.write(writer);
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Option<Self>, Malformed> {
        let tag = reader.tag("what it places")?;
        if tag == 0 {
            return Ok(None);
        }
        if tag > 3 {
            return Err(Malformed::UnknownTag {
                what: "placing",
                tag,
            });
        }
        Ok(Some(Self {
            entity: EntityRef::read(reader)?.plain(),
            into: if tag == 3 {
                Some(EntityRef::read(reader)?.plain())
            } else {
                None
            },
            is_known: tag > 1,
        }))
    }
}

/// Where a walk that was cut goes on, and how it stood there.
///
/// It holds what the asker found out by itself and nothing that a source
/// said, save which parts a source that is believed knows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bookmark {
    pub place: Stop,
    /// The walk had come to the end before, and was going through all of it
    /// from the start.
    pub again: bool,
    /// The replies that brought nothing.
    pub spent: u64,
    /// The asker went past a chain whose entries it did not take.
    pub skipped: bool,
    /// The bytes that there was no room for since the walk began to go through
    /// all of it.
    pub unfit: u64,
}

/// How far a walk came.
///
/// A walk asks for the entries of every chain first, by chain id, and then
/// about what it holds as headers. The variants are in that order, so the
/// greater of two is further on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stop {
    /// The source gave what it has of the chains up to `after`.
    Entries {
        after: Option<ChainId>,
        /// The parts that every reply since the first chain says the source
        /// knows from the founding on. `None` before the first one, and none
        /// of a source that is not believed.
        walked: Option<BTreeSet<Part>>,
        /// The chains of which the source gave nothing past the newest
        /// entries, so that the asker lists others.
        known: BTreeMap<ChainId, LookBack>,
        /// What it gave of such a chain and the asker holds, so it knows
        /// these.
        shared: BTreeMap<ChainId, BTreeSet<EntryId>>,
    },
    /// The headers from this one on are still to ask about.
    Headers(Next),
    /// The same for those of entities that are followed.
    Follow(Next),
    /// The same for entries that wait for what they rest on.
    Rests(Next),
}

/// What an asker lists of a chain when its newest entries told the source
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LookBack {
    /// Entries further and further back.
    Older,
    /// None, since the two chains differ from the first entry on.
    Nothing,
}

/// The next entry to ask about. A walk names entries by chain and number
/// first, and then those it can only name by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Next {
    Number(ChainId, Sequence),
    Entry(EntryId),
}

impl Next {
    pub const FIRST: Self = Self::Number(ChainId::LEAST, Sequence::FIRST);

    fn write(&self, writer: &mut Writer) {
        match self {
            Self::Number(chain, number) => writer.tag(1).text(&chain.to_string()).u64(number.get()),
            Self::Entry(id) => writer.tag(2).text(&id.to_string()),
        };
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        match reader.tag("what comes next")? {
            1 => Ok(Self::Number(read_chain(reader)?, read_number(reader)?)),
            2 => Ok(Self::Entry(read_entry(reader)?)),
            tag => Err(Malformed::UnknownTag { what: "next", tag }),
        }
    }
}

impl Bookmark {
    /// Before the first chain, with nothing asked yet.
    pub const START: Self = Self::at(Stop::Entries {
        after: None,
        walked: None,
        known: BTreeMap::new(),
        shared: BTreeMap::new(),
    });

    /// The first time that a walk comes to `place`.
    #[must_use]
    pub const fn at(place: Stop) -> Self {
        Self {
            place,
            again: false,
            spent: 0,
            skipped: false,
            unfit: 0,
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(BOOKMARK);
        writer
            .tag(u8::from(self.again))
            .u64(self.spent)
            .tag(u8::from(self.skipped))
            .u64(self.unfit);
        match &self.place {
            Stop::Entries {
                after,
                walked,
                known,
                shared,
            } => {
                write_chain(writer.tag(1), after.as_ref());
                writer.tag(u8::from(walked.is_some()));
                let walked: Vec<_> = walked.iter().flatten().collect();
                writer.list(&walked, |writer, part| part.write(writer));
                let known: Vec<_> = known.iter().collect();
                writer.list(&known, |writer, (chain, back)| {
                    writer
                        .text(&chain.to_string())
                        .tag(u8::from(**back == LookBack::Nothing));
                });
                let shared: Vec<_> = shared.iter().collect();
                writer.list(&shared, |writer, (chain, ids)| {
                    let ids: Vec<_> = ids.iter().copied().collect();
                    write_ids(writer.text(&chain.to_string()), &ids);
                });
            }
            Stop::Headers(next) => next.write(writer.tag(2)),
            Stop::Follow(next) => next.write(writer.tag(3)),
            Stop::Rests(next) => next.write(writer.tag(4)),
        }
        writer.finish()
    }

    /// Reads what [`Bookmark::encode`] wrote.
    ///
    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, BOOKMARK)?;
        let again = read_flag(&mut reader, "whether it is the last pass")?;
        let spent = reader.u64("the replies that brought nothing")?;
        let skipped = read_flag(&mut reader, "whether a chain was left out")?;
        let unfit = reader.u64("the bytes that had no room")?;
        let place = match reader.tag("where a walk goes on")? {
            1 => {
                let after = read_bound(&mut reader)?;
                let is_walked = read_flag(&mut reader, "whether a reply came")?;
                let walked = reader.list("the parts", Part::read)?;
                let known = reader.list("the chains", |reader| {
                    let chain = read_chain(reader)?;
                    let is_nothing = read_flag(reader, "whether nothing is listed")?;
                    let back = if is_nothing {
                        LookBack::Nothing
                    } else {
                        LookBack::Older
                    };
                    Ok((chain, back))
                })?;
                let shared = reader.list("the chains", |reader| {
                    let chain = read_chain(reader)?;
                    let ids = reader.list("the entries", read_entry)?;
                    Ok((chain, ids.into_iter().collect()))
                })?;
                Stop::Entries {
                    after,
                    walked: is_walked.then(|| walked.into_iter().collect()),
                    known: known.into_iter().collect(),
                    shared: shared.into_iter().collect(),
                }
            }
            2 => Stop::Headers(Next::read(&mut reader)?),
            3 => Stop::Follow(Next::read(&mut reader)?),
            4 => Stop::Rests(Next::read(&mut reader)?),
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "bookmark",
                    tag,
                });
            }
        };
        reader.finish()?;
        Ok(Self {
            place,
            again,
            spent,
            skipped,
            unfit,
        })
    }
}

/// The bytes of what is known of each of these entries, as a node stores it.
#[must_use]
pub fn encode_labels(labels: &[(Option<Placing>, Spots)]) -> Vec<u8> {
    let mut writer = Writer::new(LABELS);
    writer.list(labels, |writer, (what, at)| {
        Placing::write(what.as_ref(), writer);
        at.write(writer);
    });
    writer.finish()
}

/// Reads what [`encode_labels`] wrote.
///
/// # Errors
///
/// Refuses bytes in any other form.
pub fn decode_labels(bytes: &[u8]) -> Result<Vec<(Option<Placing>, Spots)>, Malformed> {
    let mut reader = Reader::new(bytes, LABELS)?;
    let labels = reader.list("the labels", |reader| {
        Ok((Placing::read(reader)?, Spots::read(reader)?))
    })?;
    reader.finish()?;
    Ok(labels)
}

/// One hash of the newest entries a node holds and the parts it wants. Two
/// nodes with the same one have no newer entry for each other.
#[must_use]
pub fn newest_digest(tips: &[(ChainId, EntryId)], parts: &BTreeSet<Part>) -> [u8; 32] {
    let mut writer = Writer::new(NEWEST);
    write_tips(&mut writer, tips);
    writer.bytes(&Part::encode_all(parts));
    *Digest::of(NEWEST, &writer.finish()).as_bytes()
}

/// The name a note is kept by, which is a hash of what it says.
#[must_use]
pub fn note_name(bytes: &[u8]) -> [u8; 32] {
    *Digest::of(LABELS, bytes).as_bytes()
}

/// What a node asks another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// The entries that come after the newest ones the asker has.
    Entries {
        root: Root,
        /// The asker does not hold the foundings that say who owns the root.
        bare: bool,
        /// The ask is of the chains past this one.
        after: Option<ChainId>,
        /// The last chain the ask is of. `None` is up to the last there is.
        until: Option<ChainId>,
        /// The newest entry the asker has of each chain, one for each branch.
        /// For a chain of which the source knew none, entries further back.
        tips: Vec<(ChainId, EntryId)>,
        parts: Vec<Part>,
    },
    /// Entries the asker holds and lacks something of. The numbers of the
    /// runs, then the ids of `lacks` and then those of `rests` are counted
    /// from 0, and the reply speaks of an entry by that count.
    Named {
        root: Root,
        parts: Vec<Part>,
        /// Whether the asker is to be told which entity each entry changes.
        places: bool,
        /// Numbers that the asker holds a header of, or that a receipt names,
        /// and that may be of a part.
        runs: Vec<(ChainId, Vec<(Sequence, Sequence)>)>,
        /// The same past a fork, by id.
        lacks: Vec<EntryId>,
        /// Entries the asker holds whole and cannot judge. It asks for what
        /// each rests on.
        rests: Vec<EntryId>,
    },
}

/// Runs of what an ask names, each from its first count to its last.
pub type Counts = Vec<(u64, u64)>;

/// What a source answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The one answer for a root that does not exist, that the source does
    /// not hold or may not serve, that the asker may not read, and for an
    /// ask that is malformed.
    Nothing,
    Entries {
        /// Deliveries, each as [`crate::Delivery::encode`] gives it.
        entries: Vec<Vec<u8>>,
        /// The asked parts, by their place in the ask, that the source knows
        /// from the founding of the root on.
        walked: Vec<u64>,
        /// The source's newest entries of the chains of which it knows no
        /// entry the asker listed.
        heads: Vec<ChainHead>,
        /// Whether there is more to ask for.
        more: bool,
    },
    Named {
        entries: Vec<Vec<u8>>,
        /// The last entry of each chain that the counts of numbers speak of, and
        /// the one before the first of them. The source holds both in one line,
        /// so an asker that has the same one there can tell of which branch the
        /// numbers are.
        by: Vec<ChainHead>,
        /// For a part, by its place in the ask, the entries outside it.
        outside: Vec<(u64, Counts)>,
        /// Which entity the entries change, and `None` for those that change
        /// none.
        labels: Vec<(Option<Placing>, Counts)>,
        /// How many entries were looked at. At least one.
        done: u64,
    },
}

/// A reply in the bytes that it came in. Its lists are read as they are gone
/// through, so it takes no memory whatever is in them.
#[derive(Debug, Clone)]
pub enum Reading<'a> {
    /// As [`Reply::Nothing`].
    Nothing,
    /// As [`Reply::Entries`].
    Entries {
        entries: Listed<'a, &'a [u8]>,
        walked: Listed<'a, u64>,
        heads: Listed<'a, ChainHead>,
        more: bool,
    },
    /// As [`Reply::Named`].
    Named {
        entries: Listed<'a, &'a [u8]>,
        by: Listed<'a, ChainHead>,
        outside: Listed<'a, (u64, ListedCounts<'a>)>,
        labels: Listed<'a, (Option<Placing>, ListedCounts<'a>)>,
        done: u64,
    },
}

/// As [`Counts`], in the bytes of a reply.
pub type ListedCounts<'a> = Listed<'a, (u64, u64)>;

pub fn read_flag(reader: &mut Reader<'_>, what: &'static str) -> Result<bool, Malformed> {
    match reader.tag(what)? {
        0 => Ok(false),
        1 => Ok(true),
        tag => Err(Malformed::UnknownTag { what, tag }),
    }
}

pub fn read_chain(reader: &mut Reader<'_>) -> Result<ChainId, Malformed> {
    ChainId::parse(reader.text("a chain")?)
}

pub fn read_entry(reader: &mut Reader<'_>) -> Result<EntryId, Malformed> {
    EntryId::parse(reader.text("an entry id")?)
}

fn read_number(reader: &mut Reader<'_>) -> Result<Sequence, Malformed> {
    Sequence::new(reader.u64("a number")?).ok_or(Malformed::Invalid("a number starts at 1"))
}

fn write_ids(writer: &mut Writer, ids: &[EntryId]) {
    writer.list(ids, |writer, id| {
        writer.text(&id.to_string());
    });
}

/// The parts of an ask, each once. One takes a byte of an ask and a hundred here,
/// and is looked for in what the source holds.
fn read_parts(reader: &mut Reader<'_>) -> Result<Vec<Part>, Malformed> {
    let mut seen = BTreeSet::new();
    reader.list("the parts", |reader| {
        let from = reader.rest();
        let part = Part::read(reader)?;
        // NOTE(ts): a part has one form, so its bytes tell it from the others.
        let bytes = from.len().saturating_sub(reader.rest().len());
        if seen.insert(from.get(..bytes)) {
            Ok(part)
        } else {
            Err(Malformed::Invalid("each part once"))
        }
    })
}

fn write_tips(writer: &mut Writer, tips: &[(ChainId, EntryId)]) {
    writer.list(tips, |writer, (chain, entry)| {
        writer.text(&chain.to_string()).text(&entry.to_string());
    });
}

fn write_runs(writer: &mut Writer, runs: &[(Sequence, Sequence)]) {
    writer.list(runs, |writer, (from, to)| {
        writer.u64(from.get()).u64(to.get());
    });
}

fn read_runs(reader: &mut Reader<'_>) -> Result<Vec<(Sequence, Sequence)>, Malformed> {
    reader.list("the runs", read_run)
}

pub fn read_run(reader: &mut Reader<'_>) -> Result<(Sequence, Sequence), Malformed> {
    let run = (read_number(reader)?, read_number(reader)?);
    if run.0 <= run.1 {
        Ok(run)
    } else {
        Err(Malformed::Invalid("a run ends where it starts or later"))
    }
}

fn write_counts(writer: &mut Writer, counts: &[(u64, u64)]) {
    writer.list(counts, |writer, (from, to)| {
        writer.u64(*from).u64(*to);
    });
}

fn read_counts<'a>(reader: &mut Reader<'a>) -> Result<ListedCounts<'a>, Malformed> {
    reader.listed("the counts", |reader| {
        Ok((reader.u64("a count")?, reader.u64("a count")?))
    })
}

fn read_delivery<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8], Malformed> {
    reader.bytes("an entry")
}

fn write_chain(writer: &mut Writer, chain: Option<&ChainId>) {
    match chain {
        Some(chain) => writer.tag(1).text(&chain.to_string()),
        None => writer.tag(0),
    };
}

pub fn read_bound(reader: &mut Reader<'_>) -> Result<Option<ChainId>, Malformed> {
    Ok(if read_flag(reader, "whether a chain bounds it")? {
        Some(read_chain(reader)?)
    } else {
        None
    })
}

fn write_heads(writer: &mut Writer, heads: &[ChainHead]) {
    writer.list(heads, |writer, head| {
        writer
            .text(&head.chain.to_string())
            .u64(head.number.get())
            .text(&head.entry.to_string());
    });
}

fn read_head(reader: &mut Reader<'_>) -> Result<ChainHead, Malformed> {
    Ok(ChainHead {
        chain: read_chain(reader)?,
        number: read_number(reader)?,
        entry: read_entry(reader)?,
    })
}

impl Ask {
    #[must_use]
    pub const fn root(&self) -> &Root {
        match self {
            Self::Entries { root, .. } | Self::Named { root, .. } => root,
        }
    }

    /// A hash that names this ask.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        Self::digest_of(&self.encode())
    }

    /// The same, of an ask that is encoded already.
    #[must_use]
    pub fn digest_of(encoded: &[u8]) -> [u8; 32] {
        *Digest::of(ENTRIES, encoded).as_bytes()
    }

    /// A hash that names what is asked next by itself after the ask named
    /// `before`, when the page gave of each of these chains up to these
    /// entries. Two that agree on the ask before and on the page agree on
    /// this, and neither needs the whole ask for it.
    #[must_use]
    pub fn digest_after(
        before: &[u8; 32],
        given: &BTreeMap<ChainId, BTreeSet<EntryId>>,
    ) -> [u8; 32] {
        let mut writer = Writer::new(ONWARD);
        writer.bytes(before);
        for (chain, ends) in given {
            let ends: Vec<_> = ends.iter().copied().collect();
            write_ids(writer.text(&chain.to_string()), &ends);
        }
        *Digest::of(ONWARD, &writer.finish()).as_bytes()
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Entries {
                root,
                bare,
                after,
                until,
                tips,
                parts,
            } => {
                let mut writer = Writer::new(ENTRIES);
                writer.text(&root.to_string()).tag(u8::from(*bare));
                write_chain(&mut writer, after.as_ref());
                write_chain(&mut writer, until.as_ref());
                write_tips(&mut writer, tips);
                writer.list(parts, |writer, part| part.write(writer));
                writer.finish()
            }
            Self::Named {
                root,
                parts,
                places,
                runs,
                lacks,
                rests,
            } => {
                let mut writer = Writer::new(NAMED);
                writer
                    .text(&root.to_string())
                    .list(parts, |writer, part| part.write(writer))
                    .tag(u8::from(*places))
                    .list(runs, |writer, (chain, runs)| {
                        writer.text(&chain.to_string());
                        write_runs(writer, runs);
                    });
                write_ids(&mut writer, lacks);
                write_ids(&mut writer, rests);
                writer.finish()
            }
        }
    }

    /// The root that an encoded ask is of. Nothing after it is read, so the
    /// rest may be malformed.
    ///
    /// # Errors
    ///
    /// Refuses bytes that do not begin as an ask does.
    pub fn root_of(bytes: &[u8]) -> Result<Root, Malformed> {
        match Reader::any(bytes)? {
            (ENTRIES | NAMED, mut reader) => Root::parse(reader.text("the root")?),
            _ => Err(Malformed::Invalid("an ask of a known kind")),
        }
    }

    /// Reads an ask off the wire.
    ///
    /// # Errors
    ///
    /// Refuses bytes that are not an ask in its one form.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let (kind, mut reader) = Reader::any(bytes)?;
        let root = |reader: &mut Reader<'_>| Root::parse(reader.text("the root")?);
        let ask = match kind {
            ENTRIES => Self::Entries {
                root: root(&mut reader)?,
                bare: read_flag(&mut reader, "whether the foundings are missing")?,
                after: read_bound(&mut reader)?,
                until: read_bound(&mut reader)?,
                tips: reader.list("the tips", |reader| {
                    Ok((read_chain(reader)?, read_entry(reader)?))
                })?,
                parts: read_parts(&mut reader)?,
            },
            NAMED => Self::Named {
                root: root(&mut reader)?,
                parts: read_parts(&mut reader)?,
                places: read_flag(&mut reader, "whether to say what is changed")?,
                runs: reader.list("the chains", |reader| {
                    Ok((read_chain(reader)?, read_runs(reader)?))
                })?,
                lacks: reader.list("the entries it lacks", read_entry)?,
                rests: reader.list("the entries it cannot judge", read_entry)?,
            },
            _ => return Err(Malformed::Invalid("an ask of a known kind")),
        };
        reader.finish()?;
        Ok(ask)
    }
}

impl Reply {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let deliveries = |writer: &mut Writer, entries: &[Vec<u8>]| {
            writer.list(entries, |writer, entry| {
                writer.bytes(entry);
            });
        };
        match self {
            Self::Nothing => Writer::new(NOTHING).finish(),
            Self::Entries {
                entries,
                walked,
                heads,
                more,
            } => {
                let mut writer = Writer::new(GIVES);
                deliveries(&mut writer, entries);
                writer.list(walked, |writer, part| {
                    writer.u64(*part);
                });
                write_heads(&mut writer, heads);
                writer.tag(u8::from(*more));
                writer.finish()
            }
            Self::Named {
                entries,
                by,
                outside,
                labels,
                done,
            } => {
                let mut writer = Writer::new(ANSWERS);
                deliveries(&mut writer, entries);
                write_heads(&mut writer, by);
                writer.list(outside, |writer, (part, counts)| {
                    write_counts(writer.u64(*part), counts);
                });
                writer.list(labels, |writer, (what, counts)| {
                    Placing::write(what.as_ref(), writer);
                    write_counts(writer, counts);
                });
                writer.u64(*done);
                writer.finish()
            }
        }
    }

    /// Reads a reply off the wire.
    ///
    /// # Errors
    ///
    /// Refuses bytes that are not a reply in its one form.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let all = |entries: Listed<'_, &[u8]>| entries.map(<[u8]>::to_vec).collect();
        Ok(match Reading::of(bytes)? {
            Reading::Nothing => Self::Nothing,
            Reading::Entries {
                entries,
                walked,
                heads,
                more,
            } => Self::Entries {
                entries: all(entries),
                walked: walked.collect(),
                heads: heads.collect(),
                more,
            },
            Reading::Named {
                entries,
                by,
                outside,
                labels,
                done,
            } => Self::Named {
                entries: all(entries),
                by: by.collect(),
                outside: outside
                    .map(|(part, counts)| (part, counts.collect()))
                    .collect(),
                labels: labels
                    .map(|(what, counts)| (what, counts.collect()))
                    .collect(),
                done,
            },
        })
    }
}

impl<'a> Reading<'a> {
    /// As [`Reply::decode`], without taking anything out.
    ///
    /// # Errors
    ///
    /// Refuses bytes that are not a reply in its one form.
    pub fn of(bytes: &'a [u8]) -> Result<Self, Malformed> {
        let (kind, mut reader) = Reader::any(bytes)?;
        let reply = match kind {
            NOTHING => Self::Nothing,
            GIVES => Self::Entries {
                entries: reader.listed("the entries", read_delivery)?,
                walked: reader.listed("the parts", |reader| reader.u64("a part"))?,
                heads: reader.listed("the heads", read_head)?,
                more: read_flag(&mut reader, "whether there is more")?,
            },
            ANSWERS => Self::Named {
                entries: reader.listed("the entries", read_delivery)?,
                by: reader.listed("the heads", read_head)?,
                outside: reader.listed("the parts", |reader| {
                    Ok((reader.u64("a part")?, read_counts(reader)?))
                })?,
                labels: reader.listed("the labels", |reader| {
                    Ok((Placing::read(reader)?, read_counts(reader)?))
                })?,
                done: reader.u64("how many were looked at")?,
            },
            _ => return Err(Malformed::Invalid("a reply of a known kind")),
        };
        reader.finish()?;
        Ok(reply)
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    fn at(number: u64) -> Sequence {
        Sequence::new(number).unwrap_or(Sequence::FIRST)
    }

    #[test]
    fn what_is_in_no_run_comes_as_runs() {
        let chain = ChainId::LEAST;
        let mut spots = Spots::default();
        let whole = |from, to| vec![(at(from), at(to))];
        assert_eq!(spots.outside(&chain, at(1), at(9)), whole(1, 9));
        spots.add_run(chain, at(3), at(4), |_, _| false);
        spots.add_run(chain, at(7), at(7), |_, _| false);
        for number in 1..=9 {
            for to in number..=9 {
                let found = spots.outside(&chain, at(number), at(to));
                let is_found = |one| found.iter().any(|(a, b)| (*a..=*b).contains(&at(one)));
                for one in 1..=9 {
                    let is_out = (number..=to).contains(&one) && ![3, 4, 7].contains(&one);
                    assert_eq!(is_found(one), is_out, "{one} of {number} to {to}");
                }
            }
        }
        assert_eq!(spots.outside(&chain, at(3), at(4)), Vec::new());
        spots.add_run(chain, at(8), Sequence::LAST, |_, _| false);
        assert_eq!(spots.outside(&chain, at(5), Sequence::LAST), whole(5, 6));
    }

    #[test]
    fn what_was_told_of_a_chain_reads_back() -> Result<(), Malformed> {
        let head = ChainHead {
            chain: ChainId::LEAST,
            number: at(9),
            entry: EntryId::LEAST,
        };
        let none = Told::of(head);
        let some = Told {
            outside: BTreeMap::from([(Part::All, at(3)), (Part::Mine, at(9))]),
            no_entity: Some(at(4)),
            ..none
        };
        for told in [none, some] {
            assert_eq!(Told::decode(&told.encode())?, told);
        }
        Ok(())
    }

    /// A bookmark reads back as it was written, and one that is further on is
    /// the greater.
    #[test]
    fn a_bookmark_reads_back_and_is_in_the_order_of_a_walk() -> Result<(), Malformed> {
        let (chain, id) = (ChainId::LEAST, EntryId::LEAST);
        let start = Bookmark::at(Stop::Entries {
            after: None,
            walked: None,
            known: BTreeMap::from([(chain, LookBack::Nothing)]),
            shared: BTreeMap::new(),
        });
        let later = Bookmark {
            again: true,
            spent: 7,
            skipped: true,
            unfit: 900,
            ..Bookmark::at(Stop::Entries {
                after: Some(chain),
                walked: Some(BTreeSet::from([Part::All, Part::Mine])),
                known: BTreeMap::from([(chain, LookBack::Older)]),
                shared: BTreeMap::from([(chain, BTreeSet::from([id]))]),
            })
        };
        let marks = [
            start,
            later,
            Bookmark::at(Stop::Headers(Next::FIRST)),
            Bookmark::at(Stop::Headers(Next::Number(chain, at(7)))),
            Bookmark::at(Stop::Headers(Next::Entry(id))),
            Bookmark::at(Stop::Follow(Next::FIRST)),
            Bookmark::at(Stop::Rests(Next::Entry(id))),
        ];
        assert!(marks.is_sorted());
        for mark in marks {
            assert_eq!(Bookmark::decode(&mark.encode())?, mark);
        }
        Ok(())
    }

    /// Runs that touch or lie over each other are one, and two that something
    /// lies between stay two.
    #[test]
    fn runs_join_only_where_nothing_lies_between() {
        let chain = ChainId::LEAST;
        let mut spots = Spots::default();
        let apart = |_, _| false;
        for (from, to) in [(5, 6), (10, 12), (7, 7), (1, 2), (11, 20)] {
            spots.add_run(chain, at(from), at(to), apart);
        }
        let runs = |spots: &Spots| -> Vec<_> {
            spots.runs().map(|(_, a, b)| (a.get(), b.get())).collect()
        };
        assert_eq!(runs(&spots), [(1, 2), (5, 7), (10, 20)]);
        assert_eq!(spots.run_end(&chain, at(6)), Some(at(7)));
        assert_eq!(spots.run_end(&chain, at(8)), None);
        spots.add_run(chain, at(9), at(9), |from, to| (from, to) == (at(7), at(9)));
        assert_eq!(runs(&spots), [(1, 2), (5, 20)]);
        spots.add_run(chain, at(1), at(30), apart);
        assert_eq!(runs(&spots), [(1, 30)]);
    }
}
