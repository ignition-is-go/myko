//! The content of an entry: what a holder may be refused.
//!
//! Content is kept as the bytes its writer hashed, with the random salt that
//! went into the hash. A node can store and pass on content of a kind it does
//! not read.

use std::{collections::BTreeSet, num::NonZeroU64, sync::Arc};

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    hash::Digest,
    header::{ChainHead, ContentHash, RootKind, Sequence},
    id::{ChainId, EntryId, NodeId, PrincipalId, Root},
    key::PublicKey,
    reads::{SignedReads, read_ready, write_ready},
    statement::Statement,
    strict::{Ballot, Decision, ListChange, ListVersion, NodeList, RecordVersion},
    subject::{Payload, Subject, TypeName},
};

const FOUND_PRINCIPAL: &str = "myko/found-principal/1";
const FOUND_THING: &str = "myko/found-thing/1";
const CHANGE: &str = "myko/change/5";
const RECEIPT: &str = "myko/receipt/2";
const CHANGE_NODES: &str = "myko/change-nodes/1";
const FINISHED: &str = "myko/finished/1";
const COMMANDS: &str = "myko/commands/1";

/// A random value hashed with the content, so a holder of the header cannot
/// confirm a guess at the content. It also keeps two foundings with equal
/// content apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Salt(pub [u8; 32]);

/// Whole milliseconds. As a limit, 0 disables it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Millis(pub u64);

/// A node's wall clock, in whole milliseconds since 1970 UTC. It orders
/// nothing. On an entry it is advisory, and on a receipt it judges expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WallTime(pub u64);

/// The command that produced an entry. Entries of one group apply together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Group(pub [u8; 16]);

/// Content as written: the salt and the bytes the header's hash covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub(crate) salt: Salt,
    pub(crate) bytes: Arc<[u8]>,
}

/// What a node finds when it opens content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opened {
    Content(Content),
    /// A kind this build does not read, or a form of one that it does: bytes
    /// in order as far as a tag or an algorithm it does not know. The text says
    /// which, such as `myko/removal/1 with removal tag 9`. The entry is still
    /// stored and passed on as written, and a later build may read it.
    UnknownKind(String),
}

impl Sealed {
    #[must_use]
    pub fn seal(content: &Content, salt: Salt) -> Self {
        Self {
            salt,
            bytes: content.encode().into(),
        }
    }

    #[must_use]
    pub fn hash(&self) -> ContentHash {
        let mut salted = self.salt.0.to_vec();
        salted.extend_from_slice(&self.bytes);
        ContentHash(Digest::of("myko/content/1", &salted))
    }

    /// # Errors
    ///
    /// Refuses content of a known kind that no build reads. See
    /// [`Malformed::unknown_form`].
    pub fn open(&self) -> Result<Opened, Malformed> {
        let (kind, mut reader) = Reader::any(&self.bytes)?;
        match Content::read(kind, &mut reader) {
            Ok(Some(content)) => {
                reader.finish()?;
                Ok(Opened::Content(content))
            }
            Ok(None) => Ok(Opened::UnknownKind(kind.to_owned())),
            Err(malformed) => malformed.unknown_form().map_or(Err(malformed), |form| {
                Ok(Opened::UnknownKind(format!("{kind} with {form}")))
            }),
        }
    }

    /// Whether this kind of content may lie at a place that founds `founds`.
    /// A kind that this build does not read may be a later founding, or not be
    /// one, so it may lie at any place.
    pub(crate) fn may_found(&self, founds: Option<RootKind>) -> bool {
        match Reader::any(&self.bytes) {
            Ok((FOUND_PRINCIPAL, _)) => founds == Some(RootKind::Principal),
            Ok((FOUND_THING, _)) => founds == Some(RootKind::Thing),
            Ok((CHANGE | RECEIPT | CHANGE_NODES | FINISHED | COMMANDS, _)) => founds.is_none(),
            Ok((other, _)) => founds.is_none() || !Statement::is_kind(other),
            Err(_) => false,
        }
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.bytes(&self.salt.0).bytes(&self.bytes);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let salt = reader
            .bytes("the salt")?
            .try_into()
            .map(Salt)
            .map_err(|_| Malformed::Invalid("a salt is 32 bytes"))?;
        Ok(Self {
            salt,
            bytes: reader.bytes("the content")?.into(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    FoundPrincipal(FoundPrincipal),
    FoundThing(FoundThing),
    Change(Box<Change>),
    Receipt(Receipt),
    ChangeNodes(ListChange),
    FinishedTransactions(FinishedTransactions),
    Commands(Commands),
    Statement(Box<Statement>),
}

impl Content {
    /// Reads the fields of `kind`. `None` when this build does not read it.
    fn read(kind: &str, reader: &mut Reader<'_>) -> Result<Option<Self>, Malformed> {
        Ok(Some(match kind {
            FOUND_PRINCIPAL => Self::FoundPrincipal(FoundPrincipal::read(reader)?),
            FOUND_THING => Self::FoundThing(FoundThing {
                owner: PrincipalId::parse(reader.text("the owner")?)?,
                ty: TypeName::read(reader)?,
            }),
            CHANGE => Self::Change(Box::new(Change::read(reader)?)),
            RECEIPT => Self::Receipt(Receipt::read(reader)?),
            CHANGE_NODES => Self::ChangeNodes(ListChange::read(reader)?),
            FINISHED => Self::FinishedTransactions(FinishedTransactions::read(reader)?),
            COMMANDS => Self::Commands(Commands::read(reader)?),
            other => {
                return Ok(Statement::read(other, reader)?
                    .map(|statement| Self::Statement(Box::new(statement))));
            }
        }))
    }

    fn encode(&self) -> Vec<u8> {
        match self {
            Self::FoundPrincipal(founding) => {
                let mut writer = Writer::new(FOUND_PRINCIPAL);
                founding.nodes.write(&mut writer);
                writer.list(&founding.recovery, |writer, key| {
                    writer.text(&key.to_string());
                });
                writer.u64(founding.undo_window.0);
                writer.finish()
            }
            Self::FoundThing(founding) => {
                let mut writer = Writer::new(FOUND_THING);
                writer.text(&founding.owner.to_string());
                founding.ty.write(&mut writer);
                writer.finish()
            }
            Self::Change(change) => {
                let mut writer = Writer::new(CHANGE);
                change.write(&mut writer);
                writer.finish()
            }
            Self::Receipt(receipt) => {
                let mut writer = Writer::new(RECEIPT);
                receipt.write(&mut writer);
                writer.finish()
            }
            Self::ChangeNodes(change) => {
                let mut writer = Writer::new(CHANGE_NODES);
                change.write(&mut writer);
                writer.finish()
            }
            Self::FinishedTransactions(finished) => {
                let mut writer = Writer::new(FINISHED);
                finished.write(&mut writer);
                writer.finish()
            }
            Self::Commands(commands) => {
                let mut writer = Writer::new(COMMANDS);
                commands.write(&mut writer);
                writer.finish()
            }
            Self::Statement(statement) => statement.encode(),
        }
    }
}

/// The first entry of a principal. It names the first designated nodes, which
/// are version 1 of the node list, and the recovery keys in order of rank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundPrincipal {
    pub nodes: NodeList,
    pub recovery: Vec<PublicKey>,
    pub undo_window: Millis,
}

impl FoundPrincipal {
    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let nodes = NodeList::read(reader)?;
        let recovery = reader.list("the recovery keys", |reader| {
            PublicKey::parse(reader.text("a recovery key")?)
        })?;
        // NOTE(ts): the keys are ranked, so they are not sorted. A key named
        // twice would hold two ranks.
        let distinct: BTreeSet<_> = recovery.iter().collect();
        if distinct.len() != recovery.len() {
            return Err(Malformed::Invalid("a recovery key is named once"));
        }
        Ok(Self {
            nodes,
            recovery,
            undo_window: Millis(reader.u64("the undo window")?),
        })
    }
}

/// The first entry of a top-level thing. It names the owner, whose designated
/// nodes decide the thing's strict records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundThing {
    pub owner: PrincipalId,
    pub ty: TypeName,
}

/// The one statement a change is written under. It stands or falls with that
/// statement, and no other brings it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActsBy {
    /// The change is made for the root's owner, and the writer is on the
    /// owner's node list at this version. The list is the owner's own
    /// statement, so nothing else is named.
    Designation(ListVersion),
    /// The entry that lets the writer's node act for the root's owner: an
    /// acts-for statement, a grant to the node, or a lending.
    Statement(EntryId),
    /// The change is made for a principal that holds this grant, and the
    /// writer is on that principal's node list at this version.
    Grant { grant: EntryId, list: ListVersion },
}

/// How far a change sits above the changes it names: one more than the
/// greatest height among them, and 1 when it names none.
///
/// The writer states it and readers use the stated number. It orders the
/// members of a collision for display. It never decides whether two changes
/// collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Height(NonZeroU64);

impl Height {
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    #[must_use]
    pub const fn new(height: u64) -> Option<Self> {
        match NonZeroU64::new(height) {
            Some(height) => Some(Self(height)),
            None => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// The height of a change that names changes of these heights. Any writer
    /// can state the maximum, so a change above it stays at the maximum.
    #[must_use]
    pub fn above(named: impl IntoIterator<Item = Self>) -> Self {
        named
            .into_iter()
            .max()
            .map_or(Self::FIRST, |greatest| Self(greatest.0.saturating_add(1)))
    }
}

/// The entries a writer had seen for what it changes, and the height that
/// gives the change. A change that names another replaces it. Two changes
/// that do not name each other are concurrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    entries: Vec<EntryId>,
    height: Height,
}

impl Default for Seen {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl Seen {
    /// Names `entries` at the first height. Only a holder of the named
    /// entries knows their heights, so a node states the height when it
    /// writes, with [`Seen::at`].
    #[must_use]
    pub fn new(mut entries: Vec<EntryId>) -> Self {
        entries.sort();
        entries.dedup();
        Self {
            entries,
            height: Height::FIRST,
        }
    }

    #[must_use]
    pub fn at(self, height: Height) -> Self {
        Self { height, ..self }
    }

    #[must_use]
    pub fn entries(&self) -> &[EntryId] {
        &self.entries
    }

    #[must_use]
    pub const fn height(&self) -> Height {
        self.height
    }

    fn write(&self, writer: &mut Writer) {
        writer
            .list(&self.entries, |writer, entry| {
                writer.text(&entry.to_string());
            })
            .u64(self.height.get());
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let entries = reader.list("the entries seen", |reader| {
            EntryId::parse(reader.text("an entry seen")?)
        })?;
        strictly_ascending(&entries, |entry| *entry, "entries seen are ordered by id")?;
        Ok(Self {
            entries,
            height: Height::new(reader.u64("the height")?)
                .ok_or(Malformed::Invalid("heights start at 1"))?,
        })
    }
}

/// One field set or deleted. A node that does not know the field keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEdit {
    pub field: Arc<str>,
    /// `None` deletes the field.
    pub value: Option<Payload>,
    pub seen: Seen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEdits(Vec<FieldEdit>);

impl FieldEdits {
    /// `None` when no field is named, or one is named twice.
    #[must_use]
    pub fn new(mut edits: Vec<FieldEdit>) -> Option<Self> {
        edits.sort_by(|left, right| left.field.cmp(&right.field));
        let distinct = edits
            .windows(2)
            .all(|pair| matches!(pair, [left, right] if left.field != right.field));
        (distinct && !edits.is_empty()).then_some(Self(edits))
    }

    #[must_use]
    pub fn edits(&self) -> &[FieldEdit] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Fields(FieldEdits),
    Remove(Seen),
}

impl Edit {
    /// This edit with what `seen` gives for each field, or for the removal,
    /// which has no field.
    #[must_use]
    pub fn map_seen(mut self, mut seen: impl FnMut(Option<&str>, &Seen) -> Seen) -> Self {
        match &mut self {
            Self::Fields(fields) => {
                for edit in &mut fields.0 {
                    edit.seen = seen(Some(&edit.field), &edit.seen);
                }
            }
            Self::Remove(named) => *named = seen(None, named),
        }
        self
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        match self {
            Self::Fields(fields) => {
                writer.tag(1).list(&fields.0, |writer, edit| {
                    writer.text(&edit.field);
                    match &edit.value {
                        Some(value) => writer.tag(1).bytes(value.as_bytes()),
                        None => writer.tag(0),
                    };
                    edit.seen.write(writer);
                });
            }
            Self::Remove(seen) => {
                writer.tag(2);
                seen.write(writer);
            }
        }
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        match reader.tag("the edit")? {
            1 => {
                let edits = reader.list("the fields", |reader| {
                    Ok(FieldEdit {
                        field: reader.text("a field name")?.into(),
                        value: match reader.tag("a field value")? {
                            0 => None,
                            1 => Some(Payload::new(reader.bytes("a field value")?)),
                            tag => {
                                return Err(Malformed::UnknownTag {
                                    what: "field value",
                                    tag,
                                });
                            }
                        },
                        seen: Seen::read(reader)?,
                    })
                })?;
                strictly_ascending(&edits, |edit| edit.field.clone(), "fields are ordered")?;
                if edits.is_empty() {
                    return Err(Malformed::Invalid("an edit names at least one field"));
                }
                Ok(Self::Fields(FieldEdits(edits)))
            }
            2 => Ok(Self::Remove(Seen::read(reader)?)),
            tag => Err(Malformed::UnknownTag { what: "edit", tag }),
        }
    }

    /// What a voter signs to agree to this edit as `record` of `subject`.
    /// The votes are not part of it, so they can be gathered before the
    /// entry that carries them is built.
    #[must_use]
    pub fn ballot(
        &self,
        owner: PrincipalId,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        record: RecordVersion,
        list: ListVersion,
    ) -> Ballot {
        Ballot {
            owner,
            root,
            ty: ty.clone(),
            subject: subject.clone(),
            record,
            list,
            change: self.hash(ty, subject),
        }
    }

    /// The hash of this edit of `subject`. It covers the type and the subject
    /// as well: a promise shows the hash alone, and it must name one change.
    pub(crate) fn hash(&self, ty: &TypeName, subject: &Subject) -> Digest {
        let mut writer = Writer::new("myko/motion/1");
        ty.write(&mut writer);
        subject.write(&mut writer);
        self.write(&mut writer);
        Digest::of("myko/motion-hash/1", &writer.finish())
    }
}

/// Whether a change needed agreement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authority {
    Relaxed,
    Strict(Decision),
    /// A decision of a root's level, with what the voters said they read. The
    /// votes cover the change and not the statements, which prove themselves.
    Level {
        decision: Decision,
        ready: Vec<SignedReads>,
    },
}

impl Authority {
    /// What the voters decided. `None` for a relaxed change.
    #[must_use]
    pub const fn decision(&self) -> Option<&Decision> {
        match self {
            Self::Relaxed => None,
            Self::Strict(decision) | Self::Level { decision, .. } => Some(decision),
        }
    }

    /// What the voters said they read.
    #[must_use]
    pub fn ready(&self) -> &[SignedReads] {
        match self {
            Self::Relaxed | Self::Strict(_) => &[],
            Self::Level { ready, .. } => ready,
        }
    }
}

/// A person's proof, made for one change, as the provider issued it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshProof(pub Arc<[u8]>);

/// Where a change came from, as the node that wrote it says.
///
/// The node signs for all of it. Nothing here proves that the person asked
/// for the change: a reader trusts it as far as it trusts the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The transaction the change is part of. Its changes may be in several
    /// entries, and it is the same transaction in every chain that names it.
    pub transaction: Arc<str>,
    /// `None` for a change that no command made.
    pub operation: Option<Operation>,
}

/// The command that made a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub command: Arc<str>,
    /// The user the node had signed in.
    pub user: Option<Arc<str>>,
    /// The transaction this change reverses a part of.
    pub undoes: Option<Arc<str>>,
    /// The connection the command came in on. It names no person.
    pub client: Option<Arc<str>>,
    /// The commands that led to this one, the first of them first.
    pub lineage: Vec<Arc<str>>,
}

impl Origin {
    fn write(&self, writer: &mut Writer) {
        writer.text(&self.transaction);
        let Some(operation) = &self.operation else {
            writer.tag(0);
            return;
        };
        writer.tag(1).text(&operation.command);
        for text in [&operation.user, &operation.undoes, &operation.client] {
            write_text_if(writer, text.as_ref());
        }
        writer.list(&operation.lineage, |writer, command| {
            writer.text(command);
        });
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            transaction: reader.text("the transaction")?.into(),
            operation: match reader.tag("the operation")? {
                0 => None,
                1 => Some(Operation {
                    command: reader.text("the command")?.into(),
                    user: read_text_if(reader, "the user")?,
                    undoes: read_text_if(reader, "the transaction undone")?,
                    client: read_text_if(reader, "the connection")?,
                    lineage: reader.list("the lineage", |reader| {
                        Ok(reader.text("a command of the lineage")?.into())
                    })?,
                }),
                tag => {
                    return Err(Malformed::UnknownTag {
                        what: "operation",
                        tag,
                    });
                }
            },
        })
    }
}

fn write_text_if(writer: &mut Writer, text: Option<&Arc<str>>) {
    match text {
        Some(text) => writer.tag(1).text(text),
        None => writer.tag(0),
    };
}

fn read_text_if(
    reader: &mut Reader<'_>,
    what: &'static str,
) -> Result<Option<Arc<str>>, Malformed> {
    match reader.tag(what)? {
        0 => Ok(None),
        1 => Ok(Some(reader.text(what)?.into())),
        tag => Err(Malformed::UnknownTag { what, tag }),
    }
}

/// A node's statement that transactions it carried out are at their end.
///
/// It covers every entry of each transaction that is before it in its own
/// chain, and it is final there. A later entry with the same id and user is no
/// part of the transaction, and a later statement about it says nothing. It
/// says nothing of entries in other chains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedTransactions {
    pub writer: NodeId,
    transactions: Vec<Finish>,
}

/// One transaction that is at its end, and the user it was for.
///
/// Clients choose the ids, so two users can choose the same one. A transaction
/// is known by both together.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finish {
    pub transaction: Arc<str>,
    pub user: Arc<str>,
}

impl FinishedTransactions {
    /// `None` when no transaction is named, or one is named twice.
    #[must_use]
    pub fn new(writer: NodeId, mut transactions: Vec<Finish>) -> Option<Self> {
        transactions.sort();
        strictly_ascending(&transactions, Clone::clone, "once").ok()?;
        (!transactions.is_empty()).then_some(Self {
            writer,
            transactions,
        })
    }

    #[must_use]
    pub fn transactions(&self) -> &[Finish] {
        &self.transactions
    }

    fn write(&self, writer: &mut Writer) {
        writer.text(&self.writer.to_string());
        writer.list(&self.transactions, |writer, finish| {
            writer.text(&finish.transaction).text(&finish.user);
        });
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let writer = NodeId::parse(reader.text("the writer")?)?;
        let transactions = reader.list("the transactions", |reader| {
            Ok(Finish {
                transaction: reader.text("a transaction")?.into(),
                user: reader.text("its user")?.into(),
            })
        })?;
        strictly_ascending(
            &transactions,
            Clone::clone,
            "finished transactions are ordered",
        )?;
        if transactions.is_empty() {
            return Err(Malformed::Invalid(
                "a statement names at least one finished transaction",
            ));
        }
        Ok(Self {
            writer,
            transactions,
        })
    }
}

/// A node's statement about commands of its own that reached its journal in
/// parts.
///
/// A journal can be cut between two entries of one command. So the commit that
/// holds the first part of a command, and not its end, names the command here.
/// A later statement names it once more when it is at its end. A command that
/// was named and has no end when the node starts again was interrupted. A
/// command that is stored in one commit is never named.
///
/// A node states this only under a root whose owner designated it. What a
/// command wrote under another root is named in the statement under the
/// node's own root, as [`Elsewhere`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commands {
    pub writer: NodeId,
    began: Vec<Began>,
    ended: Vec<Group>,
    seen: Vec<Group>,
    elsewhere: Vec<Elsewhere>,
}

/// The entries of a command that began, in the writer's chain under another
/// root than the one the statement is under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elsewhere {
    pub command: Group,
    pub root: Root,
    /// As [`Began::entries`], and in the writer's chain under `root`.
    pub entries: Vec<(u64, u64)>,
}

/// A command whose end is not stored yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Began {
    pub command: Group,
    pub name: Arc<str>,
    pub transaction: Arc<str>,
    /// `None` when no person ran it.
    pub user: Option<Arc<str>>,
    /// Its entries before this statement, as ranges of numbers in this chain,
    /// each with its first and its last.
    pub entries: Vec<(u64, u64)>,
}

impl Commands {
    /// `None` when no command is named, or one is named twice in one list.
    /// `seen` are the interrupted commands that an operator has dealt with.
    #[must_use]
    pub fn new(
        writer: NodeId,
        mut began: Vec<Began>,
        mut ended: Vec<Group>,
        mut seen: Vec<Group>,
    ) -> Option<Self> {
        began.sort_by_key(|began| began.command);
        ended.sort_unstable();
        seen.sort_unstable();
        let commands = Self {
            writer,
            began,
            ended,
            seen,
            elsewhere: Vec::new(),
        };
        commands.checked().ok()
    }

    /// The same statement, which also names what its commands wrote under
    /// other roots. `None` when one of these names a command that did not
    /// begin here, names no entry, or a command and a root are named twice.
    #[must_use]
    pub fn with_elsewhere(mut self, mut elsewhere: Vec<Elsewhere>) -> Option<Self> {
        elsewhere.sort_by_key(|part| (part.command, part.root));
        self.elsewhere = elsewhere;
        self.checked().ok()
    }

    /// What the commands that began wrote under other roots.
    #[must_use]
    pub fn elsewhere(&self) -> &[Elsewhere] {
        &self.elsewhere
    }

    #[must_use]
    pub fn began(&self) -> &[Began] {
        &self.began
    }

    #[must_use]
    pub fn ended(&self) -> &[Group] {
        &self.ended
    }

    #[must_use]
    pub fn seen(&self) -> &[Group] {
        &self.seen
    }

    fn checked(self) -> Result<Self, Malformed> {
        const ORDERED: &str = "commands are named once and in order";
        strictly_ascending(&self.began, |began| began.command, ORDERED)?;
        strictly_ascending(&self.ended, |ended| *ended, ORDERED)?;
        strictly_ascending(&self.seen, |seen| *seen, ORDERED)?;
        if self.began.is_empty() && self.ended.is_empty() && self.seen.is_empty() {
            return Err(Malformed::Invalid("a statement names at least one command"));
        }
        let ordered = |entries: &[(u64, u64)]| {
            entries.iter().all(|(first, last)| first <= last)
                && entries
                    .windows(2)
                    .all(|pair| matches!(pair, [left, right] if left.1 < right.0))
        };
        let in_order = self.began.iter().all(|began| ordered(&began.entries))
            && self.elsewhere.iter().all(|part| ordered(&part.entries));
        if !in_order {
            return Err(Malformed::Invalid(
                "the entries of a command are ranges in order",
            ));
        }
        strictly_ascending(&self.elsewhere, |part| (part.command, part.root), ORDERED)?;
        let began = |part: &Elsewhere| {
            !part.entries.is_empty() && self.began.iter().any(|began| began.command == part.command)
        };
        if !self.elsewhere.iter().all(began) {
            return Err(Malformed::Invalid(
                "what a command wrote elsewhere is of a command that began here",
            ));
        }
        Ok(self)
    }

    fn write(&self, writer: &mut Writer) {
        let group = |writer: &mut Writer, group: &Group| {
            writer.bytes(&group.0);
        };
        writer.text(&self.writer.to_string());
        writer.list(&self.began, |writer, began| {
            writer
                .bytes(&began.command.0)
                .text(&began.name)
                .text(&began.transaction);
            match &began.user {
                None => writer.tag(0),
                Some(user) => writer.tag(1).text(user),
            };
            writer.list(&began.entries, |writer, (first, last)| {
                writer.u64(*first).u64(*last);
            });
        });
        writer.list(&self.ended, group).list(&self.seen, group);
        // A statement that names nothing elsewhere has the form it had before
        // this part was added.
        if !self.elsewhere.is_empty() {
            writer.list(&self.elsewhere, |writer, part| {
                writer.bytes(&part.command.0).text(&part.root.to_string());
                writer.list(&part.entries, |writer, (first, last)| {
                    writer.u64(*first).u64(*last);
                });
            });
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let mut commands = Self {
            writer: NodeId::parse(reader.text("the writer")?)?,
            began: reader.list("the commands that began", |reader| {
                Ok(Began {
                    command: read_group(reader)?,
                    name: reader.text("a command's name")?.into(),
                    transaction: reader.text("its transaction")?.into(),
                    user: match reader.tag("its user")? {
                        0 => None,
                        1 => Some(reader.text("its user")?.into()),
                        tag => {
                            return Err(Malformed::UnknownTag {
                                what: "command user",
                                tag,
                            });
                        }
                    },
                    entries: reader.list("its entries", |reader| {
                        Ok((reader.u64("a first entry")?, reader.u64("a last entry")?))
                    })?,
                })
            })?,
            ended: reader.list("the commands that ended", read_group)?,
            seen: reader.list("the commands that were seen", read_group)?,
            elsewhere: Vec::new(),
        };
        if !reader.is_at_end() {
            commands.elsewhere = reader.list("what they wrote elsewhere", |reader| {
                Ok(Elsewhere {
                    command: read_group(reader)?,
                    root: Root::parse(reader.text("a root")?)?,
                    entries: reader.list("its entries", |reader| {
                        Ok((reader.u64("a first entry")?, reader.u64("a last entry")?))
                    })?,
                })
            })?;
            if commands.elsewhere.is_empty() {
                return Err(Malformed::Invalid(
                    "a statement that names nothing elsewhere ends before that",
                ));
            }
        }
        commands.checked()
    }
}

fn read_group(reader: &mut Reader<'_>) -> Result<Group, Malformed> {
    reader
        .bytes("the group")?
        .try_into()
        .map(Group)
        .map_err(|_| Malformed::Invalid("a group is 16 bytes"))
}

/// One change to one entity or edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub writer: NodeId,
    pub made_for: PrincipalId,
    pub by: ActsBy,
    pub group: Group,
    /// `None` for a change the node made by itself, as a migration does.
    pub origin: Option<Origin>,
    pub ty: TypeName,
    pub subject: Subject,
    pub edit: Edit,
    pub authority: Authority,
    pub fresh_proof: Option<FreshProof>,
    pub time: WallTime,
}

impl Change {
    /// The hash a vote for this change covers.
    #[must_use]
    pub fn motion_hash(&self) -> Digest {
        self.edit.hash(&self.ty, &self.subject)
    }

    /// What a voter signs to agree to this change as `record` of its subject.
    #[must_use]
    pub fn ballot(
        &self,
        owner: PrincipalId,
        root: Root,
        record: RecordVersion,
        list: ListVersion,
    ) -> Ballot {
        self.edit
            .ballot(owner, root, &self.ty, &self.subject, record, list)
    }

    fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.writer.to_string())
            .text(&self.made_for.to_string());
        match &self.by {
            ActsBy::Designation(list) => writer.tag(1).u64(list.get()),
            ActsBy::Statement(entry) => writer.tag(2).text(&entry.to_string()),
            ActsBy::Grant { grant, list } => writer.tag(3).text(&grant.to_string()).u64(list.get()),
        };
        writer.bytes(&self.group.0);
        match &self.origin {
            Some(origin) => origin.write(writer.tag(1)),
            None => {
                writer.tag(0);
            }
        }
        self.ty.write(writer);
        self.subject.write(writer);
        self.edit.write(writer);
        match &self.authority {
            Authority::Relaxed => {
                writer.tag(0);
            }
            Authority::Strict(decision) => {
                writer.tag(1);
                decision.write(writer);
            }
            Authority::Level { decision, ready } => {
                writer.tag(2);
                decision.write(writer);
                write_ready(writer, ready);
            }
        }
        match &self.fresh_proof {
            Some(proof) => writer.tag(1).bytes(&proof.0),
            None => writer.tag(0),
        };
        writer.u64(self.time.0);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            writer: NodeId::parse(reader.text("the writer")?)?,
            made_for: PrincipalId::parse(reader.text("whom it was made for")?)?,
            by: match reader.tag("the acting evidence")? {
                1 => ActsBy::Designation(ListVersion::read(reader)?),
                2 => ActsBy::Statement(EntryId::parse(reader.text("the statement")?)?),
                3 => ActsBy::Grant {
                    grant: EntryId::parse(reader.text("the grant")?)?,
                    list: ListVersion::read(reader)?,
                },
                tag => {
                    return Err(Malformed::UnknownTag {
                        what: "acting evidence",
                        tag,
                    });
                }
            },
            group: read_group(reader)?,
            origin: match reader.tag("the origin")? {
                0 => None,
                1 => Some(Origin::read(reader)?),
                tag => {
                    return Err(Malformed::UnknownTag {
                        what: "origin",
                        tag,
                    });
                }
            },
            ty: TypeName::read(reader)?,
            subject: Subject::read(reader)?,
            edit: Edit::read(reader)?,
            authority: match reader.tag("the authority")? {
                0 => Authority::Relaxed,
                1 => Authority::Strict(Decision::read(reader)?),
                2 => Authority::Level {
                    decision: Decision::read(reader)?,
                    ready: read_ready(reader)?,
                },
                tag => {
                    return Err(Malformed::UnknownTag {
                        what: "authority",
                        tag,
                    });
                }
            },
            fresh_proof: match reader.tag("the fresh proof")? {
                0 => None,
                1 => Some(FreshProof(reader.bytes("the fresh proof")?.into())),
                tag => {
                    return Err(Malformed::UnknownTag {
                        what: "fresh proof",
                        tag,
                    });
                }
            },
            time: WallTime(reader.u64("the time")?),
        })
    }
}

/// A designated node's statement of the heads it holds under one root, and
/// the time. One receipt covers every entry up to each head it names.
///
/// It is an entry in the signer's own chain under that root, so it travels
/// beside the entries it covers, and two receipts that disagree are a fork of
/// the signer's chain.
///
/// It also names the removals its signer holds. A signer names each of them
/// once in its chain, in the next receipt it signs, so what it knew at a
/// receipt is what that receipt and those before it name. An id it cannot
/// read may be named as well, since it may be a removal. A name is an id
/// alone, so it may be of an entry under another root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub owner: PrincipalId,
    pub list: ListVersion,
    pub signer: NodeId,
    heads: Vec<ChainHead>,
    removals: Vec<EntryId>,
    pub time: WallTime,
}

impl Receipt {
    /// `None` when two heads name one chain.
    #[must_use]
    pub fn new(
        owner: PrincipalId,
        list: ListVersion,
        signer: NodeId,
        mut heads: Vec<ChainHead>,
        time: WallTime,
    ) -> Option<Self> {
        heads.sort();
        strictly_ascending(&heads, |head| head.chain, "one head for each chain").ok()?;
        Some(Self {
            owner,
            list,
            signer,
            heads,
            removals: Vec::new(),
            time,
        })
    }

    /// This receipt, naming `removals` as those its signer holds and had not
    /// named before.
    #[must_use]
    pub fn naming(mut self, mut removals: Vec<EntryId>) -> Self {
        removals.sort();
        removals.dedup();
        self.removals = removals;
        self
    }

    #[must_use]
    pub fn heads(&self) -> &[ChainHead] {
        &self.heads
    }

    /// The head this receipt names for `chain`.
    #[must_use]
    pub fn head_in(&self, chain: &ChainId) -> Option<&ChainHead> {
        let at = self
            .heads
            .binary_search_by(|head| head.chain.cmp(chain))
            .ok()?;
        self.heads.get(at)
    }

    /// The removals this receipt names, in the order of their ids.
    #[must_use]
    pub fn removals(&self) -> &[EntryId] {
        &self.removals
    }

    fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.owner.to_string())
            .u64(self.list.get())
            .text(&self.signer.to_string());
        writer.list(&self.heads, |writer, head| {
            writer
                .text(&head.chain.to_string())
                .u64(head.number.get())
                .text(&head.entry.to_string());
        });
        writer.list(&self.removals, |writer, removal| {
            writer.text(&removal.to_string());
        });
        writer.u64(self.time.0);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let owner = PrincipalId::parse(reader.text("the owner")?)?;
        let list = ListVersion::read(reader)?;
        let signer = NodeId::parse(reader.text("the signer")?)?;
        let heads = reader.list("the heads", |reader| {
            Ok(ChainHead {
                chain: ChainId::parse(reader.text("a head's chain")?)?,
                number: Sequence::new(reader.u64("a head's number")?)
                    .ok_or(Malformed::Invalid("chain numbers start at 1"))?,
                entry: EntryId::parse(reader.text("a head's entry")?)?,
            })
        })?;
        strictly_ascending(&heads, |head| head.chain, "heads are ordered by chain")?;
        let removals = reader.list("the removals", |reader| {
            EntryId::parse(reader.text("a removal")?)
        })?;
        strictly_ascending(&removals, |removal| *removal, "removals are ordered by id")?;
        Ok(Self {
            owner,
            list,
            signer,
            heads,
            removals,
            time: WallTime(reader.u64("the time")?),
        })
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::{
        id::ThingId,
        key::{Keypair, Signer as _},
    };

    fn began(command: u8, entries: Vec<(u64, u64)>) -> Began {
        Began {
            command: Group([command; 16]),
            name: "Upload".into(),
            transaction: "t".into(),
            user: None,
            entries,
        }
    }

    fn read(bytes: &[u8]) -> Result<Commands, Malformed> {
        let mut reader = Reader::new(bytes, COMMANDS)?;
        let commands = Commands::read(&mut reader)?;
        reader.finish()?;
        Ok(commands)
    }

    fn written(commands: &Commands) -> Vec<u8> {
        Content::Commands(commands.clone()).encode()
    }

    #[test]
    fn a_statement_names_what_a_command_wrote_under_another_root() -> Result<(), Malformed> {
        let node = NodeId::of_first_key(&Keypair::from_seed(&[1; 32]).public());
        let root = Root::Thing(ThingId::parse(&format!(
            "thing-blake3:{}",
            "ab".repeat(32)
        ))?);
        let plain = Commands::new(
            node,
            vec![began(1, vec![(2, 3)]), began(2, vec![])],
            vec![],
            vec![],
        );
        let plain = plain.ok_or(Malformed::Invalid("a plain statement"))?;
        let part = |command: u8, entries: Vec<(u64, u64)>| Elsewhere {
            command: Group([command; 16]),
            root,
            entries,
        };
        let named = plain
            .clone()
            .with_elsewhere(vec![part(2, vec![(1, 4), (6, 6)])]);
        let named = named.ok_or(Malformed::Invalid("a statement with entries elsewhere"))?;

        // It reads back as it was, and one that names nothing elsewhere has
        // the form that it had before.
        assert_eq!(read(&written(&named))?, named);
        assert_eq!(read(&written(&plain))?, plain);
        assert!(written(&named).starts_with(&written(&plain)));
        assert_eq!(
            plain.clone().with_elsewhere(Vec::new()),
            Some(plain.clone())
        );

        // What is named elsewhere is of a command that begins here, names
        // an entry, and is named once for a root.
        assert_eq!(
            plain.clone().with_elsewhere(vec![part(3, vec![(1, 1)])]),
            None
        );
        assert_eq!(plain.clone().with_elsewhere(vec![part(2, vec![])]), None);
        let twice = vec![part(2, vec![(1, 1)]), part(2, vec![(2, 2)])];
        assert_eq!(plain.clone().with_elsewhere(twice), None);
        assert_eq!(plain.with_elsewhere(vec![part(2, vec![(4, 1)])]), None);
        Ok(())
    }
}
