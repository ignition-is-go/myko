//! What voters say to each other while they decide the next place of an
//! owner's sequence, and what each of them keeps.
//!
//! These are the byte forms and the checks a form carries in itself. Which
//! message a voter answers, and how, is decided in `myko-node`.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use crate::{
    bytes::{Malformed, Reader, Writer, read_option, strictly_ascending, write_option},
    content::{Change, Edit, WallTime},
    decision::{Decision, Finished, StepDown},
    entry::{Delivery, Unverified},
    hash::Digest,
    header::ChainHead,
    id::{DecisionId, NodeId, PrincipalId, Root},
    key::{PublicKey, Signature, Signer},
    list_change::{Acceptance, ReceiptStatement, StatedReceipts},
    mark::{Mark, Marked},
    reads::{SignedReads, read_ready, write_ready},
    strict::{Admission, Ballot, MajorityRefused, NodeList, Round, Vote},
    subject::{Subject, TypeName},
};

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

    /// The bytes that name this record in a decision.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/strict-record/1");
        self.write(&mut writer);
        writer.finish()
    }

    fn write(&self, writer: &mut Writer) {
        writer.text(&self.root.to_string());
        self.ty.write(writer);
        self.subject.write(writer);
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
    /// by voter. Empty for any other.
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

    /// The hash of what this changes and how, without what the voters read.
    #[must_use]
    pub fn hash(&self) -> Digest {
        self.edit.hash(&self.ty, &self.subject)
    }

    #[must_use]
    pub fn record(&self, root: Root) -> RecordId {
        RecordId::new(root, &self.ty, &self.subject)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        self.ty.write(writer);
        self.subject.write(writer);
        self.edit.write(writer);
        write_ready(writer, &self.ready);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            ty: TypeName::read(reader)?,
            subject: Subject::read(reader)?,
            edit: Edit::read(reader)?,
            ready: read_ready(reader)?,
        })
    }
}

/// One proposer's round under one list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Term {
    pub owner: PrincipalId,
    pub list: DecisionId,
    pub round: Round,
}

impl Term {
    /// What every promise for this term starts with.
    fn promise_text(&self) -> Writer {
        let mut writer = Writer::new("myko/promise/3");
        self.write(&mut writer);
        writer
    }

    /// The promise of `voter` to sign nothing under this list in a lower
    /// round, beside its newest finished decision and its kept vote.
    #[must_use]
    pub fn promise(
        &self,
        voter: NodeId,
        finished: DecisionId,
        kept: Option<Kept>,
        mark: Mark,
        signer: &impl Signer,
    ) -> Promise {
        let mark = Marked::from(mark);
        let mut text = self.promise_text();
        Promise::write_signed(&mut text, voter, finished, kept.as_ref());
        mark.write_signed(&mut text);
        Promise {
            voter,
            finished,
            kept,
            mark,
            signature: signer.sign(text.written()),
        }
    }

    fn is_promised_in(text: &mut Writer, promise: &Promise, key: &PublicKey) -> bool {
        Promise::write_signed(text, promise.voter, promise.finished, promise.kept.as_ref());
        promise.mark.write_signed(text);
        key.verify(text.written(), &promise.signature).is_ok()
    }

    /// Whether `promise` was signed with `key` for this term.
    #[must_use]
    pub fn is_promised(&self, promise: &Promise, key: &PublicKey) -> bool {
        Self::is_promised_in(&mut self.promise_text(), promise, key)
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
        let mut text = self.promise_text();
        let term = text.len();
        nodes.tally(
            promises,
            |promise| promise.voter,
            |promise, key| {
                text.truncate(term);
                Self::is_promised_in(&mut text, promise, key)
            },
        )
    }

    /// What a vote for `decision` in this round signs.
    #[must_use]
    pub const fn ballot(&self, decision: DecisionId) -> Ballot {
        Ballot {
            owner: self.owner,
            list: self.list,
            round: self.round,
            decision,
        }
    }

    fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.owner.to_string())
            .text(&self.list.to_string());
        self.round.write(writer);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            owner: PrincipalId::parse(reader.text("the owner")?)?,
            list: DecisionId::parse(reader.text("the list")?)?,
            round: Round::read(reader)?,
        })
    }
}

/// The vote that a promise shows: the last one, for a place that the voter
/// does not hold finished. The higher round is the higher vote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Kept {
    pub round: Round,
    pub decision: DecisionId,
}

impl Kept {
    fn write(&self, writer: &mut Writer) {
        self.round.write(writer);
        writer.text(&self.decision.to_string());
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            round: Round::read(reader)?,
            decision: DecisionId::parse(reader.text("a decision")?)?,
        })
    }
}

/// A voter's signature over a [`Term`], its newest finished decision and its
/// kept vote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Promise {
    pub voter: NodeId,
    pub finished: DecisionId,
    pub kept: Option<Kept>,
    pub mark: Marked,
    pub signature: Signature,
}

impl Promise {
    /// What a promise signs after its term and before its mark.
    fn write_signed(text: &mut Writer, voter: NodeId, finished: DecisionId, kept: Option<&Kept>) {
        text.text(&finished.to_string());
        write_option(text, kept, Kept::write);
        text.text(&voter.to_string());
    }

    fn write(&self, writer: &mut Writer) {
        Self::write_signed(writer, self.voter, self.finished, self.kept.as_ref());
        self.mark.write(writer);
        writer.text(&self.signature.to_string());
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            finished: DecisionId::parse(reader.text("the newest finished decision")?)?,
            kept: read_option(reader, "a kept vote", Kept::read)?,
            voter: NodeId::parse(reader.text("a voter")?)?,
            mark: Marked::read(reader)?,
            signature: Signature::parse(reader.text("a promise")?)?,
        })
    }
}

/// The proposer's own vote for one decision, with the promises that let it
/// propose that one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub term: Term,
    pub decision: Decision,
    pub promises: Vec<Promise>,
    pub vote: Vote,
}

/// What a proposer asks the voters for, beside their promises and votes. All
/// of it is for the place right above one decision.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Wants {
    /// The voter's receipts. It signs none from then until that place is
    /// finished. The roots are those that the voter must speak of, also when
    /// it signed no receipt there.
    pub receipts: Option<BTreeSet<Root>>,
    /// The packages, by root, whose level is to rise.
    pub reads: BTreeMap<Root, Vec<Arc<str>>>,
    /// The new list that the voter is asked to accept its place on.
    pub accepts: Option<NodeList>,
}

impl Wants {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn write(&self, writer: &mut Writer) {
        write_option(writer, self.receipts.as_ref(), |roots, writer| {
            let roots: Vec<_> = roots.iter().collect();
            writer.list(&roots, |writer, root| {
                writer.text(&root.to_string());
            });
        });
        let reads: Vec<_> = self.reads.iter().collect();
        writer.list(&reads, |writer, (root, packages)| {
            writer
                .text(&root.to_string())
                .list(packages, |writer, package| {
                    writer.text(package);
                });
        });
        write_option(writer, self.accepts.as_ref(), NodeList::write);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let root = |reader: &mut Reader<'_>| Root::parse(reader.text("a root")?);
        let receipts = read_option(reader, "the receipts wanted", |reader| {
            let roots = reader.list("the roots", root)?;
            strictly_ascending(&roots, |root| *root, "roots are ordered")?;
            Ok(roots.into_iter().collect())
        })?;
        let reads = reader.list("the levels", |reader| {
            let root = root(reader)?;
            let packages: Vec<Arc<str>> = reader.list("the packages", |reader| {
                Ok(Arc::from(reader.text("a package")?))
            })?;
            strictly_ascending(&packages, Arc::clone, "packages are ordered")?;
            Ok((root, packages))
        })?;
        strictly_ascending(&reads, |(root, _)| *root, "levels are ordered by root")?;
        Ok(Self {
            receipts,
            reads: reads.into_iter().collect(),
            accepts: read_option(reader, "the new list", NodeList::read)?,
        })
    }
}

/// What a voter states for one place. It leaves out what it cannot say.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Said {
    pub receipts: Option<(ReceiptStatement, Vec<StatedReceipts>)>,
    pub reads: Vec<(Root, SignedReads)>,
    pub acceptance: Option<Acceptance>,
}

impl Said {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn write(&self, writer: &mut Writer) {
        write_option(
            writer,
            self.receipts.as_ref(),
            |(statement, parts), writer| {
                statement.write(writer);
                writer.list(parts, |writer, part| part.write(writer));
            },
        );
        writer.list(&self.reads, |writer, (root, stated)| {
            writer.text(&root.to_string());
            stated.write(writer);
        });
        write_option(writer, self.acceptance.as_ref(), Acceptance::write);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            receipts: read_option(reader, "the receipts stated", |reader| {
                Ok((
                    ReceiptStatement::read(reader)?,
                    reader.list("the parts", StatedReceipts::read)?,
                ))
            })?,
            reads: reader.list("what it reads", |reader| {
                Ok((
                    Root::parse(reader.text("a root")?)?,
                    SignedReads::read(reader)?,
                ))
            })?,
            acceptance: read_option(reader, "an acceptance", Acceptance::read)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Asks for a promise. `finished` is the newest decision that the proposer
    /// holds.
    Prepare {
        term: Term,
        finished: DecisionId,
    },
    /// A promise, with the decision of the vote that it shows.
    Promised {
        term: Term,
        promise: Promise,
        kept: Option<Box<Decision>>,
    },
    Propose(Box<Proposal>),
    /// A vote for the proposal of this term.
    Voted {
        term: Term,
        decision: DecisionId,
        vote: Vote,
    },
    /// The voter signs nothing below its own round under this list, which is
    /// this one, and promises only a round above it whose number is at most
    /// one more.
    Outranked {
        term: Term,
        own: Option<Round>,
    },
    /// Finished decisions that the receiver lacks, each above the one before.
    /// `more` says that the sender holds others above these, which the receiver
    /// may ask for once it holds these.
    Decisions {
        owner: PrincipalId,
        above: Vec<Finished>,
        more: bool,
    },
    /// Asks for every decision above this one, the newest that the sender
    /// holds. `admission` is the one that the sender has now.
    Behind {
        owner: PrincipalId,
        finished: DecisionId,
        admission: Admission,
    },
    /// Asks for statements for the place right above `finished`.
    Ask {
        owner: PrincipalId,
        finished: DecisionId,
        wants: Wants,
    },
    /// `admission` is the one that the sender has now, also when it says
    /// nothing else.
    Stated {
        owner: PrincipalId,
        finished: DecisionId,
        admission: Admission,
        said: Said,
    },
    /// Asks for the entries up to one that a removal of a key names. Whoever
    /// voted for the removal holds them. `after` is the last that the sender
    /// holds, as far as it can tell.
    Lacks {
        owner: PrincipalId,
        head: ChainHead,
        after: Option<ChainHead>,
    },
    /// Entries that lead to `head`, each after the one that it links to. They
    /// are taken as any others are.
    Entries {
        owner: PrincipalId,
        head: ChainHead,
        entries: Vec<Delivery>,
    },
    /// Asks which decisions `from` leads down to, as far as `to`.
    Leads {
        owner: PrincipalId,
        from: DecisionId,
        to: DecisionId,
    },
    /// The way down from the decision `from`, one step for each decision on it.
    Way {
        owner: PrincipalId,
        from: DecisionId,
        steps: Vec<StepDown>,
    },
}

const MESSAGE: &str = "myko/strict-message/6";

impl Message {
    /// The owner whose sequence this is about.
    #[must_use]
    pub const fn owner(&self) -> PrincipalId {
        match self {
            Self::Prepare { term, .. }
            | Self::Promised { term, .. }
            | Self::Voted { term, .. }
            | Self::Outranked { term, .. } => term.owner,
            Self::Propose(proposal) => proposal.term.owner,
            Self::Decisions { owner, .. }
            | Self::Behind { owner, .. }
            | Self::Ask { owner, .. }
            | Self::Stated { owner, .. }
            | Self::Lacks { owner, .. }
            | Self::Entries { owner, .. }
            | Self::Leads { owner, .. }
            | Self::Way { owner, .. } => *owner,
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(MESSAGE);
        let named = |writer: &mut Writer, owner: &PrincipalId, finished: &DecisionId| {
            writer.text(&owner.to_string()).text(&finished.to_string());
        };
        match self {
            Self::Prepare { term, finished } => {
                term.write(writer.tag(1));
                writer.text(&finished.to_string());
            }
            Self::Promised {
                term,
                promise,
                kept,
            } => {
                term.write(writer.tag(2));
                promise.write(&mut writer);
                write_option(&mut writer, kept.as_deref(), Decision::write);
            }
            Self::Propose(proposal) => {
                proposal.term.write(writer.tag(3));
                proposal.decision.write(&mut writer);
                writer.list(&proposal.promises, |writer, promise| promise.write(writer));
                proposal.vote.write(&mut writer);
            }
            Self::Voted {
                term,
                decision,
                vote,
            } => {
                term.write(writer.tag(4));
                writer.text(&decision.to_string());
                vote.write(&mut writer);
            }
            Self::Outranked { term, own } => {
                term.write(writer.tag(5));
                write_option(&mut writer, own.as_ref(), Round::write);
            }
            Self::Decisions { owner, above, more } => {
                writer
                    .tag(6)
                    .text(&owner.to_string())
                    .list(above, |writer, finished| finished.write(writer))
                    .tag(u8::from(*more));
            }
            Self::Behind {
                owner,
                finished,
                admission,
            } => {
                named(writer.tag(7), owner, finished);
                admission.write(&mut writer);
            }
            Self::Ask {
                owner,
                finished,
                wants,
            } => {
                named(writer.tag(8), owner, finished);
                wants.write(&mut writer);
            }
            Self::Stated {
                owner,
                finished,
                admission,
                said,
            } => {
                named(writer.tag(9), owner, finished);
                admission.write(&mut writer);
                said.write(&mut writer);
            }
            Self::Lacks { owner, head, after } => {
                writer.tag(10).text(&owner.to_string());
                head.write(&mut writer);
                write_option(&mut writer, after.as_ref(), ChainHead::write);
            }
            Self::Entries {
                owner,
                head,
                entries,
            } => {
                writer.tag(11).text(&owner.to_string());
                head.write(&mut writer);
                writer.list(entries, |writer, entry| {
                    writer.bytes(&entry.encode());
                });
            }
            Self::Leads { owner, from, to } => {
                named(writer.tag(12), owner, from);
                writer.text(&to.to_string());
            }
            Self::Way { owner, from, steps } => {
                named(writer.tag(13), owner, from);
                writer.list(steps, |writer, step| step.write(writer));
            }
        }
        writer.finish()
    }

    /// # Errors
    ///
    /// Refuses bytes that are not in the one form of a message.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut opened = Reader::new(bytes, MESSAGE)?;
        let reader = &mut opened;
        let owner = |reader: &mut Reader<'_>| PrincipalId::parse(reader.text("the owner")?);
        let decision = |reader: &mut Reader<'_>| DecisionId::parse(reader.text("a decision")?);
        let message = match reader.tag("the message")? {
            1 => Self::Prepare {
                term: Term::read(reader)?,
                finished: decision(reader)?,
            },
            2 => Self::Promised {
                term: Term::read(reader)?,
                promise: Promise::read(reader)?,
                kept: read_option(reader, "a kept decision", Decision::read)?.map(Box::new),
            },
            3 => Self::Propose(Box::new(Proposal {
                term: Term::read(reader)?,
                decision: Decision::read(reader)?,
                promises: reader.list("the promises", Promise::read)?,
                vote: Vote::read(reader)?,
            })),
            4 => Self::Voted {
                term: Term::read(reader)?,
                decision: decision(reader)?,
                vote: Vote::read(reader)?,
            },
            5 => Self::Outranked {
                term: Term::read(reader)?,
                own: read_option(reader, "its own round", Round::read)?,
            },
            6 => Self::Decisions {
                owner: owner(reader)?,
                above: reader.list("the decisions", Finished::read)?,
                more: match reader.tag("whether there are more")? {
                    0 => false,
                    1 => true,
                    tag => {
                        return Err(Malformed::UnknownTag {
                            what: "whether there are more",
                            tag,
                        });
                    }
                },
            },
            7 => Self::Behind {
                owner: owner(reader)?,
                finished: decision(reader)?,
                admission: Admission::read(reader)?,
            },
            8 => Self::Ask {
                owner: owner(reader)?,
                finished: decision(reader)?,
                wants: Wants::read(reader)?,
            },
            9 => Self::Stated {
                owner: owner(reader)?,
                finished: decision(reader)?,
                admission: Admission::read(reader)?,
                said: Said::read(reader)?,
            },
            10 => Self::Lacks {
                owner: owner(reader)?,
                head: ChainHead::read(reader)?,
                after: read_option(reader, "the last entry held", ChainHead::read)?,
            },
            11 => Self::Entries {
                owner: owner(reader)?,
                head: ChainHead::read(reader)?,
                entries: reader.list("the entries", |reader| {
                    Unverified::decode(reader.bytes("an entry")?).map(Unverified::delivery)
                })?,
            },
            12 => Self::Leads {
                owner: owner(reader)?,
                from: decision(reader)?,
                to: decision(reader)?,
            },
            13 => Self::Way {
                owner: owner(reader)?,
                from: decision(reader)?,
                steps: reader.list("the steps", StepDown::read)?,
            },
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "message",
                    tag,
                });
            }
        };
        opened.finish()?;
        Ok(message)
    }
}

/// What a voter keeps on disk of one owner beside the finished decisions,
/// each under its own name and written before it answers.
///
/// All of it is about one list or one place, which it names. So nothing has to
/// be taken off the disk: once the list changes, or the place is finished, it
/// says nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Keeps {
    /// An [`OwnRound`].
    Round,
    /// A [`KeptVote`].
    Vote,
    /// The decision that the voter's last statement of receipts names.
    Statement,
}

impl Keeps {
    const ALL: [(Self, &'static str); 3] = [
        (Self::Round, "myko/line-round/1"),
        (Self::Vote, "myko/line-vote/1"),
        (Self::Statement, "myko/line-statement/1"),
    ];

    /// The name that a node stores this under for `owner`.
    #[must_use]
    pub fn name(self, owner: PrincipalId) -> Vec<u8> {
        let kind = Self::ALL
            .into_iter()
            .find_map(|(what, kind)| (what == self).then_some(kind));
        let mut writer = Writer::new(kind.unwrap_or_default());
        writer.text(&owner.to_string());
        writer.finish()
    }

    /// What `name` is for. `None` when it is another kind of name.
    ///
    /// # Errors
    ///
    /// Refuses a name of this kind that [`Keeps::name`] did not give.
    pub fn of_name(name: &[u8]) -> Result<Option<(Self, PrincipalId)>, Malformed> {
        for (what, kind) in Self::ALL {
            if let Ok(mut reader) = Reader::new(name, kind) {
                let owner = PrincipalId::parse(reader.text("the owner")?)?;
                reader.finish()?;
                return Ok(Some((what, owner)));
            }
        }
        Ok(None)
    }
}

/// Which change of the list a node takes for the one that follows a list. A
/// node keeps the first that it held, so it writes that one down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextList {
    pub list: DecisionId,
    pub next: DecisionId,
}

impl NextList {
    const NAME: &str = "myko/next-list/1";

    /// The name that a node stores this under. The value is `next`, encoded.
    #[must_use]
    pub fn name(&self) -> Vec<u8> {
        let mut writer = Writer::new(Self::NAME);
        writer.text(&self.list.to_string());
        writer.finish()
    }

    /// The list that `name` is about. `None` when it is another kind of name.
    ///
    /// # Errors
    ///
    /// Refuses a name of this kind that [`NextList::name`] did not give.
    pub fn of_name(name: &[u8]) -> Result<Option<DecisionId>, Malformed> {
        let Ok(mut reader) = Reader::new(name, Self::NAME) else {
            return Ok(None);
        };
        let list = DecisionId::parse(reader.text("the list")?)?;
        reader.finish()?;
        Ok(Some(list))
    }
}

/// A finished change of the list beside the one that a node holds. It proves
/// that voters broke the rules, so the node keeps it to show.
pub struct OtherList;

impl OtherList {
    const NAME: &str = "myko/other-list/1";

    /// The name that a node stores the finished decision `other` under.
    #[must_use]
    pub fn name(other: &DecisionId) -> Vec<u8> {
        let mut writer = Writer::new(Self::NAME);
        writer.text(&other.to_string());
        writer.finish()
    }

    /// Whether `name` is one of these.
    #[must_use]
    pub fn is_name(name: &[u8]) -> bool {
        Reader::new(name, Self::NAME).is_ok()
    }
}

/// A voter's own round: the highest it promised or signed in under this list.
///
/// A voter is asked for a promise far more often than for a vote, and a
/// promise moves nothing else. So it writes these few bytes, and not the
/// decision that it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OwnRound {
    pub list: DecisionId,
    pub round: Round,
}

impl OwnRound {
    /// The bytes a journal stores, which end in their own hash.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/own-round/1");
        writer.text(&self.list.to_string());
        self.round.write(&mut writer);
        seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(unseal(bytes)?, "myko/own-round/1")?;
        let own = Self {
            list: DecisionId::parse(reader.text("the list")?)?,
            round: Round::read(&mut reader)?,
        };
        reader.finish()?;
        Ok(own)
    }
}

/// A voter's last vote, with the whole decision, and when the node first voted
/// for something at that place by its own clock. The time is for an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptVote {
    pub list: DecisionId,
    pub round: Round,
    pub decision: Decision,
    pub since: WallTime,
}

impl KeptVote {
    /// The bytes a journal stores. They end in their own hash, since a
    /// damaged vote would let a voter contradict itself.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/kept-vote/1");
        writer.text(&self.list.to_string());
        self.round.write(&mut writer);
        self.decision.write(&mut writer);
        writer.u64(self.since.0);
        seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(unseal(bytes)?, "myko/kept-vote/1")?;
        let kept = Self {
            list: DecisionId::parse(reader.text("the list")?)?,
            round: Round::read(&mut reader)?,
            decision: Decision::read(&mut reader)?,
            since: WallTime(reader.u64("since when")?),
        };
        reader.finish()?;
        Ok(kept)
    }
}

impl DecisionId {
    /// The bytes a journal stores of a decision that a voter's statement
    /// names, which end in their own hash.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/kept-decision-id/1");
        writer.text(&self.to_string());
        seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(unseal(bytes)?, "myko/kept-decision-id/1")?;
        let id = Self::parse(reader.text("a decision")?)?;
        reader.finish()?;
        Ok(id)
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
