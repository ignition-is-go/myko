//! What voters say to each other while they decide one version of a strict
//! record, and what each of them keeps.
//!
//! These are the byte forms and the checks a form carries in itself. Which
//! message a voter answers, and how, is decided in `myko-node`.

use std::sync::Arc;

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    content::{Change, Edit, WallTime},
    hash::Digest,
    id::{NodeId, PrincipalId, Root},
    key::{PublicKey, Signature, Signer},
    mark::Mark,
    reads::{Following, SignedReads, read_ready, write_ready},
    strict::{
        Ballot, Decision, ListVersion, MajorityRefused, NodeList, RecordVersion, Round, Vote,
    },
    subject::{Subject, TypeName},
};

const MEMORY_NAME: &str = "myko/strict-record/1";
const ROUND_NAME: &str = "myko/strict-record-round/1";

/// One strict record: a subject with one line of versions, whatever major a
/// change names its type at.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordId {
    root: Root,
    ty: TypeName,
    subject: Subject,
}

impl RecordId {
    #[must_use]
    pub fn new(root: Root, ty: &TypeName, subject: &Subject) -> Self {
        Self {
            root,
            ty: ty.clone().at_any_major(),
            subject: subject.clone().at_any_major(),
        }
    }

    #[must_use]
    pub const fn root(&self) -> Root {
        self.root
    }

    /// The type. Its major is 0, except for a control type.
    #[must_use]
    pub const fn ty(&self) -> &TypeName {
        &self.ty
    }

    #[must_use]
    pub const fn subject(&self) -> &Subject {
        &self.subject
    }

    /// The name a node stores its [`Memory`] of this record under.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.named(MEMORY_NAME)
    }

    /// # Errors
    ///
    /// Refuses bytes that [`RecordId::to_bytes`] did not give.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Malformed> {
        Self::of_name(bytes, MEMORY_NAME)
    }

    /// The name a node stores its [`OwnRound`] of this record under.
    #[must_use]
    pub fn round_to_bytes(&self) -> Vec<u8> {
        self.named(ROUND_NAME)
    }

    /// # Errors
    ///
    /// Refuses bytes that [`RecordId::round_to_bytes`] did not give.
    pub fn round_from_bytes(bytes: &[u8]) -> Result<Self, Malformed> {
        Self::of_name(bytes, ROUND_NAME)
    }

    fn named(&self, kind: &'static str) -> Vec<u8> {
        let mut writer = Writer::new(kind);
        self.write(&mut writer);
        writer.finish()
    }

    fn of_name(bytes: &[u8], kind: &'static str) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, kind)?;
        let id = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(id)
    }

    fn write(&self, writer: &mut Writer) {
        writer.text(&self.root.to_string());
        self.ty.write(writer);
        self.subject.write(writer);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let read = Self {
            root: Root::parse(reader.text("the record's root")?)?,
            ty: TypeName::read(reader)?,
            subject: Subject::read(reader)?,
        };
        if Self::new(read.root, &read.ty, &read.subject) == read {
            Ok(read)
        } else {
            Err(Malformed::Invalid("a record is named at no major"))
        }
    }
}

/// A change put to the vote: what an entry that carries the decision says,
/// without who carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Motion {
    pub ty: TypeName,
    pub subject: Subject,
    pub edit: Edit,
    /// For a change of a level, what a majority of the voters said they read,
    /// by voter. Empty for any other. The hash leaves it out, as it does the
    /// votes.
    pub ready: Vec<SignedReads>,
}

impl Motion {
    #[must_use]
    pub fn of(change: &Change) -> Self {
        Self {
            ty: change.ty.clone(),
            subject: change.subject.clone(),
            edit: change.edit.clone(),
            ready: change.authority.ready().to_vec(),
        }
    }

    /// The hash a vote for this motion covers.
    #[must_use]
    pub fn hash(&self) -> Digest {
        self.edit.hash(&self.ty, &self.subject)
    }

    #[must_use]
    pub fn record(&self, root: Root) -> RecordId {
        RecordId::new(root, &self.ty, &self.subject)
    }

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
        self.ty.write(writer);
        self.subject.write(writer);
        self.edit.write(writer);
        write_ready(writer, &self.ready);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            ty: TypeName::read(reader)?,
            subject: Subject::read(reader)?,
            edit: Edit::read(reader)?,
            ready: read_ready(reader)?,
        })
    }
}

/// A finished record: a decided motion with the votes that decided it. A node
/// that holds the voter list it names checks it alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub motion: Motion,
    pub decision: Decision,
}

impl Finished {
    #[must_use]
    pub const fn version(&self) -> RecordVersion {
        self.decision.record
    }

    /// # Errors
    ///
    /// Refuses votes cast under another list than `list`, whose voters are
    /// `nodes`, and votes that are not a majority of them for this motion in
    /// this one round. Refuses a level that a majority did not say it reads.
    pub fn verify(
        &self,
        owner: PrincipalId,
        root: Root,
        nodes: &NodeList,
        list: ListVersion,
    ) -> Result<(), MajorityRefused> {
        let Decision { record, round, .. } = &self.decision;
        if self.decision.list != list {
            return Err(MajorityRefused::OtherList(self.decision.list));
        }
        let ballot = self.motion.ballot(owner, root, *record, list);
        nodes.verify_majority(&ballot, round, self.decision.votes())?;
        self.motion
            .verify_ready(&Following::below(owner, root, *record), nodes)
    }

    fn write(&self, writer: &mut Writer) {
        self.motion.write(writer);
        self.decision.write(writer);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            motion: Motion::read(reader)?,
            decision: Decision::read(reader)?,
        })
    }
}

/// One proposer's round on one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub owner: PrincipalId,
    pub record: RecordId,
    pub list: ListVersion,
    pub round: Round,
}

impl Term {
    /// What every promise for this term starts with.
    fn promise_text(&self) -> Writer {
        let mut writer = Writer::new("myko/promise/2");
        self.write(&mut writer);
        writer
    }

    /// The promise of `voter` to sign nothing for this record in a lower
    /// round, beside the latest vote it cast.
    #[must_use]
    pub fn promise(
        &self,
        voter: NodeId,
        latest: Option<LatestVote>,
        mark: Mark,
        signer: &impl Signer,
    ) -> Promise {
        let mut text = self.promise_text();
        Promise::write_signed(&mut text, voter, latest.as_ref(), &mark);
        Promise {
            voter,
            latest,
            mark,
            signature: signer.sign(text.written()),
        }
    }

    /// Whether `promise` was signed with `key` for this term.
    #[must_use]
    pub fn is_promised(&self, promise: &Promise, key: &PublicKey) -> bool {
        let mut text = self.promise_text();
        Promise::write_signed(
            &mut text,
            promise.voter,
            promise.latest.as_ref(),
            &promise.mark,
        );
        key.verify(text.written(), &promise.signature).is_ok()
    }

    /// Checks that a majority of the voters of `nodes` promised this term.
    ///
    /// # Errors
    ///
    /// As [`NodeList::verify_majority`].
    pub fn verify_promises(
        &self,
        nodes: &NodeList,
        promises: &[Promise],
    ) -> Result<(), MajorityRefused> {
        // NOTE(ts): the text holds the record's name, which may be as long as
        // the message. It is written once, and not for each promise.
        let mut text = self.promise_text();
        let term = text.len();
        nodes.tally(
            promises,
            |promise| promise.voter,
            |promise, key| {
                text.truncate(term);
                Promise::write_signed(
                    &mut text,
                    promise.voter,
                    promise.latest.as_ref(),
                    &promise.mark,
                );
                key.verify(text.written(), &promise.signature).is_ok()
            },
        )
    }

    fn write(&self, writer: &mut Writer) {
        writer.text(&self.owner.to_string());
        self.record.write(writer);
        writer.u64(self.list.get());
        self.round.write(writer);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            owner: PrincipalId::parse(reader.text("the owner")?)?,
            record: RecordId::read(reader)?,
            list: ListVersion::read(reader)?,
            round: Round::read(reader)?,
        })
    }
}

/// The latest vote a voter cast on one record. A later version is a later
/// vote, then a later list, then a higher round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LatestVote {
    pub record: RecordVersion,
    pub list: ListVersion,
    pub round: Round,
    pub change: Digest,
}

impl LatestVote {
    fn write(&self, writer: &mut Writer) {
        writer.u64(self.record.0).u64(self.list.get());
        self.round.write(writer);
        writer.text(&self.change.to_string());
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            record: RecordVersion(reader.u64("a record version")?),
            list: ListVersion::read(reader)?,
            round: Round::read(reader)?,
            change: Digest::parse(reader.text("a change hash")?)?,
        })
    }
}

/// A voter's signature over a [`Term`] and its latest vote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Promise {
    pub voter: NodeId,
    pub latest: Option<LatestVote>,
    pub mark: Mark,
    pub signature: Signature,
}

impl Promise {
    /// What a promise signs after its term.
    fn write_signed(text: &mut Writer, voter: NodeId, latest: Option<&LatestVote>, mark: &Mark) {
        write_option(text, latest, LatestVote::write);
        text.text(&voter.to_string());
        mark.write(text);
    }

    fn write(&self, writer: &mut Writer) {
        writer.text(&self.voter.to_string());
        write_option(writer, self.latest.as_ref(), LatestVote::write);
        self.mark.write(writer);
        writer.text(&self.signature.to_string());
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            voter: NodeId::parse(reader.text("a voter")?)?,
            latest: read_option(reader, "a latest vote", LatestVote::read)?,
            mark: Mark::read(reader)?,
            signature: Signature::parse(reader.text("a promise")?)?,
        })
    }
}

/// A promise with what the voter keeps beside its latest vote, since a hash
/// alone cannot be proposed again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promised {
    pub promise: Promise,
    /// The motion of the latest vote.
    pub motion: Option<Motion>,
    /// The newest version the voter knows to be finished.
    pub finished: Option<Finished>,
}

/// The proposer's own vote for one version, with all a voter needs to check
/// that it may be proposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub term: Term,
    pub record: RecordVersion,
    pub motion: Motion,
    /// The version below. `None` for version 1.
    pub below: Option<Finished>,
    pub promises: Vec<Promise>,
    pub vote: Vote,
}

/// Why a voter did not do what a proposer asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declined {
    /// Its own round for this record is this one, or none yet under this
    /// list. It signs nothing below it, and promises only a round above it
    /// whose number is at most one more.
    At(Option<Round>),
    /// The version asked about is finished. This is the newest one.
    Finished(Box<Finished>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Asks for a promise.
    Prepare {
        term: Term,
    },
    Promised {
        term: Term,
        promised: Box<Promised>,
    },
    Propose(Box<Proposal>),
    Voted {
        term: Term,
        vote: Vote,
    },
    Declined {
        term: Term,
        why: Declined,
    },
    /// Asks which major of these packages the voter's build reads. The
    /// proposer wants to change their level.
    AskReads {
        term: Term,
        packages: Vec<Arc<str>>,
        /// The version that the change follows. `None` for the first change.
        /// A voter may not know yet that it is finished, and says nothing of
        /// a change that follows an open one.
        below: Option<Box<Finished>>,
    },
    /// What the voter's build reads of the packages asked about, but for
    /// those it does not know. `None` when it knows none.
    Reads {
        term: Term,
        stated: Option<SignedReads>,
    },
}

impl Message {
    #[must_use]
    pub const fn term(&self) -> &Term {
        match self {
            Self::Prepare { term }
            | Self::Promised { term, .. }
            | Self::Voted { term, .. }
            | Self::Declined { term, .. }
            | Self::AskReads { term, .. }
            | Self::Reads { term, .. } => term,
            Self::Propose(proposal) => &proposal.term,
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/strict-message/4");
        match self {
            Self::Prepare { term } => term.write(writer.tag(1)),
            Self::Promised { term, promised } => {
                term.write(writer.tag(2));
                promised.promise.write(&mut writer);
                write_option(&mut writer, promised.motion.as_ref(), Motion::write);
                write_option(&mut writer, promised.finished.as_ref(), Finished::write);
            }
            Self::Propose(proposal) => {
                proposal.term.write(writer.tag(3));
                writer.u64(proposal.record.0);
                proposal.motion.write(&mut writer);
                write_option(&mut writer, proposal.below.as_ref(), Finished::write);
                writer.list(&proposal.promises, |writer, promise| promise.write(writer));
                proposal.vote.write(&mut writer);
            }
            Self::Voted { term, vote } => {
                term.write(writer.tag(4));
                vote.write(&mut writer);
            }
            Self::Declined { term, why } => {
                term.write(writer.tag(5));
                match why {
                    Declined::At(round) => {
                        write_option(writer.tag(1), round.as_ref(), Round::write);
                    }
                    Declined::Finished(finished) => finished.write(writer.tag(2)),
                }
            }
            Self::AskReads {
                term,
                packages,
                below,
            } => {
                term.write(writer.tag(6));
                writer.list(packages, |writer, package| {
                    writer.text(package);
                });
                write_option(&mut writer, below.as_deref(), Finished::write);
            }
            Self::Reads { term, stated } => {
                term.write(writer.tag(7));
                write_option(&mut writer, stated.as_ref(), SignedReads::write);
            }
        }
        writer.finish()
    }

    /// # Errors
    ///
    /// Refuses bytes that are not in the one form of a message.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, "myko/strict-message/4")?;
        let tag = reader.tag("the message")?;
        let term = Term::read(&mut reader)?;
        let message = match tag {
            1 => Self::Prepare { term },
            2 => Self::Promised {
                term,
                promised: Box::new(Promised {
                    promise: Promise::read(&mut reader)?,
                    motion: read_option(&mut reader, "a motion", Motion::read)?,
                    finished: read_option(&mut reader, "a finished version", Finished::read)?,
                }),
            },
            3 => Self::Propose(Box::new(Proposal {
                term,
                record: RecordVersion(reader.u64("the record version")?),
                motion: Motion::read(&mut reader)?,
                below: read_option(&mut reader, "the version below", Finished::read)?,
                promises: reader.list("the promises", Promise::read)?,
                vote: Vote::read(&mut reader)?,
            })),
            4 => Self::Voted {
                term,
                vote: Vote::read(&mut reader)?,
            },
            5 => Self::Declined {
                term,
                why: match reader.tag("why it was declined")? {
                    1 => Declined::At(read_option(&mut reader, "its own round", Round::read)?),
                    2 => Declined::Finished(Box::new(Finished::read(&mut reader)?)),
                    tag => {
                        return Err(Malformed::UnknownTag {
                            what: "reason",
                            tag,
                        });
                    }
                },
            },
            6 => {
                let packages = reader.list("the packages", |reader| {
                    Ok(Arc::from(reader.text("a package")?))
                })?;
                strictly_ascending(&packages, Arc::clone, "packages are ordered")?;
                Self::AskReads {
                    term,
                    packages,
                    below: read_option(&mut reader, "the version below", Finished::read)?
                        .map(Box::new),
                }
            }
            7 => Self::Reads {
                term,
                stated: read_option(&mut reader, "what it reads", SignedReads::read)?,
            },
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "message",
                    tag,
                });
            }
        };
        reader.finish()?;
        Ok(message)
    }
}

/// What a voter keeps on disk of one record, written before it answers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Memory {
    /// Its own round: the highest it promised or signed in, under this version
    /// of the node list. Round numbers start again under the next one. A later
    /// one may stand beside this memory in an [`OwnRound`].
    pub promised: Option<OwnRound>,
    /// Its latest vote, which is the one of the highest round, with its
    /// motion, and when the node first voted for that version, by its own
    /// clock. The time is for an operator.
    pub latest: Option<(LatestVote, Motion, WallTime)>,
    /// The newest version it learned from a message to be finished. The node
    /// may hold a newer one as an entry.
    pub finished: Option<Finished>,
}

impl Memory {
    /// The bytes a journal stores. They end in their own hash, since a
    /// damaged round would let a voter contradict itself.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/strict-memory/3");
        write_option(&mut writer, self.promised.as_ref(), |own, writer| {
            writer.u64(own.list.get());
            own.round.write(writer);
        });
        write_option(
            &mut writer,
            self.latest.as_ref(),
            |(vote, motion, since), writer| {
                vote.write(writer);
                motion.write(writer);
                writer.u64(since.0);
            },
        );
        write_option(&mut writer, self.finished.as_ref(), Finished::write);
        seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(unseal(bytes)?, "myko/strict-memory/3")?;
        let memory = Self {
            promised: read_option(&mut reader, "a promised round", |reader| {
                Ok(OwnRound {
                    list: ListVersion::read(reader)?,
                    round: Round::read(reader)?,
                })
            })?,
            latest: read_option(&mut reader, "a latest vote", |reader| {
                Ok((
                    LatestVote::read(reader)?,
                    Motion::read(reader)?,
                    WallTime(reader.u64("since when")?),
                ))
            })?,
            finished: read_option(&mut reader, "a finished version", Finished::read)?,
        };
        reader.finish()?;
        Ok(memory)
    }
}

/// A voter's own round of one record, kept apart from its [`Memory`].
///
/// A voter is asked for a promise far more often than for a vote, and a
/// promise moves nothing else. So it writes these few bytes, and not the
/// change it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OwnRound {
    pub list: ListVersion,
    pub round: Round,
}

impl OwnRound {
    /// The bytes a journal stores, which end in their own hash.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/strict-own-round/1");
        writer.u64(self.list.get());
        self.round.write(&mut writer);
        seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(unseal(bytes)?, "myko/strict-own-round/1")?;
        let own = Self {
            list: ListVersion::read(&mut reader)?,
            round: Round::read(&mut reader)?,
        };
        reader.finish()?;
        Ok(own)
    }
}

/// `kept` with its own hash behind it.
pub fn seal(kept: &[u8]) -> Vec<u8> {
    let mut sealed = Writer::new("myko/strict-memory-sealed/1");
    sealed.bytes(kept).text(&memory_hash(kept).to_string());
    sealed.finish()
}

pub fn unseal(bytes: &[u8]) -> Result<&[u8], Malformed> {
    let mut sealed = Reader::new(bytes, "myko/strict-memory-sealed/1")?;
    let kept = sealed.bytes("what a voter kept")?;
    if Digest::parse(sealed.text("its hash")?)? != memory_hash(kept) {
        return Err(Malformed::Invalid("what a voter kept matches its hash"));
    }
    sealed.finish()?;
    Ok(kept)
}

fn memory_hash(kept: &[u8]) -> Digest {
    Digest::of("myko/strict-memory-hash/1", kept)
}

fn write_option<T>(writer: &mut Writer, value: Option<&T>, write: impl FnOnce(&T, &mut Writer)) {
    match value {
        Some(value) => write(value, writer.tag(1)),
        None => {
            writer.tag(0);
        }
    }
}

fn read_option<'a, T>(
    reader: &mut Reader<'a>,
    what: &'static str,
    read: impl FnOnce(&mut Reader<'a>) -> Result<T, Malformed>,
) -> Result<Option<T>, Malformed> {
    match reader.tag(what)? {
        0 => Ok(None),
        1 => read(reader).map(Some),
        tag => Err(Malformed::UnknownTag { what, tag }),
    }
}
