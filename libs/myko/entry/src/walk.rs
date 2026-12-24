//! What two nodes say to each other when one copies from the other.
//!
//! A node asks for parts of one root. A reply carries deliveries, and says
//! how far the source holds the asked parts whole. None of this is signed.
//! The connection says who sent it.

use std::collections::BTreeSet;

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    content::{Change, Content},
    hash::Digest,
    header::{ChainHead, Sequence},
    id::{ChainId, EntryId, Root},
    level::{CONTROL, Control},
    statement::{Scope, Statement},
    subject::{EntityRef, Subject, TypeName},
};

const ENTRIES: &str = "myko/walk/ask-entries/1";
const NAMED: &str = "myko/walk/ask-named/1";
const MEMBERS: &str = "myko/walk/ask-members/1";
const NOTHING: &str = "myko/walk/nothing/1";
const GIVES: &str = "myko/walk/entries/1";
const ANSWERS: &str = "myko/walk/named/1";
const LISTS: &str = "myko/walk/members/1";
const EXTENT: &str = "myko/walk/extent/1";
const REFS: &str = "myko/walk/refs/1";
const PARTS: &str = "myko/walk/parts/1";

/// A part of what one root holds: what a node copies, and what it may read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    /// Every entry under the root.
    All,
    /// What every reader of the root needs to judge the rest: the foundings,
    /// the receipts, the removals, the accepted lendings and the decisions
    /// of control types. A grant, a delegation and a lending name who they
    /// are for, so they are no part of it.
    Evidence,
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
            Self::Statement(statement) => matches!(
                **statement,
                Statement::Removal(_) | Statement::LendingAccepted(_)
            ),
            Self::Change(change) => {
                matches!(
                    Control::of(change),
                    Ok(Some(Control::Levels(_) | Control::Other(_)))
                )
            }
        }
    }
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
            Self::All | Self::Evidence | Self::Of(Scope::Root) => self.clone(),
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
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let part = match reader.tag("the part")? {
            1 => Self::All,
            2 => Self::Evidence,
            3 => Self::Of(Scope::read(reader)?),
            4 => Self::Under(EntityRef::read(reader)?),
            5 => Self::These(read_refs(reader)?),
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

/// The bytes of several sets of entities, as a node stores them.
#[must_use]
pub fn encode_refs(sets: &[&BTreeSet<EntityRef>]) -> Vec<u8> {
    let mut writer = Writer::new(REFS);
    writer.list(sets, |writer, set| write_refs(writer, set));
    writer.finish()
}

/// Reads what [`encode_refs`] wrote.
///
/// # Errors
///
/// Refuses bytes in any other form.
pub fn decode_refs(bytes: &[u8]) -> Result<Vec<BTreeSet<EntityRef>>, Malformed> {
    let mut reader = Reader::new(bytes, REFS)?;
    let sets = reader.list("the sets", read_refs)?;
    reader.finish()?;
    Ok(sets)
}

/// The hash by which two nodes compare what each finds contained in an
/// entity.
#[must_use]
pub fn members_digest(members: &BTreeSet<EntityRef>) -> Digest {
    Digest::of("myko/walk/members/1", &encode_refs(&[members]))
}

/// How far a node knows a part of a root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extent {
    /// For each chain, the number up to which a source that held the part
    /// whole gave everything of it. A header at or below it is of something
    /// outside the part.
    pub upto: std::collections::BTreeMap<ChainId, Sequence>,
    /// Withheld entries past that number that are known to be outside.
    pub outside: BTreeSet<EntryId>,
    /// Whether a source that held the part whole ever gave all of it.
    pub walked: bool,
}

impl Extent {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(EXTENT);
        let upto: Vec<_> = self.upto.iter().collect();
        let outside: Vec<_> = self.outside.iter().collect();
        writer
            .tag(u8::from(self.walked))
            .list(&upto, |writer, (chain, number)| {
                writer.text(&chain.to_string()).u64(number.get());
            })
            .list(&outside, |writer, id| {
                writer.text(&id.to_string());
            });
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
        let upto = reader.list("the chains", |reader| {
            Ok((read_chain(reader)?, read_number(reader)?))
        })?;
        let outside = reader.list("the entries outside", read_entry)?;
        reader.finish()?;
        Ok(Self {
            upto: upto.into_iter().collect(),
            outside: outside.into_iter().collect(),
            walked,
        })
    }
}

/// One part an asker wants, and how much of it the asker has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub part: Part,
    /// What the asker takes to be contained in the start of a
    /// [`Part::Under`], by [`members_digest`].
    pub members: Option<Digest>,
    /// Whether the asker still lacks the history of some of those members, so
    /// what it has of the part is not of all of them.
    pub joining: bool,
    /// Whether the asker has the part up to its newest entry in every chain
    /// that `upto` does not list. Otherwise it has nothing of those chains.
    pub rest: bool,
    /// The chains the asker has the part of up to a number. `None` is from
    /// the start.
    pub upto: Vec<(ChainId, Option<Sequence>)>,
}

/// What a node asks another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// The entries of `root` the asker lacks.
    Entries {
        root: Root,
        /// The asker does not hold the foundings that say who owns the root.
        bare: bool,
        /// The newest entry the asker has of each chain, one for each branch.
        /// For a chain of which the source knew none, entries further back.
        tips: Vec<(ChainId, EntryId)>,
        parts: Vec<Wanted>,
    },
    /// Entries by id.
    Named {
        root: Root,
        /// The parts, and for a [`Part::Under`] what the asker finds in it.
        parts: Vec<(Part, Option<Digest>)>,
        /// Entries the asker holds as headers, and cannot tell whether they
        /// are of the parts.
        lacks: Vec<EntryId>,
        /// Changes the asker holds and cannot judge. It asks for what each
        /// rests on.
        rests: Vec<EntryId>,
    },
    /// What is contained in `start`, past `after`.
    Members {
        root: Root,
        start: EntityRef,
        after: Option<EntityRef>,
    },
}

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
        /// The asked parts that the source holds whole.
        whole: Vec<Part>,
        /// With this reply the asker has everything of those parts up to
        /// these entries.
        upto: Vec<ChainHead>,
        /// The asked starts in which the source finds other members.
        moved: Vec<EntityRef>,
        /// The source's newest entries of the chains of which it knows no
        /// entry the asker listed.
        heads: Vec<ChainHead>,
        /// Whether there is more to ask for.
        more: bool,
    },
    Named {
        entries: Vec<Vec<u8>>,
        /// The asked parts that `outside` speaks of.
        of: Vec<Part>,
        /// The named entries that are in none of those parts.
        outside: Vec<EntryId>,
        /// How many of the ids were looked at, of those it lacks and then of
        /// those it cannot judge. At least one.
        done: u64,
    },
    Members {
        members: Vec<EntityRef>,
        more: bool,
    },
}

fn read_flag(reader: &mut Reader<'_>, what: &'static str) -> Result<bool, Malformed> {
    match reader.tag(what)? {
        0 => Ok(false),
        1 => Ok(true),
        tag => Err(Malformed::UnknownTag { what, tag }),
    }
}

fn read_chain(reader: &mut Reader<'_>) -> Result<ChainId, Malformed> {
    ChainId::parse(reader.text("a chain")?)
}

fn read_entry(reader: &mut Reader<'_>) -> Result<EntryId, Malformed> {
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

fn write_heads(writer: &mut Writer, heads: &[ChainHead]) {
    writer.list(heads, |writer, head| {
        writer
            .text(&head.chain.to_string())
            .u64(head.number.get())
            .text(&head.entry.to_string());
    });
}

fn read_heads(reader: &mut Reader<'_>) -> Result<Vec<ChainHead>, Malformed> {
    reader.list("the heads", |reader| {
        Ok(ChainHead {
            chain: read_chain(reader)?,
            number: read_number(reader)?,
            entry: read_entry(reader)?,
        })
    })
}

fn write_digest(writer: &mut Writer, digest: Option<&Digest>) {
    match digest {
        Some(digest) => writer.tag(1).text(&digest.to_string()),
        None => writer.tag(0),
    };
}

fn read_digest(reader: &mut Reader<'_>) -> Result<Option<Digest>, Malformed> {
    Ok(if read_flag(reader, "whether members are named")? {
        Some(Digest::parse(reader.text("the members")?)?)
    } else {
        None
    })
}

impl Ask {
    #[must_use]
    pub const fn root(&self) -> &Root {
        match self {
            Self::Entries { root, .. } | Self::Named { root, .. } | Self::Members { root, .. } => {
                root
            }
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Entries {
                root,
                bare,
                tips,
                parts,
            } => {
                let mut writer = Writer::new(ENTRIES);
                writer
                    .text(&root.to_string())
                    .tag(u8::from(*bare))
                    .list(tips, |writer, (chain, entry)| {
                        writer.text(&chain.to_string()).text(&entry.to_string());
                    })
                    .list(parts, |writer, wanted| {
                        wanted.part.write(writer);
                        write_digest(writer, wanted.members.as_ref());
                        writer
                            .tag(u8::from(wanted.joining))
                            .tag(u8::from(wanted.rest))
                            .list(&wanted.upto, |writer, (chain, number)| {
                                writer
                                    .text(&chain.to_string())
                                    .u64(number.map_or(0, Sequence::get));
                            });
                    });
                writer.finish()
            }
            Self::Named {
                root,
                parts,
                lacks,
                rests,
            } => {
                let mut writer = Writer::new(NAMED);
                writer
                    .text(&root.to_string())
                    .list(parts, |writer, (part, members)| {
                        part.write(writer);
                        write_digest(writer, members.as_ref());
                    });
                write_ids(&mut writer, lacks);
                write_ids(&mut writer, rests);
                writer.finish()
            }
            Self::Members { root, start, after } => {
                let mut writer = Writer::new(MEMBERS);
                writer.text(&root.to_string());
                start.write(&mut writer);
                match after {
                    Some(after) => after.write(writer.tag(1)),
                    None => {
                        writer.tag(0);
                    }
                }
                writer.finish()
            }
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
                tips: reader.list("the tips", |reader| {
                    Ok((read_chain(reader)?, read_entry(reader)?))
                })?,
                parts: reader.list("the parts", |reader| {
                    Ok(Wanted {
                        part: Part::read(reader)?,
                        members: read_digest(reader)?,
                        joining: read_flag(reader, "whether members are joining")?,
                        rest: read_flag(reader, "whether the rest is held")?,
                        upto: reader.list("the chains", |reader| {
                            Ok((read_chain(reader)?, Sequence::new(reader.u64("a number")?)))
                        })?,
                    })
                })?,
            },
            NAMED => Self::Named {
                root: root(&mut reader)?,
                parts: reader.list("the parts", |reader| {
                    Ok((Part::read(reader)?, read_digest(reader)?))
                })?,
                lacks: reader.list("the entries it lacks", read_entry)?,
                rests: reader.list("the entries it cannot judge", read_entry)?,
            },
            MEMBERS => Self::Members {
                root: root(&mut reader)?,
                start: EntityRef::read(&mut reader)?.plain(),
                after: if read_flag(&mut reader, "whether it resumes")? {
                    Some(EntityRef::read(&mut reader)?)
                } else {
                    None
                },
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
                whole,
                upto,
                moved,
                heads,
                more,
            } => {
                let mut writer = Writer::new(GIVES);
                deliveries(&mut writer, entries);
                writer.list(whole, |writer, part| part.write(writer));
                write_heads(&mut writer, upto);
                writer.list(moved, |writer, start| start.write(writer));
                write_heads(&mut writer, heads);
                writer.tag(u8::from(*more));
                writer.finish()
            }
            Self::Named {
                entries,
                of,
                outside,
                done,
            } => {
                let mut writer = Writer::new(ANSWERS);
                deliveries(&mut writer, entries);
                writer.list(of, |writer, part| part.write(writer));
                write_ids(&mut writer, outside);
                writer.u64(*done);
                writer.finish()
            }
            Self::Members { members, more } => {
                let mut writer = Writer::new(LISTS);
                writer
                    .list(members, |writer, one| one.write(writer))
                    .tag(u8::from(*more));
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
        let (kind, mut reader) = Reader::any(bytes)?;
        let deliveries = |reader: &mut Reader<'_>| {
            reader.list("the entries", |reader| {
                Ok(reader.bytes("an entry")?.to_vec())
            })
        };
        let reply = match kind {
            NOTHING => Self::Nothing,
            GIVES => Self::Entries {
                entries: deliveries(&mut reader)?,
                whole: reader.list("the parts", Part::read)?,
                upto: read_heads(&mut reader)?,
                moved: reader.list("the starts", EntityRef::read)?,
                heads: read_heads(&mut reader)?,
                more: read_flag(&mut reader, "whether there is more")?,
            },
            ANSWERS => Self::Named {
                entries: deliveries(&mut reader)?,
                of: reader.list("the parts", Part::read)?,
                outside: reader.list("the entries outside", read_entry)?,
                done: reader.u64("how many were looked at")?,
            },
            LISTS => Self::Members {
                members: reader.list("the members", EntityRef::read)?,
                more: read_flag(&mut reader, "whether there is more")?,
            },
            _ => return Err(Malformed::Invalid("a reply of a known kind")),
        };
        reader.finish()?;
        Ok(reply)
    }
}
