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
//!
//! # What a walk tells the other side
//!
//! An ask is of one root. What a node asks for, what it answers, how many asks
//! there are and how the walk ends follow from what it holds under that root,
//! from its settings, and from what the other side said. An entry of another
//! root counts as one that is not held, whatever a source gave or a receipt
//! names. There are four exceptions, and all are accepted.
//!
//! - The other side can tell whether the founding of a principal that this root
//!   names is held. It is of the principal's own root.
//! - A node of a lender can tell whether the asker copies the lender's root or
//!   holds its founding, by an offer to lend a node and by what rests on that
//!   offer. An offer that a voter of the lender signed counts as this root naming
//!   the lender.
//! - The other side can tell whether a browser sign-in under the root of the owner
//!   is held, by what was written in it here. This root names its owner.
//! - The holder of a key that signs in can tell whether its chains under other
//!   roots are held, since a fork in one of them counts here. Nobody else can sign
//!   in those chains.
//!
//! The docs of `standing` list each place that looks up something of another
//! root, and the order of its checks.
//!
//! What proves a browser sign-in lies under the owner's own root. So an answer
//! about a thing never holds it, and an asker without a right there learns from
//! [`Gap::SignIn`] what it lacks.
//!
//! What an asker says, to a source that may have fewer rights than it:
//!
//! | In an ask | What it tells | State |
//! |---|---|---|
//! | the root, and that it lacks the founding | that the asker copies the root | needed |
//! | the parts | the names of the entities that it follows | needed |
//! | `tips`, `until` | the chains of the root with an entry here, and the last entry of each | open: a source without the right to a chain learns its id and its last entry's id |
//! | `after` | the same, or a chain that this source gave. After the walk of another source it is rounded down to a chain held here | closed |
//! | `runs` | which numbers of a chain are held as headers, or are missing below what a receipt names | open, as `tips` |
//! | `lacks` | headers held here, and removals that a receipt names | open, as `tips` |
//! | `rests` | entries that wait for a statement or a founding | open: a principal's founding that is held through another root ends the wait. A source that knows of a grant to the principal, and sees no ask for it, learns that the asker has the founding |
//! | an offer to lend a node, taken or not | an offer that a voter of the lender signed is taken from any source once the asker copies the lender's root and holds its founding. So a source that gives one learns that. An offer that somebody else signed is taken from a node of the owner alone, and tells nothing | open: that is how an invitation is taken up |
//! | what rests on an offer that a voter of the lender signed, asked about or not | whether the lender's founding is held. Of an offer that somebody else signed it does not tell | open: the offer names the lender |
//! | the number, order and end of the asks | what was new to the asker | open: a source that gives an entry sees whether it is asked for again |
//!
//! What a source says, to an asker that may read some of the root:
//!
//! | In an answer | What it tells | State |
//! |---|---|---|
//! | no answer | nothing: an ask that cannot be read, a root that is not served and a missing right look the same | closed, but for the time that it takes |
//! | headers | the length and the signers of each chain that has something for the asker | needed: a chain proves itself by all its headers |
//! | `heads` | the last entries of a chain that the asker named | needed |
//! | `by`, `done` | how far a named chain goes here, and the entry before the first number that was asked about | open: who has any right and knows the id of a chain learns this also of one that has nothing for it |
//! | `outside` | that a header is of no part that the asker asked for and may read. For what names the asker, silence says that a grant to an unknown principal may be there | needed |
//! | `labels` | the entity that a header changes, only to who may read them all | closed |
//! | `walked`, `more` | which of the parts the source has, and that there is more | needed |
//! | an entry that is not explained | that this source does not know, or cannot read it | needed: the asker has a gap there |
//! | what an entry rests on | the statement, and the foundings of the principals that something here lets write, for an entry that the asker may read. A principal that only the entry names is not told of | needed |
//! | what a sign-in rests on, under the owner's root | the provider, the account of the person and the rights of the session, for an entry made in it that the asker may read | needed: a receiver checks the person's own sign-in |
//! | a removal made in a session | the same proof, to every reader of the root, with the removal in it | needed: a removal that is not proved cannot be told from a false one |
//!
//! To close `rests` a node would have to note through which root each founding
//! came, or ask about every grant again in every walk.
//!
//! To close `tips` for good an asker would have to know what its source may
//! read. To close `by` a source would have to refuse a chain with a reason,
//! which tells the same.
//!
//! # Why a walk ends
//!
//! Anybody with the right to sign a receipt can write a number in it. There can
//! be a new number, and a new fact about it, for ever. So nothing new about an
//! entry that is not held here may keep a walk going, also when the fact is
//! true and is noted.
//!
//! Each reply costs one of [`Limits::idle`]. It gets that back only for
//!
//! 1. an entry that came to be held, whole or as a header. It was given. One
//!    that counts pays for one other reply too, and the rest have to fit in
//!    [`Limits::unproved`].
//! 2. a question of this node that is behind it: a chain, a header that is held,
//!    or the whole run up to a number that a receipt names. Each is asked once in
//!    a stage of a pass, and there are at most three passes. A part of such a
//!    run is no question that is behind.
//! 3. a header held here that a node of the owner explained for a part, or by
//!    what it changes, and that was not explained so before. What is explained
//!    stays so.
//!
//! What can still be paid for is finite, and grows only by an entry that is
//! given. So the replies are at most `idle`, and what follows from the entries
//! held before and the entries given. No number that is only written is in that.
//!
//! # What is said by number
//!
//! A number names an entry of the branch that the source holds, and of no other.
//! What is said of a header that is held is noted as far as both hold the same
//! entry, since below that a chain is one line. It explains no other header.
//!
//! What is said of an entry that is not held is noted apart, with the entry that
//! a receipt names at the end of its branch. It is taken only when the source
//! names that entry, and also the last one held here when the numbers go on from
//! there. It explains no header that comes later, so a header of another branch
//! stays a gap. It is one record for each chain that a receipt names, with one
//! number for each part. Only what goes on from the numbers known before moves
//! that number, so the record does not grow with what is said.
//!
//! The next walk asks about the numbers after those that every part was told of.
//! So a source of the owner with little room for a reply gets through a run in
//! some walks. Each ends with [`End::Slow`] and says how far it came, how much
//! is left, and whether the next one begins further on. It does not when the
//! source is not believed, or when it may not say what each entry changes and
//! the asker follows an entity. Then a higher [`Limits::idle`] helps: that of the
//! walk and what is left together.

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
    PublicKey, Root, RuleSet, Scope, Sequence, Signer, Spots, Starts, Statement, Subject, Told,
    TypeName, decode_labels,
};
use myko_journal::{Journal, JournalError, Note, NoteEdit};
pub use run::Onward;
pub use source::{Serving, Slice};

use self::facts::Labels;
use super::Node;
use crate::{
    standing::{Body, Kept, engine::Right, votes},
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
    /// A receipt names an entry that this node does not hold. Or this node
    /// left it out while its signer had no right to write, and has one now.
    Behind(ChainHead),
    /// A receipt says that its signer knew this removal, and this node does
    /// not hold it.
    Removal(EntryId),
    /// An entry that waits for another one, or for a build that reads it.
    Unjudged(EntryId),
    /// Something was written through a browser sign-in, and this entry of the
    /// root's owner is not here: what proves the sign-in, or an end of it that
    /// a receipt names. It lies under the owner's own root, so no walk of this
    /// one brings it.
    SignIn(EntryId),
    /// The same is written here, and this node may lack an end of a sign-in,
    /// since its copy of the evidence under this root of the owner has gaps.
    /// [`Node::gaps`] of that root says which.
    SignIns(Root),
    /// This was in the start of the part at some time, and not all of its
    /// history is held. Of the start itself it can also say that this build
    /// does not know what any entity is contained in.
    Moving(EntityRef),
    /// The last walk from this source had no room for all that it gave, as
    /// [`End::RoomTooSmall`] has it. What this node lacks can be in there. It
    /// is said only beside another gap: anyone can give what nothing speaks for,
    /// and that makes no complete answer unsure.
    NoRoom {
        source: PublicKey,
        /// The [`Limits::unproved`] to walk with next.
        needs: usize,
    },
}

/// An answer, with what the node knows it lacks to be sure of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer<T> {
    pub value: T,
    /// Empty when the answer is complete.
    pub gaps: Vec<Gap>,
    /// The chains of which something was left out, since their signers have no
    /// right to write there. Nothing of them can change the answer, so they
    /// are no gap.
    pub left_out: Vec<ChainId>,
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

/// What a walk may cost the node that asks.
///
/// Every reply costs one of [`Limits::idle`]. One that leaves this node with
/// something new, or with one of its own questions behind it, gives that back.
/// Of what is new, only [`Limits::unproved`] bytes may be of signers that
/// nothing lets write. So a walk takes no more replies than `idle`, what the
/// node gained by it, and its own questions, whatever the source sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// How many replies of a walk may bring nothing. One that brings an entry
    /// of a signer with the right to write there makes up for one of them.
    pub idle: u64,
    /// The bytes that this node keeps of one source of entries that change
    /// nothing it shows or serves: those of a signer that nothing here lets
    /// write, and those that are refused. Another walk from the same source
    /// has what the last one left of it, and what turned out to have the right
    /// takes none. What a source says of headers takes as much again while a
    /// walk is open.
    pub unproved: usize,
    /// About the bytes of memory that it takes to read a reply, besides those
    /// that the reply has itself. A reply that would take more is read a piece
    /// at a time, and each piece that brings nothing costs one of
    /// [`Limits::idle`]. An entry that takes more by itself is read alone.
    pub reading: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            idle: 1_024,
            unproved: 8 << 20,
            reading: 8 << 20,
        }
    }
}

/// What a source did that no node does which answers as it should.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// It used up the replies that may bring nothing, as [`Limits::idle`] has
    /// it. There was room for all that it gave, and it went through none of what
    /// it was asked a little at a time.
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
    /// What the source gave did not fit in [`Limits::unproved`], and the walk
    /// went on without it. No fault of the source shows. It may be that
    /// another one gives what the entries rest on.
    RoomTooSmall {
        /// The [`Limits::unproved`] to walk with next. It would have held all
        /// that the source gave, and is at least twice what there was. The
        /// source is asked no more of a chain after the first entry that does
        /// not fit, so nobody knows how long that is. This way a few walks
        /// find the room that would do.
        needs: usize,
    },
    /// The replies that may bring nothing, as [`Limits::idle`] has it, were used
    /// up, and in some of them the source only got a little further in numbers
    /// that a receipt names and this node holds nothing of.
    ///
    /// Two causes look the same from here. The source has so little room for a
    /// reply that it gets no further with one. Or it does not answer as it
    /// should, and then no limit is high enough. So this names no fault.
    Slow {
        /// How many of those numbers the source got through in such replies.
        passed: u64,
        /// How many of the numbers that were asked about it did not get
        /// through. Whoever wrote the receipt chose how many there are, so it
        /// may be far more than there are entries.
        left: u64,
        /// Whether the next walk begins to ask further on than this one did, by
        /// what came or what a node of the owner said, and by what is known when
        /// this one ends. Then walks with the same limits come to the end, as long
        /// as each says so.
        ///
        /// If not, the next walk with the same limits comes as far as this one.
        /// What helps is a higher [`Limits::idle`], that of this walk and `left`
        /// together, or more room for each reply. So it is with a source that is
        /// not believed, and with a part of which nothing can be noted, as when a
        /// node follows an entity and may not be told what each entry changes.
        is_noted: bool,
    },
    /// The replies that may bring nothing, as [`Limits::idle`] has it, were used
    /// up while this node had too little room to read them. One that is read in
    /// pieces, as [`Limits::reading`] has it, and brings nothing costs one for
    /// each piece. One that does not fit is asked for again in a shorter form. No
    /// fault of the source shows.
    ReadingTooSmall {
        /// The [`Limits::reading`] to walk with next, about twice what there was.
        /// A few such walks come to where each reply is read at once.
        needs: usize,
    },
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
    /// All of it, once more.
    Again,
    /// The same, begun by an earlier walk that was cut in it.
    Resumed,
    /// All of it for the last time, since something came to have its place
    /// during the pass before.
    Last,
}

/// What a walk came to. Every count only grows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tally {
    /// The entries that this node holds now and did not, or only as a header,
    /// and that took none of the room for the rest.
    gained: u64,
    /// The others it came to hold, the chains it noted as left out, and the
    /// replies in which a node of the owner explained a header that is held.
    kept: u64,
    /// The questions of this node's own that are behind it: its chains, and in
    /// a stage of a pass each header that it holds or run that a receipt names.
    /// It asks each once in a pass, and looks back in a chain twice.
    passed: u64,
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
    /// The bytes that there was no room for in this pass.
    unfit: usize,
    /// Those of them that entries have. The rest is what the source says.
    unfit_entries: usize,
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
    /// What names the last ask for entries, also of one that the source
    /// answered by itself.
    digest: [u8; 32],
    /// What the source answers next if it goes on by itself after the last
    /// reply.
    next: Option<run::Next>,
    /// The parts that the source knows from the founding on, by every reply
    /// so far.
    walked: Option<BTreeSet<Part>>,
    /// The replies so far that brought nothing.
    spent: u64,
    /// The numbers that they got through when they got through a part of a run
    /// and of nothing else. `None` when none did.
    slow: Option<u64>,
    /// Whether one of them was read in pieces of which none was bad, or did not
    /// fit in [`Limits::reading`].
    is_cramped: bool,
    /// The first number that was to be asked about of each chain that a receipt
    /// names, when the walk began.
    began: BTreeMap<ChainId, Sequence>,
    /// What the replies so far came to.
    tally: Tally,
    /// What they had come to when one was last counted as spent.
    settled: Tally,
    /// The bytes that this node still keeps of the source without believing
    /// them.
    room: usize,
    /// Entries that the source gave and this node could not take, for want of
    /// the one before them or of room. It has to give them again before the
    /// walk is through.
    owed: Owed,
    /// The bytes that are left for what the source says of headers, and for
    /// what it still owes.
    says: usize,
    /// What is left to ask about.
    queue: VecDeque<Item>,
    /// What was in the queue since this stage began, so that nothing is asked
    /// about twice.
    queued: Spots,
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
    /// How many keys counted here when the pass began, and in which start of
    /// this node. After another start they are in another order.
    names: (Starts, usize),
    /// The chains that the source gave something of in this pass.
    heard: BTreeSet<ChainId>,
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

/// What this node knows of a chain that it keeps nothing of, since its signer
/// has no right to write there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LeftOut {
    key: PublicKey,
    /// The furthest entry of it that a source gave.
    head: ChainHead,
}

type Places = BTreeSet<(ChainId, Sequence, EntryId)>;

#[derive(Debug, Default)]
pub(super) struct Walks {
    wants: BTreeMap<Root, BTreeSet<Part>>,
    held: BTreeMap<Root, BTreeMap<Part, Extent>>,
    /// Another number each time that something is held for another part. An
    /// answer that is worked out in between counts them.
    turn: u64,
    /// The chains that a node on the owner's list gave an entry of. This
    /// node may not be shown what names the signer of one, and a header there
    /// can hide a change all the same.
    given: BTreeMap<Root, BTreeSet<ChainId>>,
    /// Which entity the headers change, as nodes on the owner's list said.
    labels: BTreeMap<Root, Labels>,
    /// What those said of the first entries of a chain that a receipt names and
    /// this node does not hold.
    told: BTreeMap<Root, BTreeMap<ChainId, Told>>,
    /// Where the walks go on that did not come to their end, by the source.
    bookmarks: BTreeMap<Root, BTreeMap<PublicKey, Bookmark>>,
    /// What each source gave that was not believed when it came.
    charged: BTreeMap<Root, BTreeMap<PublicKey, Charges>>,
    /// The chains that this node keeps nothing more of. There are no more of
    /// them than keys that something names under the root.
    left_out: BTreeMap<Root, BTreeMap<ChainId, LeftOut>>,
    /// The entries held whole, by each part they are of.
    index: BTreeMap<(Root, Part), Places>,
    /// The sources that the last walk had too little room for, with what it
    /// needs. It is not stored, since each walk finds it out again.
    short: BTreeMap<Root, BTreeMap<PublicKey, usize>>,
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
const LEFT_OUT: u8 = b'o';
const TOLD: u8 = b't';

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
    /// The node left out more of the root, or believes something now that it
    /// kept without that. It is somewhere else with the root then, by
    /// [`Node::newest_digest`] and by [`Node::gaps`], and no walk got further by
    /// it: a signer that lost its right can go on for ever.
    Doubts(Root),
}

impl Learned {
    /// What a note with this name says. `None` for one that only this node
    /// has a use for: where a walk goes on, what a voter signed, and when a peer
    /// was seen.
    #[must_use]
    pub fn of_note(name: &[u8]) -> Option<Self> {
        let (root, rest) = split_key(name)?;
        match *rest.first()? {
            WANTS => Some(Self::Wants(root)),
            GIVEN | EXTENT | LABELS | TOLD => Some(Self::Knows(root)),
            LEFT_OUT | CHARGED => Some(Self::Doubts(root)),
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
        LEFT_OUT => {
            let chain = std::str::from_utf8(part).map_err(|_| Malformed::NotUtf8("a chain"))?;
            let chain = ChainId::parse(chain)?;
            let left = LeftOut::decode(chain, value).ok_or_else(unknown)?;
            walks.left_out.entry(root).or_default().insert(chain, left);
        }
        TOLD => {
            let told = Told::decode(value)?;
            let by_chain = walks.told.entry(root).or_default();
            by_chain.insert(told.head.chain, told);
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

impl LeftOut {
    fn encode(&self) -> Vec<u8> {
        let Self { key, head } = self;
        format!("{key} {} {}", head.number.get(), head.entry).into_bytes()
    }

    /// Reads what [`LeftOut::encode`] wrote.
    fn decode(chain: ChainId, bytes: &[u8]) -> Option<Self> {
        let mut words = std::str::from_utf8(bytes).ok()?.split(' ');
        let left = Self {
            key: PublicKey::parse(words.next()?).ok()?,
            head: ChainHead {
                chain,
                number: Sequence::new(words.next()?.parse().ok()?)?,
                entry: EntryId::parse(words.next()?).ok()?,
            },
        };
        words.next().is_none().then_some(left)
    }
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
    /// waits too. So it is with an offer that nobody took up.
    fn waits_harmlessly(&self, kept: &Kept) -> bool {
        let is_offer = matches!(kept.statement(), Some(Statement::Lending(_)));
        kept.statement().is_some()
            && self.engine.standing(&kept.id).is_some_and(|now| {
                match now.verdict {
                    // NOTE(ts): one that was made through a session can wait for
                    // how the person signed in. What it is about is here then.
                    Verdict::Pending(Awaiting::Statement(on)) => {
                        kept.used_session().is_none() || kept.names_here(&on)
                    }
                    Verdict::Pending(Awaiting::Founding(_)) => {
                        is_offer && !self.is_wanted_offer(kept)
                    }
                    _ => false,
                }
            })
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
    ///
    /// One that no voter of the lender signed is an offer that nobody asked for.
    /// Else any source could learn whose root this node copies, by naming that
    /// person as the lender. Who the voters are the lender's founding says, so an
    /// invited offer is not taken before that is here. A walk of the lender's root
    /// brings it when the lender lets this node read there. Else it has to come
    /// with the invitation.
    pub(super) fn uninvited(&self, kept: &Kept) -> Option<Root> {
        let Some(Statement::Lending(lending)) = kept.statement() else {
            return None;
        };
        let lender = Root::Principal(lending.lender);
        let is_given = self.is_given(&kept.root, &kept.chain);
        let is_theirs = || {
            let founding = self.engine.principal(&lending.lender);
            founding.is_some_and(|founding| votes(&founding.nodes, &kept.key))
        };
        let is_invited = || self.is_copied(&lender) && is_theirs();
        (!is_given && kept.key != self.key() && !is_invited()).then_some(lender)
    }

    /// Whether `kept` is an offer that is worth a question about its lender: the
    /// owner of this root took it up. Else nothing but the offer names the lender,
    /// and it lets nobody act.
    fn is_wanted_offer(&self, kept: &Kept) -> bool {
        matches!(kept.statement(), Some(Statement::Lending(_))) && self.engine.is_taken_up(&kept.id)
    }

    /// The chains whose entries can change an answer: those that a judgment
    /// here reads, and those a node of the owner gave. The gaps of an answer,
    /// what a walk asks for and what this node gives are all of these.
    ///
    /// Anyone can sign a chain under a root. One that nothing names would
    /// make every answer unsure for good, and every ask longer.
    fn told_chains(&self, root: &Root) -> BTreeSet<ChainId> {
        self.told_after(root, None).collect()
    }

    /// Whether this node holds `id` in its place in a chain under `root`. What
    /// it holds of another root plays no part in a walk of this one.
    fn is_here(&self, root: &Root, id: &EntryId) -> bool {
        self.engine.is_linked(id) && self.engine.kept(id).is_some_and(|kept| kept.root == *root)
    }

    /// The same for the entry that `head` names, in the place that it says.
    fn has_head(&self, root: &Root, head: &ChainHead) -> bool {
        self.is_here(root, &head.entry)
            && self
                .engine
                .kept(&head.entry)
                .is_some_and(|kept| (kept.chain, kept.number) == (head.chain, head.number))
    }

    /// Whether `chain` is one of these.
    fn tells(&self, root: &Root, chain: &ChainId) -> bool {
        self.engine.is_read(root, chain) || self.is_given(root, chain)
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
        merged(self.engine.read_after(root, after), past(given, after))
    }

    /// Whether nothing that `kept` says can change what this node shows,
    /// since its signer has no right to write there, or lost it by all that is
    /// held. That is so whoever gave it, and whether it came before the right
    /// ended or after.
    ///
    /// Where nothing names the signer it is said only of what the owner's nodes
    /// did not give. They answer for the rest, and this node may not be shown
    /// what names its signer.
    fn says_nothing(&self, kept: &Kept) -> bool {
        match self.engine.right(kept) {
            Right::Yes => false,
            Right::No | Right::Lapsed => true,
            Right::Open => self.is_charged(&kept.root, &kept.id) && !self.is_vouched_for(kept),
        }
    }

    /// Whether the owner's nodes saw `kept` in its chain, as a receipt of theirs
    /// says. This node may not be shown what names its signer.
    fn is_vouched_for(&self, kept: &Kept) -> bool {
        let head = self.engine.reported_of(&kept.root, &kept.chain);
        head.is_some_and(|head| kept.number <= head.number)
    }

    /// Whether a source that is not believed gave `id`, and nothing spoke for
    /// it since.
    fn is_charged(&self, root: &Root, id: &EntryId) -> bool {
        let mut by = self.walks.charged.get(root).into_iter().flatten();
        by.any(|(_, charges)| charges.contains_key(id))
    }

    /// Whether the signer of a chain that was left out still has no right to
    /// write there.
    fn is_left_out(&self, root: &Root, left: &LeftOut) -> bool {
        let next = Kept {
            id: left.head.entry,
            chain: left.head.chain,
            number: left.head.number,
            key: left.key,
            root: *root,
            rules: RuleSet::CURRENT,
            before: None,
            founds: None,
            body: Body::Withheld,
        };
        self.engine.right(&next) <= Right::Lapsed
    }

    /// The chains of which this node holds less than it saw, because their
    /// signer had no right to write.
    fn left_out(&self, root: &Root) -> impl Iterator<Item = &LeftOut> {
        let left = self.walks.left_out.get(root);
        // NOTE(ts): a node that stopped before it dropped a note can hold all
        // that the note is of.
        left.into_iter().flat_map(BTreeMap::values).filter(|left| {
            let last = self.engine.last(&left.head.chain);
            last.is_none_or(|last| last.number < left.head.number)
        })
    }

    /// Adds what is lacking of browser sign-ins to `gaps`: what those rest on
    /// that the gaps so far wait for, ends that are named and not held, and
    /// what another root may say of them.
    fn add_sign_in_gaps(&self, root: &Root, gaps: &mut BTreeSet<Gap>) {
        let lacks = |gap: &Gap| match gap {
            Gap::Unjudged(id) => self.engine.lacks_of_sign_in(self.engine.kept(id)?),
            _ => None,
        };
        let sign_ins: Vec<_> = gaps.iter().filter_map(lacks).collect();
        gaps.extend(sign_ins.into_iter().map(Gap::SignIn));
        gaps.extend(self.engine.unheld_ends(root).into_iter().map(Gap::SignIn));
        if let Some(home) = self.engine.sessions_home(root)
            && !self.gap_set(&home, &Part::Evidence).0.is_empty()
        {
            gaps.insert(Gap::SignIns(home));
        }
    }

    fn gap_set(&self, root: &Root, part: &Part) -> (BTreeSet<Gap>, BTreeSet<ChainId>) {
        static NONE: BTreeSet<EntityRef> = BTreeSet::new();
        let mut left_out = BTreeSet::new();
        if self.failure.is_some() {
            return (BTreeSet::from([Gap::Stopped]), left_out);
        }
        let facts = self.facts(root, part);
        let mut gaps = BTreeSet::new();
        for left in self.left_out(root) {
            if self.is_left_out(root, left) {
                left_out.insert(left.head.chain);
            } else {
                gaps.insert(Gap::Behind(left.head));
            }
        }
        gaps.extend(self.unheld_removals(root).into_iter().map(Gap::Removal));
        if !facts.walked {
            gaps.insert(Gap::NeverWalked);
        }
        let spots = facts.spots();
        let members = facts.entities.as_deref().unwrap_or(&NONE);
        for chain in &self.told_chains(root) {
            for (number, id) in self.unexplained(&spots, chain) {
                if self
                    .engine
                    .kept(&id)
                    .is_some_and(|kept| self.says_nothing(kept))
                {
                    left_out.insert(*chain);
                    continue;
                }
                gaps.insert(Gap::Withheld {
                    chain: *chain,
                    number,
                });
                break;
            }
            // NOTE(ts): an entry held whole that is not of the part leaves no
            // gap in it. One that is not linked, or that this build does not
            // read, may hide one that is.
            gaps.extend(
                self.engine
                    .unjudged(chain)
                    .filter(|id| {
                        self.engine.kept(id).is_some_and(|kept| {
                            let is_gap = !self.engine.is_linked(id)
                                || kept.is_full() && kept.is_hidden()
                                || is_of(kept, part, members) && !self.waits_harmlessly(kept);
                            let is_nothing = is_gap && self.says_nothing(kept);
                            if is_nothing {
                                left_out.insert(*chain);
                            }
                            is_gap && !is_nothing
                        })
                    })
                    .map(|id| Gap::Unjudged(*id)),
            );
        }
        self.add_sign_in_gaps(root, &mut gaps);
        for (entity, (chain, number, id)) in self.lacking_of(&facts) {
            let kept = self.engine.kept(&id);
            if kept.is_some_and(|kept| self.says_nothing(kept)) {
                left_out.insert(chain);
                continue;
            }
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
                    !self.is_here(root, &head.entry) && !self.is_told_of(root, part, head)
                })
                .map(|head| Gap::Behind(*head)),
        );
        if *part != Part::Evidence && *part != Part::All {
            let (more, left) = self.gap_set(root, &Part::Evidence);
            gaps.extend(more);
            left_out.extend(left);
        }
        if !gaps.is_empty() {
            let short = self.walks.short.get(root).into_iter().flatten();
            gaps.extend(short.map(|(source, needs)| Gap::NoRoom {
                source: *source,
                needs: *needs,
            }));
        }
        (gaps, left_out)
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
        self.gap_set(root, &part.plain()).0.into_iter().collect()
    }

    /// `value`, which is of `part`, with what this node lacks to be sure of it.
    pub(super) fn answer_of<T>(&self, root: &Root, part: &Part, value: T) -> Answer<T> {
        let (gaps, left_out) = self.gap_set(root, &part.plain());
        Answer {
            value,
            gaps: gaps.into_iter().collect(),
            left_out: left_out.into_iter().collect(),
        }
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
        Ok(self.answer_of(&root, &part, value))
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
