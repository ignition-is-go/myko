//! The content of an entry: what a holder may be refused.
//!
//! Content is kept as the bytes its writer hashed, with the random salt that
//! went into the hash. A node can store and pass on content of a kind it does
//! not read.

use std::{collections::BTreeSet, sync::Arc};

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    hash::Digest,
    header::{ChainHead, ContentHash, Sequence},
    id::{ChainId, EntryId, NodeId, PrincipalId, Root},
    key::PublicKey,
    statement::Statement,
    strict::{Ballot, Decision, ListChange, ListVersion, NodeList, RecordVersion},
    subject::{Payload, Subject, TypeName},
};

const FOUND_PRINCIPAL: &str = "myko/found-principal/1";
const FOUND_THING: &str = "myko/found-thing/1";
const CHANGE: &str = "myko/change/1";
const RECEIPT: &str = "myko/receipt/1";
const CHANGE_NODES: &str = "myko/change-nodes/1";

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// A kind this build does not read. The entry is still stored and passed
    /// on as written.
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
    /// Refuses content of a known kind that is not in that kind's one form.
    pub fn open(&self) -> Result<Opened, Malformed> {
        let (kind, mut reader) = Reader::any(&self.bytes)?;
        let content = match kind {
            FOUND_PRINCIPAL => Content::FoundPrincipal(FoundPrincipal::read(&mut reader)?),
            FOUND_THING => Content::FoundThing(FoundThing {
                owner: PrincipalId::parse(reader.text("the owner")?)?,
                ty: TypeName::read(&mut reader)?,
            }),
            CHANGE => Content::Change(Box::new(Change::read(&mut reader)?)),
            RECEIPT => Content::Receipt(Receipt::read(&mut reader)?),
            CHANGE_NODES => Content::ChangeNodes(ListChange::read(&mut reader)?),
            other => match Statement::read(other, &mut reader)? {
                Some(statement) => Content::Statement(statement),
                None => return Ok(Opened::UnknownKind(other.to_owned())),
            },
        };
        reader.finish()?;
        Ok(Opened::Content(content))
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
    Statement(Statement),
}

impl Content {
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

/// The evidence a writer names for acting for a principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActsBy {
    /// The writer is on the owner's node list at this version.
    Designation(ListVersion),
    /// The statement entry the writer relied on.
    Statement(EntryId),
}

/// The entries a writer had seen for what it changes. A change that names
/// another replaces it. Two changes that do not name each other are
/// concurrent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Seen(Vec<EntryId>);

impl Seen {
    #[must_use]
    pub fn new(mut entries: Vec<EntryId>) -> Self {
        entries.sort();
        entries.dedup();
        Self(entries)
    }

    #[must_use]
    pub fn entries(&self) -> &[EntryId] {
        &self.0
    }

    fn write(&self, writer: &mut Writer) {
        writer.list(&self.0, |writer, entry| {
            writer.text(&entry.to_string());
        });
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let entries = reader.list("the entries seen", |reader| {
            EntryId::parse(reader.text("an entry seen")?)
        })?;
        strictly_ascending(&entries, |entry| *entry, "entries seen are ordered by id")?;
        Ok(Self(entries))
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
    fn write(&self, writer: &mut Writer) {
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

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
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
        let mut writer = Writer::new("myko/edit/1");
        self.write(&mut writer);
        Ballot {
            owner,
            root,
            ty: ty.clone(),
            subject: subject.clone(),
            record,
            list,
            change: Digest::of("myko/edit-hash/1", &writer.finish()),
        }
    }
}

/// Whether a change needed agreement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authority {
    Relaxed,
    Strict(Decision),
}

/// A person's proof, made for one change, as the provider issued it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshProof(pub Arc<[u8]>);

/// One change to one entity or edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub writer: NodeId,
    pub made_for: PrincipalId,
    pub by: ActsBy,
    pub group: Group,
    pub ty: TypeName,
    pub subject: Subject,
    pub edit: Edit,
    pub authority: Authority,
    pub fresh_proof: Option<FreshProof>,
    pub time: WallTime,
}

impl Change {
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
        };
        writer.bytes(&self.group.0);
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
                tag => {
                    return Err(Malformed::UnknownTag {
                        what: "acting evidence",
                        tag,
                    });
                }
            },
            group: reader
                .bytes("the group")?
                .try_into()
                .map(Group)
                .map_err(|_| Malformed::Invalid("a group is 16 bytes"))?,
            ty: TypeName::read(reader)?,
            subject: Subject::read(reader)?,
            edit: Edit::read(reader)?,
            authority: match reader.tag("the authority")? {
                0 => Authority::Relaxed,
                1 => Authority::Strict(Decision::read(reader)?),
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub owner: PrincipalId,
    pub list: ListVersion,
    pub signer: NodeId,
    heads: Vec<ChainHead>,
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
            time,
        })
    }

    #[must_use]
    pub fn heads(&self) -> &[ChainHead] {
        &self.heads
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
        Ok(Self {
            owner,
            list,
            signer,
            heads,
            time: WallTime(reader.u64("the time")?),
        })
    }
}
