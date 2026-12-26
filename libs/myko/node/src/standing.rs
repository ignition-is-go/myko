//! Standing: how each entry a node keeps stands.
//!
//! Standing is a function of the set of entries the node keeps and, for a
//! provisional answer alone, of the node's clock. The order the entries
//! arrived in plays no part. The node lists it reads are the foundings and
//! the decided changes of a list in that set. An entry names the list that it
//! is judged by, and one that names a list which the node lacks waits for it.
//!
//! The function has three steps, and none reads its own answer.
//!
//! Shape, from headers alone. An entry is linked when its rule set is
//! current and the entry before it in its chain is linked and has the number
//! before. A chain forks at the lowest number that holds two linked entries.
//! What an entry says plays no part, so a node that holds an entry whole and
//! a node that holds its header give one answer about the shape of every
//! chain.
//!
//! Permission, from content. A linked entry is in its chain when something
//! permitted names its signer: the owner's node list, a statement under the
//! root, or for a founding or a lender's statement the entry itself. An
//! entry in its chain is permitted when its signer may say what it says.
//! Permission only ever asks whether other entries are permitted, so the
//! permitted set is the smallest one that satisfies the rule and more
//! entries never shrink it. An entry that is refused is evidence of nothing,
//! and the chain goes on past it.
//!
//! Force. An entry below the fork of its chain is judged as if there were no
//! fork. An entry at or past it stands only while receipts from a majority
//! of the voters of one list cover it, and only a receipt below the fork of its
//! own signer's chain counts there. Receipts under two lists do not add up. A statement is in force when it is
//! permitted and stands that way, and so is a receipt that dates an entry. A
//! removal is in force once it is permitted, wherever its chain forks, so a
//! fork takes away and never gives back. A change stands when the statement
//! it names is in force, no removal cuts it, and its time is inside the
//! statement's span.
//!
//! A removal that names the last entry of a chain cuts what comes after it.
//! One that names none for a chain leaves the work there that was finished:
//! a voter's receipt covers it, and that voter had named the removal neither
//! in that receipt nor before it on its branch. What a signer knew is read
//! from the names in its receipts and from nothing else, and a fork of its
//! chain plays no part.
//!
//! A decided removal of a key cuts every entry of its chain that is not up to
//! one of the last entries it names. What it cuts is nothing to any rule
//! above: a receipt covers nothing, a removal takes nothing away. It gives
//! nothing back that needs receipts.
//!
//! A node that holds an entry as a header knows less, and says so. While the
//! content of such an entry could change an answer, the answer names the
//! entry in [`Standing::lacks`]. It does so too for an entry it does not hold
//! at all while a removal it does hold, or a header that may be one, waits for
//! that entry. An accepted write
//! is provisional as well until a receipt of a voter covers it.
//!
//! The rules are written once, over [`View`]. [`reference`] answers a view by
//! reading the whole set each time. [`engine`] answers the same view from
//! indexes it keeps up to date, and judges again only what an arrival can
//! change.

pub mod engine;
mod lines;
pub mod reference;

use std::{cell::OnceCell, collections::BTreeMap};

use myko_entry::{
    Access, Act, ActsBy, Backing, Beside, ChainHead, ChainId, Change, Content, Control, Decided,
    DecisionId, Delivery, Durable, EntryId, Following, Grant, Holder, KeyRemoval, Leaf, Malformed,
    Member, Motion, NodeId, NodeList, Opened, Place, PrincipalId, PublicKey, Receipt, RecordId,
    RecordVersion, Removal, Removed, Roles, Root, RuleSet, Sequence, Span, Statement, Strict,
    WallTime, is_majority,
};
use myko_journal::Shelf;

pub use lines::Place as DecisionPlace;

use crate::verdict::{Awaiting, Fork, Lapse, Missing, Refusal, StoppedBy, Verdict};

/// How one kept entry stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    /// The entry links to the start of its chain, and something permitted
    /// names its signer. A node that holds the entry as a header alone can
    /// answer no here only for want of the content of another entry.
    pub in_chain: bool,
    pub verdict: Verdict,
    /// The entry is accepted, and is shown as not yet final. This node's
    /// clock can still take it back, or an entry it does not hold, or one it
    /// holds as a header alone while no receipt of a voter covers this one.
    pub provisional: bool,
    /// An entry whose content this node does not know, and that could change
    /// this answer: a removal, a receipt or an acceptance, for all the node
    /// can tell, or an entry that one of these waits for. There may be more
    /// than one. The next is named when the content of this one arrives.
    ///
    /// A receipt ends the wait of a write that names it and says nothing of
    /// a removal. So an accepted write that a voter's receipt covers is not
    /// provisional, and still names here what could show it was withdrawn.
    pub lacks: Option<EntryId>,
}

impl Standing {
    /// The shelf a kept entry with this standing lies on. An entry that is
    /// refused is held as its header would be when it is in its chain, since
    /// the chain goes on past it.
    #[must_use]
    pub const fn shelf(&self) -> Shelf {
        match self.verdict {
            Verdict::Accepted | Verdict::Withheld => Shelf::Accepted,
            Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_) => Shelf::Held,
            // The borrower may still accept.
            Verdict::Refused(Refusal::NoAcceptance) => Shelf::Quarantined,
            Verdict::Refused(_) if self.in_chain => Shelf::Held,
            Verdict::Pending(_)
            | Verdict::Unjudged(_)
            | Verdict::Refused(_)
            | Verdict::Duplicate => Shelf::Quarantined,
        }
    }

    /// Whether the entry is accepted, and neither the clock, nor the content
    /// of an entry the node already holds, nor a removal that waits here can
    /// take that back. A node that holds every entry whole then accepts it as
    /// well. A removal that is new to this node can take it back, and so can a
    /// second entry with one number in its own chain, in that of a statement
    /// it rests on, or in that of a signer whose receipt dates or covers it.
    ///
    /// A copy of a strict version is the exception. Once a later version is
    /// known, only the copy that is lowest in its chain is accepted. So a
    /// later version, or the content of an earlier copy, can take a settled
    /// copy back. No value that is shown depends on which copy counts. A
    /// decision that removes the key of the chain is the other exception, also
    /// while the node holds it as a header alone.
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        matches!(self.verdict, Verdict::Accepted) && !self.provisional && self.lacks.is_none()
    }

    /// Whether the signer of an entry held whole may say what it says,
    /// standing or not. The shelf does not tell: a refused entry is held.
    #[must_use]
    pub const fn is_permitted(&self) -> bool {
        matches!(
            self.verdict,
            Verdict::Accepted | Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_)
        )
    }
}

/// What the rules read of the content of one kept entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// The node holds the header alone.
    Withheld,
    /// A kind, or a form of a kind, that this build does not read.
    Unread(String),
    Malformed(Malformed),
    Read(Content),
}

/// One kept entry, as the rules read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub id: EntryId,
    pub chain: ChainId,
    pub number: Sequence,
    /// The key and the root of its chain.
    pub key: PublicKey,
    pub root: Root,
    pub rules: RuleSet,
    /// The entry it links to. `None` for the first of a chain.
    pub before: Option<EntryId>,
    pub founds: Option<Root>,
    pub body: Body,
    /// The decision that it carries, once that was asked. It is a hash that is
    /// not cheap.
    decision: OnceCell<DecisionId>,
    /// Set once the votes of its proof were found to hold, or when this node
    /// just made the only one. The decision names its
    /// list by hash, so that stays so.
    proven: OnceCell<()>,
}

impl Kept {
    /// Reads `durable`, an entry of a chain that `key` opened under `root`.
    pub(crate) fn of(durable: &Durable, (key, root): (PublicKey, Root)) -> Self {
        let header = durable.header();
        let body = match durable.delivery() {
            Delivery::Withheld(_) => Body::Withheld,
            Delivery::Full(entry) => match entry.open() {
                Ok(Opened::Content(content)) => Body::Read(content),
                Ok(Opened::UnknownKind(kind)) => Body::Unread(kind),
                Err(malformed) => Body::Malformed(malformed),
            },
        };
        Self {
            id: header.id(),
            chain: header.chain(),
            number: durable.number(),
            key,
            root,
            rules: header.fields().rules,
            before: match &header.fields().place {
                Place::Next(link) => Some(link.previous()),
                Place::First { .. } | Place::Transient { .. } => None,
            },
            founds: header.founds(),
            body,
            decision: OnceCell::new(),
            proven: OnceCell::new(),
        }
    }

    /// The decision that this entry carries, under a root of `owner`.
    pub(crate) fn decision(&self, owner: PrincipalId) -> Option<DecisionId> {
        self.backing()?;
        if let Some(known) = self.decision.get() {
            return Some(*known);
        }
        let decision = self.decided(owner)?.decision();
        Some(*self.decision.get_or_init(|| decision))
    }

    /// Notes that the votes of this entry hold, if it carries `decision` of
    /// `owner`. The caller decided that alone, with its own vote, in this call.
    pub(crate) fn is_proven_by(&self, owner: PrincipalId, decision: DecisionId) {
        if self.decision(owner) == Some(decision) {
            self.proven.get_or_init(|| ());
        }
    }

    /// Whether its votes were found to hold.
    #[cfg(test)]
    pub(crate) fn is_proven(&self) -> bool {
        self.proven.get().is_some()
    }

    pub(crate) const fn is_full(&self) -> bool {
        !matches!(self.body, Body::Withheld)
    }

    /// Whether this node cannot tell what the entry says, so it may be a
    /// removal or a receipt.
    pub(crate) const fn is_hidden(&self) -> bool {
        matches!(self.body, Body::Withheld | Body::Unread(_))
    }

    pub(crate) fn statement(&self) -> Option<&Statement> {
        match &self.body {
            Body::Read(Content::Statement(statement)) => Some(statement),
            _ => None,
        }
    }

    /// The statement this entry removes, whether or not it may.
    pub(crate) fn removes(&self) -> Option<EntryId> {
        match self.statement()? {
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                Some(removed)
            }
            _ => None,
        }
    }

    pub(crate) const fn receipt(&self) -> Option<&Receipt> {
        match &self.body {
            Body::Read(Content::Receipt(receipt)) => Some(receipt),
            _ => None,
        }
    }

    /// What proves that this entry was decided, when it says so.
    pub(crate) fn backing(&self) -> Option<&Backing> {
        match &self.body {
            Body::Read(Content::Decided(decided)) => Some(&decided.backing),
            Body::Read(Content::Change(change)) => {
                change.authority.decision().map(|strict| &strict.backing)
            }
            _ => None,
        }
    }

    /// The decided change that this entry carries, under a root of `owner`.
    pub(crate) fn decided(&self, owner: PrincipalId) -> Option<Decided> {
        match &self.body {
            Body::Read(Content::Decided(decided)) => Some((**decided).clone()),
            Body::Read(Content::Change(change)) => {
                change.authority.decision().map(|strict| Decided {
                    owner,
                    leaf: strict.leaf(self.root, Motion::of(change)),
                    backing: strict.backing.clone(),
                })
            }
            _ => None,
        }
    }

    /// The decided removal of a key that this entry carries.
    pub(crate) fn key_removal(&self) -> Option<&KeyRemoval> {
        match &self.body {
            Body::Read(Content::Decided(decided)) => match &decided.leaf.act {
                Act::Removal(removal) => Some(removal),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether this entry changes `record`.
    pub(crate) fn changes(&self, record: &RecordId) -> bool {
        matches!(&self.body, Body::Read(Content::Change(change))
            if RecordId::new(self.root, &change.ty, &change.subject) == *record)
    }

    /// The list that this entry makes. Its name is the hash of the decision,
    /// which is not cheap, so whoever asks often keeps it.
    pub(crate) fn list(&self) -> Option<&NodeList> {
        match &self.body {
            Body::Read(Content::Decided(decided)) => match &decided.leaf.act {
                Act::List(change) => Some(&change.nodes),
                _ => None,
            },
            _ => None,
        }
    }

    pub(crate) const fn head(&self) -> ChainHead {
        ChainHead {
            chain: self.chain,
            number: self.number,
            entry: self.id,
        }
    }
}

/// What the rules ask about the kept set. The first four are answered from
/// headers alone. The rest are about permitted entries.
pub trait View {
    fn kept(&self, id: &EntryId) -> Option<&Kept>;

    fn is_linked(&self, id: &EntryId) -> bool;

    /// The lowest number of `chain` that holds two linked entries.
    fn fork_point(&self, chain: &ChainId) -> Option<Sequence>;

    /// Whether another linked entry has the chain and the number of `kept`.
    fn has_twin(&self, kept: &Kept) -> bool;

    fn is_permitted(&self, id: &EntryId) -> bool;

    /// The permitted founding of `root`.
    fn founding(&self, root: &Root) -> Option<&Kept>;

    /// The lists of `owner` on the line that this node holds, each with its
    /// name: the one of its founding first, and each other one after the list
    /// that it follows. Empty when the founding is not there.
    fn lists(&self, owner: &PrincipalId) -> Vec<(DecisionId, &NodeList)>;

    /// The change that ended `list` on the line that this node holds.
    fn next_list(&self, list: &DecisionId) -> Option<DecisionId>;

    /// Where `decision` lies on the line that this node holds. A permitted
    /// entry carries it.
    fn lies(&self, decision: &DecisionId) -> DecisionPlace;

    /// Whether a decision that counts, made under `list`, changed anything
    /// under `root`.
    fn is_known_under(&self, list: &DecisionId, root: &Root) -> bool;

    /// The part of the change of the list `decision` that is for `root`.
    fn beside(&self, root: &Root, decision: &DecisionId) -> Option<&Beside>;

    /// The permitted entries that carry a decided removal of `key`, under any
    /// root of anybody.
    fn key_removals(&self, key: &PublicKey) -> Vec<EntryId>;

    /// What everything under `root` rests on.
    fn footing(&self, root: &Root) -> Footing;

    /// Whether something permitted names `key` as a signer under `root`: a
    /// node list of the owner, an acts-for statement or a grant of its node, a
    /// grant to a principal that lists it, or a lending the owner accepted,
    /// which names the lent node and the lender's voters.
    fn is_named(&self, root: &Root, key: &PublicKey) -> bool;

    /// The borrower's halves of a lending.
    fn acceptances_of(&self, lending: &EntryId) -> Vec<EntryId>;

    fn removals_of(&self, statement: &EntryId) -> Vec<EntryId>;

    /// The entries of `key` under `root` that are removals and not permitted,
    /// or that may be removals and are not in their chain.
    fn waiting(&self, root: &Root, key: &PublicKey) -> Vec<EntryId>;

    /// What `signer` said of `chain` as a voter of `list` from the number `from`
    /// on, as far as the first head at `to` or later. These are the heads that
    /// its receipts for this list name in turn, those with a number below `end`
    /// alone, without those that go no further than an earlier one.
    fn words(&self, said: &Said, end: Option<Sequence>) -> Vec<ChainHead>;

    /// The receipts that name a head for `chain` at `number` or later.
    fn receipts_from(&self, chain: &ChainId, number: Sequence) -> Vec<EntryId>;

    /// The receipts in the chain of `signer` that name `removal`.
    fn namings(&self, signer: &ChainId, removal: &EntryId) -> Vec<EntryId>;

    /// The first entry in the chain of `key` under `root` whose content this
    /// node does not know.
    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId>;

    /// The newest version of `record` that a permitted entry carries and that
    /// counts.
    fn newest_version(&self, record: &RecordId) -> Option<RecordVersion>;

    /// The permitted entries that carry `version` of `record`.
    fn carriers(&self, record: &RecordId, version: RecordVersion) -> Vec<EntryId>;
}

/// What is asked of the words of one signer.
#[derive(Debug, Clone, Copy)]
pub struct Said {
    pub signer: ChainId,
    pub chain: ChainId,
    pub list: DecisionId,
    pub from: Sequence,
    pub to: Sequence,
}

/// A principal and the line of its lists that this node holds, by name.
pub struct Owner<'a> {
    pub id: PrincipalId,
    lists: Vec<(DecisionId, &'a NodeList)>,
}

impl<'a> Owner<'a> {
    /// The list with this name, or what a node that lacks it waits for.
    fn list(&self, name: &DecisionId) -> Result<&'a NodeList, Verdict> {
        self.lists
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, nodes)| *nodes)
            .ok_or(Verdict::Pending(Awaiting::List(*name)))
    }

    /// The members of every list. A node is there once for each list that
    /// names it.
    pub fn members(&self) -> impl Iterator<Item = &'a Member> {
        self.lists.iter().flat_map(|(_, nodes)| nodes.members())
    }

    pub fn voters(&self) -> impl Iterator<Item = &'a Member> {
        self.members().filter(|member| member.roles.votes())
    }

    /// Whether any list names `key`, whatever its role.
    fn lists_key(&self, key: &PublicKey) -> bool {
        self.members().any(|member| member.key == *key)
    }

    /// The lists up to the last one that names `key`.
    fn up_to_the_last_with(&self, key: &PublicKey) -> &[(DecisionId, &'a NodeList)] {
        let last = self
            .lists
            .iter()
            .rposition(|(_, nodes)| nodes.members().iter().any(|member| member.key == *key));
        last.and_then(|last| self.lists.get(..=last))
            .unwrap_or_default()
    }

    /// Whether `key` is the key of a voter on any list.
    fn votes(&self, key: &PublicKey) -> bool {
        self.voters().any(|member| member.key == *key)
    }
}

/// Whether `key` is the key of `node` on `nodes`.
pub fn designated_as(nodes: &NodeList, node: &NodeId, key: &PublicKey) -> bool {
    nodes.member(node).is_some_and(|member| member.key == *key)
}

/// The principal `id`, or the founding the node must hold first.
pub fn principal<'a, V: View>(view: &'a V, id: &PrincipalId) -> Result<Owner<'a>, Awaiting> {
    let lists = view.lists(id);
    if lists.is_empty() {
        Err(Awaiting::Founding(Root::Principal(*id)))
    } else {
        Ok(Owner { id: *id, lists })
    }
}

/// The owner of `root`, or the founding the node must hold first.
pub fn owner<'a, V: View>(view: &'a V, root: &Root) -> Result<Owner<'a>, Awaiting> {
    let id = match root {
        Root::Principal(id) => *id,
        Root::Thing(_) => match view.founding(root).map(|founding| &founding.body) {
            Some(Body::Read(Content::FoundThing(founding))) => founding.owner,
            _ => return Err(Awaiting::Founding(*root)),
        },
    };
    principal(view, &id)
}

/// The proof a change carries that it was decided, where it needs one. Which
/// change of its record it follows is not asked: the voters did.
fn agreed(kept: &Kept, change: &Change, owner: &Owner<'_>) -> Result<(), Verdict> {
    let root = &kept.root;
    let Some(strict) = change.authority.decision() else {
        return Ok(());
    };
    let nodes = owner.list(&strict.backing.under)?;
    let motion = Motion::of(change);
    let following = Following {
        owner: owner.id,
        root: *root,
        last: strict.last,
    };
    let ready = motion.verify_ready(&following, nodes);
    prove(kept, &strict.backing, nodes, || {
        (owner.id, strict.leaf(*root, motion))
    })?;
    ready.map_err(|refused| Verdict::Refused(Refusal::NotReady(refused)))
}

/// Whether a majority of the list that it names decided what `decided` says of
/// `root`. The proof is all that is asked, so whoever may sign here carries it.
///
/// Whether the decision counts is asked later, by its place on the line.
fn permit_decided(kept: &Kept, decided: &Decided, owner: &Owner<'_>) -> Result<(), Verdict> {
    let root = &kept.root;
    let is_of_the_list = matches!(decided.leaf.act, Act::List(_));
    if decided.owner != owner.id
        || decided.leaf.root != *root
        || is_of_the_list && *root != Root::Principal(owner.id)
    {
        return Err(Verdict::Refused(Refusal::Misplaced));
    }
    if let Act::Unknown(unknown) = &decided.leaf.act {
        return Err(Verdict::Pending(Awaiting::Reader(
            unknown.kind().to_owned(),
        )));
    }
    let nodes = owner.list(&decided.backing.under)?;
    prove(kept, &decided.backing, nodes, || {
        (decided.owner, decided.leaf.clone())
    })
}

/// Checks the votes that `kept` carries, once. `nodes` is the list that the
/// decision is made under, and `says` the owner with what was decided.
fn prove(
    kept: &Kept,
    backing: &Backing,
    nodes: &NodeList,
    says: impl FnOnce() -> (PrincipalId, Leaf),
) -> Result<(), Verdict> {
    if kept.proven.get().is_some() {
        return Ok(());
    }
    let (owner, leaf) = says();
    let decision = backing
        .verify(owner, &leaf, nodes)
        .map_err(|refused| Verdict::Refused(Refusal::NoMajority(refused)))?;
    kept.decision.get_or_init(|| decision);
    kept.proven.get_or_init(|| ());
    Ok(())
}

/// Whether `kept` links to the start of its chain, given what else does. It
/// reads headers and nothing else.
pub fn link<V: View>(view: &V, kept: &Kept) -> Result<(), Verdict> {
    if kept.rules != RuleSet::CURRENT {
        return Err(Verdict::Pending(Awaiting::Rules(kept.rules)));
    }
    let Some(before) = &kept.before else {
        return Ok(());
    };
    let previous = view.kept(before);
    if previous.is_some_and(|previous| {
        previous.chain != kept.chain || previous.number.next() != Some(kept.number)
    }) {
        return Err(Verdict::Refused(Refusal::BrokenLink));
    }
    if previous.is_some() && view.is_linked(before) {
        Ok(())
    } else {
        Err(Verdict::Pending(Awaiting::Predecessor {
            chain: kept.chain,
            number: kept.number.previous().unwrap_or(Sequence::FIRST),
        }))
    }
}

/// What permission says of a linked entry.
pub enum Admission {
    /// Nothing permitted names its signer, so it is not in its chain.
    Unnamed(Verdict),
    /// It is in its chain, and its signer may say what it says.
    Permitted,
    /// It is in its chain. The verdict is [`Verdict::Withheld`] when the
    /// node does not hold what it says.
    Not(Verdict),
}

/// Judges what a linked entry says, given what else is permitted.
pub fn admit<V: View>(view: &V, kept: &Kept) -> Admission {
    let said = permit(view, kept);
    let named =
        view.is_named(&kept.root, &kept.key) || said.is_ok() && introduces_its_signer(view, kept);
    match said {
        Ok(()) if named => Admission::Permitted,
        Err(verdict) if named => Admission::Not(verdict),
        // NOTE(ts): the reason its content gives says more than the want of
        // a name.
        Err(verdict) if verdict != Verdict::Withheld => Admission::Unnamed(verdict),
        _ => Admission::Unnamed(Verdict::Pending(match owner(view, &kept.root) {
            Ok(_) => Awaiting::Naming(NodeId::of_first_key(&kept.key)),
            Err(awaiting) => awaiting,
        })),
    }
}

/// Whether a permitted entry needs nothing else to name its signer. A
/// founding is signed before anything under its root is. A lender speaks
/// under a root that is not its own, and its founding names who signs. A
/// decision that changes the list may be carried by a node that it adds.
///
/// Such an entry names nobody for the rest of its chain. A lending does so
/// once the borrower accepts it.
fn introduces_its_signer<V: View>(view: &V, kept: &Kept) -> bool {
    let lends = |statement: &Statement| matches!(statement, Statement::Lending(_));
    match &kept.body {
        Body::Read(Content::FoundPrincipal(_) | Content::FoundThing(_)) => true,
        Body::Read(Content::Decided(_)) => kept.list().is_some(),
        Body::Read(Content::Statement(statement)) => match &**statement {
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                view.kept(&removed)
                    .and_then(Kept::statement)
                    .is_some_and(lends)
            }
            statement => lends(statement),
        },
        _ => false,
    }
}

/// Whether the signer of `kept` may say what it says.
fn permit<V: View>(view: &V, kept: &Kept) -> Result<(), Verdict> {
    match &kept.body {
        Body::Withheld => Err(Verdict::Withheld),
        Body::Unread(kind) => Err(Verdict::Pending(Awaiting::Reader(kind.clone()))),
        Body::Malformed(malformed) => Err(Verdict::Refused(Refusal::Malformed(malformed.clone()))),
        Body::Read(content) => permit_content(view, kept, content),
    }
}

/// Whether a change is one a node of any build reads alike: it names each
/// package at one major, and a control type it knows is in its form.
fn in_shape(change: &Change) -> Result<(), Malformed> {
    if !change.is_at_one_level() {
        return Err(Malformed::Invalid(
            "a change names each package at one major",
        ));
    }
    Control::of(change).map(|_| ())
}

fn permit_content<V: View>(view: &V, kept: &Kept, content: &Content) -> Result<(), Verdict> {
    let key = &kept.key;
    // NOTE(ts): asked before anything else is read, so a change out of
    // shape is refused whatever the node holds.
    if let Content::Change(change) = content
        && let Err(malformed) = in_shape(change)
    {
        return Err(Verdict::Refused(Refusal::Malformed(malformed)));
    }
    let found = match content {
        Content::FoundPrincipal(_) => return Ok(()),
        Content::FoundThing(founding) => owner(view, &Root::Principal(founding.owner)),
        _ => owner(view, &kept.root),
    };
    let owner = found.map_err(Verdict::Pending)?;
    let allowed = |allowed: bool, refusal: Refusal| {
        if allowed {
            Ok(())
        } else {
            Err(Verdict::Refused(refusal))
        }
    };
    match content {
        Content::FoundPrincipal(_) => Ok(()),
        // NOTE(ts): a founding names no statement and no list, so a node that
        // any list designates may say it. Whether it said so while it was on
        // the list is asked by what the thing rests on.
        Content::FoundThing(_) => allowed(owner.lists_key(key), Refusal::NotOnAnyList),
        Content::Decided(decided) => permit_decided(kept, decided, &owner),
        Content::Receipt(receipt) if receipt.owner != owner.id => {
            Err(Verdict::Refused(Refusal::NotAReceiptSigner))
        }
        Content::Receipt(receipt) => allowed(
            owner
                .list(&receipt.list)?
                .member(&receipt.signer)
                .is_some_and(|member| member.key == *key && member.roles.signs_receipts()),
            Refusal::NotAReceiptSigner,
        ),
        Content::Statement(statement) => permit_statement(view, kept, statement, &owner),
        Content::FinishedTransactions(finished) => allowed(
            owner
                .members()
                .any(|member| member.node == finished.writer && member.key == *key),
            Refusal::NotOnAnyList,
        ),
        Content::Change(change) => {
            permit_change(view, kept, change, &owner)?;
            agreed(kept, change, &owner)
        }
    }
}

/// Whether the signer of a statement may state it under the root.
fn permit_statement<V: View>(
    view: &V,
    kept: &Kept,
    statement: &Statement,
    owner: &Owner<'_>,
) -> Result<(), Verdict> {
    let (key, root) = (&kept.key, &kept.root);
    // NOTE(ts): a statement for a principal is signed by one of its voters.
    // A node that only signs receipts speaks for nobody. A statement names no
    // list, so a voter of any list may sign one until its key is removed.
    let signed_by = |principal: &Owner<'_>| {
        if principal.votes(key) {
            Ok(())
        } else {
            Err(Verdict::Refused(Refusal::NotTheirStatement))
        }
    };
    match statement {
        // NOTE(ts): a node id is the hash of the node's first key, so a
        // first key proves its own statement. A later key needs the
        // handover that key replacement builds.
        Statement::NodeKey(stated) => {
            if stated.key == *key && NodeId::of_first_key(key) == stated.node {
                Ok(())
            } else {
                Err(Verdict::Unjudged(Missing::KeyReplacement))
            }
        }
        Statement::ActsFor(acts) if acts.principal != owner.id => {
            Err(Verdict::Refused(Refusal::Misplaced))
        }
        Statement::ActsFor(_) | Statement::Grant(_) => signed_by(owner),
        Statement::Lending(lending) if lending.borrower != owner.id => {
            Err(Verdict::Refused(Refusal::Misplaced))
        }
        Statement::Lending(lending) => {
            let lender = principal(view, &lending.lender).map_err(Verdict::Pending)?;
            signed_by(&lender)?;
            if lender.members().any(|member| member.node == lending.node) {
                Ok(())
            } else {
                Err(Verdict::Refused(Refusal::NotTheirNode))
            }
        }
        // NOTE(ts): the signer is checked before the lending is read, so a
        // node that is not the borrower's learns nothing by asking.
        Statement::LendingAccepted(accepted) => {
            signed_by(owner)?;
            match named(view, &accepted.lending, root)? {
                Statement::Lending(_) => Ok(()),
                _ => Err(Verdict::Refused(Refusal::NotAStatement)),
            }
        }
        Statement::Removal(removal) => {
            let Removed::Statement(removed) = removal.removes;
            match named(view, &removed, root)? {
                // NOTE(ts): retiring a key says more than withdrawing a
                // statement, and key replacement decides what.
                Statement::NodeKey(_) => Err(Verdict::Unjudged(Missing::KeyReplacement)),
                // NOTE(ts): a removal is never withdrawn. A write it cut
                // would stand again.
                Statement::Removal(_) => Err(Verdict::Refused(Refusal::NotAStatement)),
                removed => signed_by(&speaker(view, removed, owner).map_err(Verdict::Pending)?),
            }
        }
    }
}

/// The statement `id`, when it is permitted under `root`.
/// Otherwise the verdict of an entry that rests on it.
fn named<'a, V: View>(view: &'a V, id: &EntryId, root: &Root) -> Result<&'a Statement, Verdict> {
    let waiting = Verdict::Pending(Awaiting::Statement(*id));
    let Some(kept) = view.kept(id) else {
        return Err(waiting);
    };
    if kept.root != *root {
        return Err(Verdict::Refused(Refusal::NotAStatement));
    }
    if !view.is_permitted(id) {
        return Err(waiting);
    }
    match &kept.body {
        Body::Read(Content::Statement(statement)) => Ok(statement),
        Body::Read(_) => Err(Verdict::Refused(Refusal::NotAStatement)),
        Body::Withheld | Body::Unread(_) | Body::Malformed(_) => Err(waiting),
    }
}

/// The principal a statement speaks for, under a root of `owner`. Its voters
/// and nobody else remove the statement.
///
/// Permission asks this of a removal, and a receipt signer asks it to know
/// whose removals to name. So a new kind of statement answers here for both.
pub const fn speaks_for(statement: &Statement, owner: PrincipalId) -> PrincipalId {
    match statement {
        Statement::Lending(lending) => lending.lender,
        Statement::Grant(_)
        | Statement::ActsFor(_)
        | Statement::LendingAccepted(_)
        | Statement::Removal(_)
        | Statement::NodeKey(_) => owner,
    }
}

/// The principal a statement speaks for, with its lists.
fn speaker<'a, V: View>(
    view: &'a V,
    statement: &Statement,
    owner: &Owner<'_>,
) -> Result<Owner<'a>, Awaiting> {
    principal(view, &speaks_for(statement, owner.id))
}

/// Whether this node can judge the right of `kept`: it is permitted, or no
/// arrival can ever permit it. A receipt covers nothing else.
///
/// The answer is no unless the permission rules settled it. So it is no for an
/// entry whose content the node lacks, for one that waits for anything its
/// right rests on, and for one that this build does not judge. A new kind of
/// right is asked for in those rules, and needs nothing here.
pub fn is_judged<V: View>(view: &V, kept: &Kept) -> bool {
    obstacle(view, kept).is_none()
}

/// What keeps this node from judging the right of `kept`. `None` when
/// [`is_judged`].
///
/// Where the right rests on a statement that waits as well, the answer is what
/// the last of them waits for, or the place in its chain that the first of
/// them lacks. A statement that is refused for good settles the right whether
/// or not those before it have their places.
pub fn obstacle<V: View>(view: &V, kept: &Kept) -> Option<StoppedBy> {
    if view.is_permitted(&kept.id) {
        return None;
    }
    let mut at = kept;
    let mut unlinked = None;
    loop {
        let verdict = match admit(view, at) {
            Admission::Permitted => None,
            Admission::Not(verdict) | Admission::Unnamed(verdict) => Some(verdict),
        };
        // A statement that is refused for good permits nothing.
        if matches!(&verdict, Some(Verdict::Refused(refusal)) if refusal.is_for_good()) {
            return None;
        }
        if unlinked.is_none()
            && let Err(Verdict::Pending(awaiting)) = link(view, at)
        {
            unlinked = Some(StoppedBy::Awaiting(awaiting));
        }
        if let Some(Verdict::Pending(Awaiting::Statement(on))) = &verdict
            && let Some(statement) = view.kept(on)
        {
            at = statement;
            continue;
        }
        return Some(unlinked.unwrap_or_else(|| match verdict {
            Some(Verdict::Pending(awaiting)) => StoppedBy::Awaiting(awaiting),
            Some(Verdict::Unjudged(missing)) => StoppedBy::Unjudged(missing),
            Some(Verdict::Refused(refusal)) => match (&refusal, &at.body) {
                (Refusal::NoAcceptance, Body::Read(Content::Change(change))) => {
                    rests_on(change).map_or(StoppedBy::Refused(refusal), |lending| {
                        StoppedBy::Acceptance(*lending)
                    })
                }
                _ => StoppedBy::Refused(refusal),
            },
            Some(Verdict::Withheld) => StoppedBy::Awaiting(Awaiting::Content(at.id)),
            // It has no place in its chain, and no arrival gives it one.
            _ => StoppedBy::Awaiting(Awaiting::Statement(at.id)),
        }));
    }
}

/// Whether the writer of a change may make it under the root: who it is, and
/// whether the statement it names covers the change. Whether that statement
/// is in force is asked later, of a permitted change.
fn permit_change<V: View>(
    view: &V,
    kept: &Kept,
    change: &Change,
    owner: &Owner<'_>,
) -> Result<(), Verdict> {
    let (key, root) = (&kept.key, &kept.root);
    let refused = |refusal: Refusal| Err(Verdict::Refused(refusal));
    let covers = |grant: &Grant| {
        if grant.allows(Access::Write, &change.ty, &change.subject) {
            Ok(())
        } else {
            refused(Refusal::OutsideGrant)
        }
    };
    match &change.by {
        ActsBy::Designation(_) if change.made_for != owner.id => refused(Refusal::NamesNoGrant),
        ActsBy::Designation(list) => {
            if designated_as(owner.list(list)?, &change.writer, key) {
                Ok(())
            } else {
                refused(Refusal::NotDesignated)
            }
        }
        ActsBy::Grant { grant, list } => {
            let theirs = principal(view, &change.made_for).map_err(Verdict::Pending)?;
            if !designated_as(theirs.list(list)?, &change.writer, key) {
                return refused(Refusal::NotDesignated);
            }
            match named(view, grant, root)? {
                Statement::Grant(grant) => {
                    if grant.holder != Holder::Principal(change.made_for) {
                        return refused(Refusal::NotTheStatedActor);
                    }
                    covers(grant)
                }
                _ => refused(Refusal::NotAStatement),
            }
        }
        ActsBy::Statement(id) => {
            // NOTE(ts): the first check asks for a statement that this key
            // signs for the writer. A node id is the hash of the node's
            // first key, so the key answers for itself until a key is
            // replaced.
            if NodeId::of_first_key(key) != change.writer
                && !owner
                    .members()
                    .any(|member| member.node == change.writer && member.key == *key)
            {
                return Err(Verdict::Unjudged(Missing::KeyReplacement));
            }
            let actor = |node: NodeId, principal: PrincipalId| {
                if node == change.writer && principal == change.made_for {
                    Ok(())
                } else {
                    refused(Refusal::NotTheStatedActor)
                }
            };
            match named(view, id, root)? {
                Statement::ActsFor(acts) => actor(acts.node, acts.principal),
                Statement::Grant(grant) => {
                    // A principal's grant is used by its designated nodes,
                    // which name their designation beside it.
                    let Holder::Node(holder) = grant.holder else {
                        return refused(Refusal::NotAStatement);
                    };
                    actor(holder, owner.id)?;
                    covers(grant)
                }
                Statement::Lending(lending) => {
                    actor(lending.node, lending.borrower)?;
                    // NOTE(ts): the lender's half alone lets the node act
                    // for nobody. The write is kept, and waits for the
                    // borrower's half.
                    if view.acceptances_of(id).is_empty() {
                        refused(Refusal::NoAcceptance)
                    } else {
                        Ok(())
                    }
                }
                Statement::NodeKey(_) | Statement::LendingAccepted(_) | Statement::Removal(_) => {
                    refused(Refusal::NotAStatement)
                }
            }
        }
    }
}

/// Whether a later receipt can change what receipts said of an entry's time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dating {
    /// The judgment read no receipt.
    #[default]
    Unread,
    /// A receipt decided it. Only the loss of that receipt, by a fork of its
    /// signer's chain, or what its signer named before it changes that.
    Settled,
    /// Receipts dated after this end cover the entry. One dated no later can
    /// still save it.
    Late(WallTime),
    Open,
}

/// Whose entries could change an answer by what they say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rests {
    /// The voters of the root's owner: by a removal, by an acceptance, or by
    /// a receipt that decides a fork, finishes work or names a removal.
    voters: bool,
    /// The receipt signers of the root's owner, by a receipt that dates the
    /// entry.
    signers: bool,
    /// The voters of this lender, by a removal.
    lender: Option<PrincipalId>,
}

impl Rests {
    const NOBODY: Self = Self {
        voters: false,
        signers: false,
        lender: None,
    };
    const VOTERS: Self = Self {
        voters: true,
        ..Self::NOBODY
    };
    const SIGNERS: Self = Self {
        signers: true,
        ..Self::NOBODY
    };

    fn or(self, other: Self) -> Self {
        Self {
            voters: self.voters || other.voters,
            signers: self.signers || other.signers,
            lender: self.lender.or(other.lender),
        }
    }
}

/// What a permitted entry's judgment read of the clock and of receipts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    /// The moments at which the answer can change: it differs between a
    /// clock before one of them and a clock at or after it.
    pub wakes: Vec<u64>,
    pub dating: Dating,
    /// Each time it asked whether a signer knew of a removal: the signer's
    /// chain, the removal, and the number up to which the chain was read.
    pub knew: Vec<(ChainId, EntryId, Sequence)>,
}

impl Reads {
    fn dated(&mut self, dating: Dating) {
        self.dating = self.dating.max(dating);
    }

    /// Adds what another part of the same judgment read.
    pub(crate) fn join(&mut self, other: Self) {
        self.dated(other.dating);
        self.wakes.extend(other.wakes);
        self.knew.extend(other.knew);
    }
}

/// How one kept entry stands, with what its judgment read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    /// The answer, before [`answer`] says whether an entry the node holds as
    /// a header could change it.
    pub standing: Standing,
    pub reads: Reads,
    rests: Rests,
}

impl Judged {
    pub(crate) fn of(in_chain: bool, verdict: Verdict) -> Self {
        Self {
            standing: Standing {
                in_chain,
                verdict,
                provisional: false,
                lacks: None,
            },
            reads: Reads::default(),
            rests: Rests::NOBODY,
        }
    }
}

/// The standing in `judged`, with the entry whose content could change it.
///
/// A lent write waits for that content when it may be the acceptance it
/// needs. An accepted entry is provisional while the content could take it
/// back, until a receipt of a voter covers the entry.
pub fn answer<V: View>(view: &V, kept: &Kept, judged: &Judged) -> Standing {
    let mut standing = judged.standing.clone();
    let mut rests = judged.rests;
    match &standing.verdict {
        Verdict::Refused(Refusal::NoAcceptance) => rests.voters = true,
        Verdict::Accepted | Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_) => {}
        _ => return standing,
    }
    let Ok(owner) = owner(view, &kept.root) else {
        return standing;
    };
    let hidden = |of: &Owner<'_>, counts: fn(Roles) -> bool| {
        of.members()
            .filter(|member| counts(member.roles))
            .find_map(|member| view.hidden_in(&kept.root, &member.key))
    };
    // NOTE(ts): every voter signs receipts, so the signers include them.
    standing.lacks = if rests.signers {
        hidden(&owner, Roles::signs_receipts)
    } else if rests.voters {
        hidden(&owner, Roles::votes)
    } else {
        None
    }
    .or_else(|| hidden(&principal(view, &rests.lender?).ok()?, Roles::votes))
    .or_else(|| match standing.verdict {
        // NOTE(ts): past a fork an entry stands by the word of the voters,
        // also when it rests on no statement.
        Verdict::Accepted => awaited(view, kept, &owner).or_else(|| {
            waiting(view, &kept.root, &owner)
                .filter(|header| rests.voters && header.is_hidden())
                .find_map(|header| before_it_links(view, header))
        }),
        _ => None,
    });
    let Some(lacked) = standing.lacks else {
        return standing;
    };
    match standing.verdict {
        Verdict::Refused(_) => standing.verdict = Verdict::Pending(Awaiting::Content(lacked)),
        Verdict::Accepted if !standing.provisional => {
            standing.provisional = !in_force_over(view, kept)
                .any(|(signed, receipt)| is_by_a_voter(&owner, signed, receipt));
        }
        _ => {}
    }
    standing
}

/// The entry that a removal held here waits for, when that removal could
/// withdraw what `kept` rests on once the entry arrives. A header that waits
/// may be such a removal.
fn awaited<V: View>(view: &V, kept: &Kept, owner: &Owner<'_>) -> Option<EntryId> {
    let Body::Read(Content::Change(change)) = &kept.body else {
        return None;
    };
    let under = rests_on(change)?;
    let statement = view.kept(under)?.statement()?;
    // The voters that may remove the statement itself.
    let speakers = speaker(view, statement, owner).ok()?;
    let of_the_statement = waiting(view, &kept.root, &speakers)
        .filter(|removal| removal.is_hidden() || removal.removes().as_ref() == Some(under))
        .find_map(|removal| before_it_links(view, removal));
    if of_the_statement.is_some() || !matches!(statement, Statement::Lending(_)) {
        return of_the_statement;
    }
    waiting(view, &kept.root, owner).find_map(|removal| {
        if removal.is_hidden() {
            before_it_links(view, removal)
        } else {
            before_it_ends(view, removal, under, owner)
        }
    })
}

/// The removals of the voters of `of` that wait for an entry, and the headers
/// that do.
fn waiting<'a, V: View>(
    view: &'a V,
    root: &'a Root,
    of: &Owner<'a>,
) -> impl Iterator<Item = &'a Kept> {
    of.voters()
        .flat_map(|member| view.waiting(root, &member.key))
        .filter_map(|id| view.kept(&id))
}

/// The entry that `removal`, signed by a voter of the borrower, waits for,
/// when it may remove an acceptance of `lending`.
fn before_it_ends<V: View>(
    view: &V,
    removal: &Kept,
    lending: &EntryId,
    owner: &Owner<'_>,
) -> Option<EntryId> {
    let removed = removal.removes()?;
    let unlinked = |kept: &Kept| (!view.is_linked(&kept.id)).then(|| before_it_links(view, kept));
    // It never links, so it never says anything.
    let removal_waits = unlinked(removal);
    if removal_waits == Some(None) {
        return None;
    }
    let Some(half) = view.kept(&removed) else {
        return removal_waits.flatten().or(Some(removed));
    };
    if half.root != removal.root || !owner.votes(&half.key) {
        return None;
    }
    let accepts = matches!(
        half.statement(),
        Some(Statement::LendingAccepted(accepted)) if accepted.lending == *lending
    );
    if !accepts && !half.is_hidden() {
        return None;
    }
    let half_waits = unlinked(half);
    if half_waits == Some(None) {
        return None;
    }
    removal_waits.or(half_waits).flatten()
}

/// The first entry that is missing before an unlinked `kept`. `None` when
/// `kept` is linked, or when no arrival links it.
fn before_it_links<V: View>(view: &V, kept: &Kept) -> Option<EntryId> {
    if view.is_linked(&kept.id) {
        return None;
    }
    let mut at = kept;
    loop {
        // NOTE(ts): an entry under rules this build does not apply. A later
        // build may link it.
        if at.rules != RuleSet::CURRENT {
            return Some(at.id);
        }
        let before = at.before?;
        let Some(previous) = view.kept(&before) else {
            return Some(before);
        };
        if previous.chain != at.chain || previous.number.next() != Some(at.number) {
            return None;
        }
        at = previous;
    }
}

/// The statement a change is written under. `None` for a designated node of
/// the root's owner, which rests on nothing.
pub const fn rests_on(change: &Change) -> Option<&EntryId> {
    match &change.by {
        ActsBy::Designation(_) => None,
        ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => Some(id),
    }
}

/// Whether a statement allowed an entry at its point in its chain.
#[derive(Debug, Clone, Copy)]
pub struct Force {
    /// Why it did not. `None` when it did.
    pub lapse: Option<Lapse>,
    /// It did by this node's clock, or while an entry a removal names is not
    /// held.
    provisional: bool,
    /// Whose entries could change the answer. Nobody's when it is final.
    rests: Rests,
}

impl Force {
    const FINAL: Self = Self {
        lapse: None,
        provisional: false,
        rests: Rests::NOBODY,
    };

    const fn lapsed(lapse: Lapse, rests: Rests) -> Self {
        Self {
            lapse: Some(lapse),
            provisional: false,
            rests,
        }
    }

    /// Whether it did, and nothing changes that.
    pub fn is_final(&self) -> bool {
        self.lapse.is_none() && !self.provisional && self.rests == Rests::NOBODY
    }

    /// Whether it is a lapse that no arrival undoes.
    fn is_cut_for_good(&self) -> bool {
        self.lapse.is_some() && self.rests == Rests::NOBODY
    }

    /// The force of an entry that needs both. Of two lapses, one that nothing
    /// could change is the answer.
    fn and(self, other: Self) -> Self {
        match (self.lapse, other.lapse) {
            (Some(_), None) => self,
            (None, Some(_)) => other,
            (Some(_), Some(_)) if self.is_cut_for_good() => self,
            (Some(_), Some(_)) if other.is_cut_for_good() => other,
            _ => Self {
                lapse: self.lapse,
                provisional: self.provisional || other.provisional,
                rests: self.rests.or(other.rests),
            },
        }
    }
}

/// How `kept` stands, whether or not the view holds it.
pub fn judge<V: View>(view: &V, kept: &Kept, now: WallTime) -> Judged {
    if let Err(verdict) = link(view, kept) {
        return Judged::of(false, verdict);
    }
    match admit(view, kept) {
        Admission::Unnamed(verdict) => Judged::of(false, verdict),
        Admission::Permitted | Admission::Not(Verdict::Withheld) => judge_force(view, kept, now),
        Admission::Not(verdict) => Judged::of(true, verdict),
    }
}

/// How an entry in its chain stands that is permitted, or is a header alone.
pub fn judge_force<V: View>(view: &V, kept: &Kept, now: WallTime) -> Judged {
    let waits = |on| Judged::of(true, Verdict::Pending(Awaiting::Decisions(on)));
    match place_of(view, kept) {
        DecisionPlace::InForce => {}
        DecisionPlace::Unknown(on) => return waits(on),
        DecisionPlace::OffTheLine => {
            return Judged::of(true, Verdict::Refused(Refusal::OffTheLine));
        }
    }
    // NOTE(ts): asked of the founding itself, so that a node knows of its own
    // one before it writes it.
    let rests_on = match &kept.body {
        // NOTE(ts): what the voters decided of a list or a key says why a thing
        // has no effect, so it does not rest on the thing.
        Body::Read(Content::Decided(_)) => Footing::Sound,
        _ if kept.founds.is_some() => footing_of(view, kept),
        _ => view.footing(&kept.root),
    };
    match rests_on {
        Footing::Sound => {}
        // NOTE(ts): a node asks this of its own entry before it is there, and a
        // decided change is its own proof.
        Footing::Waits(_) if shows_its_thing(view, kept) => {}
        Footing::Waits(on) => return waits(on),
        Footing::Cut(removal) => {
            return Judged::of(true, Verdict::NotInForce(Lapse::KeyRemoved { removal }));
        }
    }
    if is_outdated_copy(view, kept) {
        return Judged::of(true, Verdict::Refused(Refusal::StaleRecordVersion));
    }
    // NOTE(ts): what the voters decided stands on their votes, whoever carries
    // it. A key that removes itself could not show its own removal otherwise.
    let kept_by_the_cut = match &kept.body {
        Body::Read(Content::Decided(_)) => KeyCut::Before,
        _ => key_cut(view, kept),
    };
    match kept_by_the_cut {
        KeyCut::After(removal) => {
            return Judged::of(true, Verdict::NotInForce(Lapse::KeyRemoved { removal }));
        }
        KeyCut::Waits(on) => return waits(on),
        KeyCut::Before | KeyCut::Unknown => {}
    }
    let past_fork = is_past_fork(view, kept);
    if past_fork && !covered(view, kept) {
        let verdict = if view.has_twin(kept) {
            Verdict::Forked(Fork {
                key: kept.key,
                chain: kept.chain,
                number: kept.number,
            })
        } else {
            Verdict::Held
        };
        let mut judged = Judged::of(true, verdict);
        judged.rests.voters = true;
        return judged;
    }
    let mut judged = Judged::of(
        true,
        if kept.is_full() {
            Verdict::Accepted
        } else {
            Verdict::Withheld
        },
    );
    judged.rests.voters = past_fork;
    judged.standing.provisional = kept_by_the_cut == KeyCut::Unknown;
    let Body::Read(Content::Change(change)) = &kept.body else {
        return judged;
    };
    let force = force_of(view, kept, change, now, &mut judged.reads);
    judged.standing.provisional |= force.provisional;
    match force.lapse {
        None => judged.rests = judged.rests.or(force.rests),
        Some(lapse) => {
            judged.standing.verdict = Verdict::NotInForce(lapse);
            judged.rests = force.rests;
        }
    }
    judged.reads.wakes.sort_unstable();
    judged.reads.wakes.dedup();
    judged.reads.knew.sort_unstable();
    judged.reads.knew.dedup();
    judged
}

/// Whether `kept` carries a decision again that a later version of its record
/// has replaced. The first entry that carried it stays, as the record's
/// history. Two entries that carry two motions at one version both stay,
/// since together they show that some voter broke the rules.
fn is_outdated_copy<V: View>(view: &V, kept: &Kept) -> bool {
    let Body::Read(Content::Change(change)) = &kept.body else {
        return false;
    };
    let Some(Strict {
        version: record, ..
    }) = change.authority.decision()
    else {
        return false;
    };
    let id = RecordId::new(kept.root, &change.ty, &change.subject);
    if view
        .newest_version(&id)
        .is_none_or(|newest| newest <= *record)
    {
        return false;
    }
    let motion = change.motion_hash();
    view.carriers(&id, *record)
        .iter()
        .filter_map(|carrier| view.kept(carrier))
        .filter(|carrier| (carrier.number, carrier.id) < (kept.number, kept.id))
        .filter(|carrier| place_of(view, carrier) == DecisionPlace::InForce)
        .any(|carrier| {
            matches!(
                &carrier.body,
                Body::Read(Content::Change(change)) if change.motion_hash() == motion
            )
        })
}

/// Where the decision that `kept` carries lies. An entry that carries none is
/// asked for none.
fn place_of<V: View>(view: &V, kept: &Kept) -> DecisionPlace {
    if kept.backing().is_none() {
        return DecisionPlace::InForce;
    }
    owner(view, &kept.root)
        .ok()
        .and_then(|owner| kept.decision(owner.id))
        .map_or(DecisionPlace::InForce, |decision| view.lies(&decision))
}

/// What everything under a root rests on: that the root was founded by a node
/// that might.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Footing {
    Sound,
    /// This change took the founder off the list, or removed its key. The node
    /// does not hold that the thing was there before.
    Waits(DecisionId),
    /// This entry carries the removal of the founder's key, and it cuts the
    /// founding.
    Cut(EntryId),
}

/// Whether the founding of `root` has an effect.
pub fn footing<V: View>(view: &V, root: &Root) -> Footing {
    view.founding(root)
        .map_or(Footing::Sound, |founding| footing_of(view, founding))
}

/// Whether `founding` has an effect.
///
/// A node founds things for its owner while the list names it. A founding
/// names no list. So once a change takes the founder off, a decision made
/// under a list before it has to show that the thing was there. The change
/// itself has a part for each thing that such a node founded.
fn footing_of<V: View>(view: &V, founding: &Kept) -> Footing {
    let Body::Read(Content::FoundThing(thing)) = &founding.body else {
        return Footing::Sound;
    };
    let Ok(owner) = principal(view, &thing.owner) else {
        return Footing::Sound;
    };
    match key_cut(view, founding) {
        KeyCut::After(removal) => return Footing::Cut(removal),
        KeyCut::Waits(on) => return Footing::Waits(on),
        KeyCut::Before | KeyCut::Unknown => {}
    }
    let up_to = owner.up_to_the_last_with(&founding.key);
    let Some((last, _)) = up_to.last() else {
        return Footing::Sound;
    };
    if up_to.len() == owner.lists.len() {
        return Footing::Sound;
    }
    let is_known = up_to
        .iter()
        .any(|(list, _)| view.is_known_under(list, &founding.root));
    match view.next_list(last) {
        Some(ended) if !is_known => Footing::Waits(ended),
        _ => Footing::Sound,
    }
}

/// Whether `kept` carries a decision that shows its thing to have been there
/// while the founder was on the list.
fn shows_its_thing<V: View>(view: &V, kept: &Kept) -> bool {
    let (Some(backing), Some(founding)) = (kept.backing(), view.founding(&kept.root)) else {
        return false;
    };
    matches!(key_cut(view, founding), KeyCut::Before | KeyCut::Unknown)
        && owner(view, &kept.root).is_ok_and(|owner| {
            owner
                .up_to_the_last_with(&founding.key)
                .iter()
                .any(|(list, _)| *list == backing.under)
        })
}

/// Where an entry lies against the decided removals of its key.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyCut {
    /// None cuts it.
    Before,
    /// One may, once the entry arrives that it names as the last.
    Unknown,
    /// One may. This node lacks its part for the root, or lacks whether it is
    /// below this change of the list.
    Waits(DecisionId),
    /// This one cuts it, and nothing gives it back.
    After(EntryId),
}

/// One decided removal of a key, as far as a root shows it.
struct Removing<'a> {
    decision: DecisionId,
    place: DecisionPlace,
    /// Its part for the root, with the first entry that carries it.
    here: Option<(EntryId, &'a KeyRemoval)>,
}

/// The decisions that remove `key` for the owner of `root` and that may count.
/// Each removes it under every root of that owner.
fn removing<'a, V: View>(view: &'a V, key: &PublicKey, root: &Root) -> Vec<Removing<'a>> {
    let ids = view.key_removals(key);
    if ids.is_empty() {
        return Vec::new();
    }
    let Ok(owner) = owner(view, root).map(|owner| owner.id) else {
        return Vec::new();
    };
    let mut found: BTreeMap<DecisionId, Option<(EntryId, &KeyRemoval)>> = BTreeMap::new();
    for kept in ids.iter().filter_map(|id| view.kept(id)) {
        let Body::Read(Content::Decided(decided)) = &kept.body else {
            continue;
        };
        if decided.owner != owner {
            continue;
        }
        if let (Some(decision), Some(removal)) = (kept.decision(owner), kept.key_removal()) {
            let here = found.entry(decision).or_default();
            if kept.root == *root && here.is_none() {
                *here = Some((kept.id, removal));
            }
        }
    }
    found
        .into_iter()
        .map(|(decision, here)| Removing {
            decision,
            place: view.lies(&decision),
            here,
        })
        .filter(|removing| removing.place != DecisionPlace::OffTheLine)
        .collect()
}

/// Whether a decided removal of its key cuts `kept`. It leaves what is up to
/// one of the last entries that it names, and with several each has to.
fn key_cut<V: View>(view: &V, kept: &Kept) -> KeyCut {
    let mut found = KeyCut::Before;
    for one in removing(view, &kept.key, &kept.root) {
        let mut of_this = KeyCut::Waits(one.decision);
        if let Some((id, removal)) = one.here {
            of_this = KeyCut::After(id);
            for last in removal.last() {
                match reach(view, Some(last), kept) {
                    Reach::On => {
                        of_this = KeyCut::Before;
                        break;
                    }
                    Reach::Unknown => of_this = KeyCut::Unknown,
                    Reach::Off => {}
                }
            }
        }
        if let (DecisionPlace::Unknown(on), KeyCut::After(_) | KeyCut::Waits(_)) =
            (one.place, of_this)
        {
            of_this = KeyCut::Waits(on);
        }
        match (of_this, found) {
            (KeyCut::After(_), _) => return of_this,
            (KeyCut::Waits(_), KeyCut::Before | KeyCut::Unknown)
            | (KeyCut::Unknown, KeyCut::Before) => found = of_this,
            _ => {}
        }
    }
    found
}

fn is_cut<V: View>(view: &V, kept: &Kept) -> bool {
    matches!(key_cut(view, kept), KeyCut::After(_))
}

/// Whether a decided removal of `key` counts under `root`, or may.
pub fn is_removed<V: View>(view: &V, key: &PublicKey, root: &Root) -> bool {
    !removing(view, key, root).is_empty()
}

/// The first number of the chain of `key` under `root` whose receipts count
/// toward no majority: that of its fork, or the one after what is left of a
/// removed key. `None` when all of them count.
///
/// Below its fork a chain is one line, so a last entry leaves everything up to
/// its own number. One that the node has not linked leaves nothing yet.
pub fn words_end<V: View>(view: &V, key: &PublicKey, root: &Root) -> Option<Sequence> {
    removing(view, key, root)
        .iter()
        .map(|one| {
            one.here
                .into_iter()
                .flat_map(|(_, removal)| removal.last())
                .filter(|last| view.is_linked(&last.entry))
                .map(|last| last.number)
                .max()
                .and_then(Sequence::next)
                .unwrap_or(Sequence::FIRST)
        })
        .chain(view.fork_point(&ChainId::of(key, root)))
        .min()
}

/// The first number in the chain of the voter `node` whose receipts for `list`
/// count toward no majority, since the list ended before them. A majority of
/// the voters of a list stated their receipts for the change that ended it. So
/// what one of these signed later it signed against its word. `None` while the
/// list is in force, and for a voter that stated nothing: without one that did
/// there is no majority.
fn stated_end<V: View>(
    view: &V,
    root: &Root,
    list: &DecisionId,
    node: &NodeId,
) -> Option<Sequence> {
    let ended = view.next_list(list)?;
    let Some(beside) = view.beside(root, &ended) else {
        return Some(Sequence::FIRST);
    };
    let receipt = beside
        .stated_by(node)?
        .receipt
        .filter(|receipt| view.is_linked(receipt))
        .and_then(|receipt| view.kept(&receipt));
    receipt.map_or(Some(Sequence::FIRST), |receipt| receipt.number.next())
}

/// Whether `kept` sits at or past the fork of its chain.
fn is_past_fork<V: View>(view: &V, kept: &Kept) -> bool {
    view.has_twin(kept)
        || view
            .fork_point(&kept.chain)
            .is_some_and(|fork| kept.number >= fork)
}

/// Whether a permitted statement or receipt is in force: it sits below the
/// fork of its chain, or a majority covers it, and no removal of its key cuts
/// it.
fn in_force<V: View>(view: &V, kept: &Kept) -> bool {
    matches!(key_cut(view, kept), KeyCut::Before | KeyCut::Unknown)
        && (!is_past_fork(view, kept) || covered(view, kept))
}

/// Whether receipts from a majority of the voters of one list of the owner
/// cover this entry. Those under another list do not add to them. Of a list
/// that ended, only the receipts count that were signed before.
///
/// A voter speaks for one branch. That is the branch of the first head it
/// names past the fork, as far as its later heads follow it. Two majorities
/// share a voter, so at most one branch is covered, though every voter names
/// both. A later receipt that names less, or another branch, takes nothing
/// back.
///
/// A receipt from a signer with no vote never counts here. If it did, adding
/// a receipt signer would change which branch stands. A receipt at or past
/// the fork of its own signer's chain never counts either, so this asks
/// nothing about whether a receipt is covered.
fn covered<V: View>(view: &V, kept: &Kept) -> bool {
    owner(view, &kept.root).is_ok_and(|owner| speaking_for(view, kept, &owner).0)
}

/// Whether a majority of the voters of one list speaks for the branch of `kept`
/// and names it, or an entry that links back to it, and whether any voter does.
fn speaking_for<V: View>(view: &V, kept: &Kept, owner: &Owner<'_>) -> (bool, bool) {
    let fork = view
        .fork_point(&kept.chain)
        .map_or(kept.number, |fork| fork.min(kept.number));
    let line = line_from(view, kept, fork);
    let mut any = false;
    for (list, nodes) in &owner.lists {
        let voters = nodes
            .members()
            .iter()
            .filter(|member| member.roles.votes())
            .filter(|member| {
                let signer = ChainId::of(&member.key, &kept.root);
                let said = Said {
                    signer,
                    chain: kept.chain,
                    list: *list,
                    from: fork,
                    to: kept.number,
                };
                let end = words_end(view, &member.key, &kept.root)
                    .into_iter()
                    .chain(stated_end(view, &kept.root, list, &member.node))
                    .min();
                let words = view.words(&said, end);
                words.split_last().is_some_and(|(last, before)| {
                    before
                        .iter()
                        .all(|word| line.get(&word.number) == Some(&word.entry))
                        && reaches(view, last, kept)
                })
            })
            .count();
        if is_majority(voters, nodes.voters()) {
            return (true, true);
        }
        any |= voters > 0;
    }
    (false, any)
}

/// Whether the signer of `receipt` votes on the list that the receipt names.
fn is_by_a_voter(owner: &Owner<'_>, signed: &Kept, receipt: &Receipt) -> bool {
    owner.list(&receipt.list).is_ok_and(|nodes| {
        nodes
            .voter(&receipt.signer)
            .is_some_and(|member| member.key == signed.key)
    })
}

/// Whether the receipt `signed` dates what it covers: it is in force, or its
/// signer has no vote and one voter speaks for the branch it lies on.
///
/// A signer with no vote is asked for nothing but the time. If a fork of its
/// chain took its word back, it could expire the work of others whenever it
/// liked. A voter that saw one branch first holds what that one said. A voter
/// that forks its own chain may expire what it dated, since it may withdraw
/// the statement as well.
fn dates<V: View>(view: &V, signed: &Kept) -> bool {
    if !is_past_fork(view, signed) {
        return true;
    }
    owner(view, &signed.root).is_ok_and(|owner| {
        let (by_a_majority, by_any) = speaking_for(view, signed, &owner);
        by_a_majority
            || by_any
                && signed
                    .receipt()
                    .is_some_and(|receipt| !is_by_a_voter(&owner, signed, receipt))
    })
}

/// The entries before `kept` in its chain that it links back to, from the
/// number `from` on.
fn line_from<V: View>(view: &V, kept: &Kept, from: Sequence) -> BTreeMap<Sequence, EntryId> {
    std::iter::successors(kept.before.as_ref(), |before| {
        view.kept(before)?.before.as_ref()
    })
    .map_while(|before| view.kept(before))
    .take_while(|before| before.number >= from)
    .map(|before| (before.number, before.id))
    .collect()
}

/// Whether `target` is the entry `head` names or one it links back to. A
/// head that names an entry this node has not linked reaches nothing.
fn reaches<V: View>(view: &V, head: &ChainHead, target: &Kept) -> bool {
    matches!(reach(view, Some(head), target), Reach::On)
}

/// Where an entry lies against the head that names a point of its chain.
#[derive(Clone, Copy)]
enum Reach {
    /// It is that head, or an entry the head links back to.
    On,
    Off,
    /// The node has not linked the entry the head names, and the entry asked
    /// about has a lower number.
    Unknown,
}

fn reach<V: View>(view: &V, head: Option<&ChainHead>, target: &Kept) -> Reach {
    let Some(head) = head.filter(|head| head.chain == target.chain) else {
        return Reach::Off;
    };
    if target.number > head.number {
        return Reach::Off;
    }
    if target.number == head.number {
        // One entry has that number and that id, held or not.
        return if target.id == head.entry {
            Reach::On
        } else {
            Reach::Off
        };
    }
    let Some(tip) = view.kept(&head.entry).filter(|tip| view.is_linked(&tip.id)) else {
        return Reach::Unknown;
    };
    // NOTE(ts): a head whose id belongs to another chain or another number
    // names no point of this chain.
    if tip.chain != head.chain || tip.number != head.number {
        return Reach::Off;
    }
    // NOTE(ts): a linked entry links back through linked entries only, and
    // below the fork each number holds one. So the walk is needed only
    // from the fork up.
    if view
        .fork_point(&target.chain)
        .is_none_or(|fork| target.number < fork)
    {
        return Reach::On;
    }
    let mut at = tip;
    while at.number > target.number {
        match at.before.as_ref().and_then(|before| view.kept(before)) {
            Some(before) => at = before,
            None => return Reach::Off,
        }
    }
    if at.id == target.id {
        Reach::On
    } else {
        Reach::Off
    }
}

/// Whether the statement a permitted change names allowed it. No other
/// statement is asked, so a later one brings back nothing.
fn force_of<V: View>(
    view: &V,
    kept: &Kept,
    change: &Change,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let Some(id) = rests_on(change) else {
        return Force::FINAL;
    };
    // Whoever may withdraw the statement could have done so.
    let lender = match view.kept(id).and_then(Kept::statement) {
        Some(Statement::Lending(lending)) => Some(lending.lender),
        _ => None,
    };
    under(view, kept, id, now, reads).and(Force {
        rests: Rests {
            lender,
            ..Rests::VOTERS
        },
        ..Force::FINAL
    })
}

/// Whether the statement `id` allowed `kept` at its point in its chain.
///
/// A lending needs both halves in force: the lender's and one acceptance. The
/// removal of any acceptance withdraws the borrower's half, for good. If
/// another acceptance stood in for it, whoever delivers one late would give
/// back what was taken away.
pub fn under<V: View>(
    view: &V,
    kept: &Kept,
    id: &EntryId,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let set_aside = Force::lapsed(Lapse::SetAside { statement: *id }, Rests::VOTERS);
    let Some((stated, statement)) = view
        .kept(id)
        .and_then(|stated| Some((stated, stated.statement()?)))
    else {
        return set_aside;
    };
    let halves = match statement {
        Statement::Lending(_) => Some(view.acceptances_of(id)),
        _ => None,
    };
    let removals: Vec<(&Kept, &Removal)> = std::iter::once(id)
        .chain(halves.iter().flatten())
        .flat_map(|id| removals(view, id))
        .collect();
    let mut force = uncut(view, kept, &removals, reads);
    let accepted = halves.is_none_or(|halves| {
        halves
            .iter()
            .filter_map(|id| view.kept(id))
            .any(|half| in_force(view, half))
    });
    // NOTE(ts): asked after the removals, so of two lapses that receipts
    // could undo, the removal is the reason that is given.
    if !accepted || !in_force(view, stated) {
        force = force.and(set_aside);
    }
    let span = statement.span();
    if !span.is_bounded() || force.lapse.is_some() {
        return force;
    }
    force.and(in_span(view, kept, id, span, now, reads))
}

/// The permitted removals of the statement `id`, in the order of their ids.
///
/// NOTE(ts): a removal cuts wherever it lies in its signer's chain, past a
/// fork and uncovered too. If a fork set it aside, any second entry with its
/// number would give back what it took away. Only a decision that removes the
/// key of its signer sets it aside.
fn removals<'a, V: View>(view: &'a V, id: &EntryId) -> Vec<(&'a Kept, &'a Removal)> {
    view.removals_of(id)
        .iter()
        .filter_map(|removal| {
            let removing = view.kept(removal).filter(|kept| !is_cut(view, kept))?;
            match removing.statement()? {
                Statement::Removal(removal) => Some((removing, removal)),
                _ => None,
            }
        })
        .collect()
}

/// Whether every one of `removals` leaves `kept` standing.
///
/// Each removal decides alone, and two leave what both leave. One that names
/// the last entry of this chain cuts everything past it, whatever a receipt
/// covers. One that names none leaves the work that was finished.
pub fn uncut<V: View>(
    view: &V,
    kept: &Kept,
    removals: &[(&Kept, &Removal)],
    reads: &mut Reads,
) -> Force {
    let mut force = Force::FINAL;
    let mut finishing = None;
    for (removing, removal) in removals {
        let left = removal.last_in(&kept.chain).map_or_else(
            || {
                let receipts = finishing.get_or_insert_with(|| first_words(view, kept));
                finished(view, receipts, removing, removal, reads)
            },
            |last| left_by(removing, removal, reach(view, Some(last), kept)),
        );
        force = force.and(left);
        // Nothing undoes this one, so it is the answer whatever the others
        // say.
        if force.is_cut_for_good() {
            break;
        }
    }
    force
}

/// What a removal that names the last entry of a chain leaves of an entry
/// that lies at `reached` against it. Nothing gives back what it cuts.
const fn left_by(removing: &Kept, removal: &Removal, reached: Reach) -> Force {
    match reached {
        Reach::On => Force::FINAL,
        Reach::Unknown => Force {
            provisional: true,
            ..Force::FINAL
        },
        Reach::Off => cut_by(removing, removal, Rests::NOBODY),
    }
}

const fn cut_by(removing: &Kept, removal: &Removal, rests: Rests) -> Force {
    let Removed::Statement(statement) = removal.removes;
    Force::lapsed(
        Lapse::Removed {
            statement,
            removal: removing.id,
        },
        rests,
    )
}

/// The receipts that cover `kept`, each with the entry it is, wherever their
/// chains fork. One that the removal of its signer's key cuts covers nothing.
///
/// A receipt under another root is signed by that root's signers, whom this
/// root's owner never trusted, so it is left out.
fn covering<'a, V: View>(
    view: &'a V,
    kept: &'a Kept,
) -> impl Iterator<Item = (&'a Kept, &'a Receipt)> {
    view.receipts_from(&kept.chain, kept.number)
        .into_iter()
        .filter_map(|id| {
            let signed = view.kept(&id)?;
            Some((signed, signed.receipt()?))
        })
        .filter(|(signed, receipt)| {
            signed.root == kept.root
                && receipt
                    .head_in(&kept.chain)
                    .is_some_and(|head| reaches(view, head, kept))
                && !is_cut(view, signed)
        })
}

/// The receipts in force that cover `kept`.
fn in_force_over<'a, V: View>(
    view: &'a V,
    kept: &'a Kept,
) -> impl Iterator<Item = (&'a Kept, &'a Receipt)> {
    covering(view, kept).filter(|(signed, _)| in_force(view, signed))
}

/// The first receipt on each branch of each voter's chain that covers `kept`.
/// What a signer knew at one receipt it knew at every later one, so the first
/// answers for the rest.
///
/// A fork of the signer's chain plays no part. A voter that went back to an
/// older copy of its disk is a voter that is behind, and the thief of its key
/// could state a new grant.
///
/// Only a voter of the root's owner finishes work. For a lending that is the
/// borrower, which answers for the data in its own root.
fn first_words<'a, V: View>(view: &'a V, kept: &'a Kept) -> Vec<&'a Kept> {
    let Ok(owner) = owner(view, &kept.root) else {
        return Vec::new();
    };
    let mut receipts: Vec<&Kept> = covering(view, kept)
        .filter(|(signed, receipt)| is_by_a_voter(&owner, signed, receipt))
        .map(|(signed, _)| signed)
        .collect();
    receipts.sort_unstable_by_key(|signed| (signed.number, signed.id));
    let mut first: Vec<&Kept> = Vec::new();
    for signed in receipts {
        if !first
            .iter()
            .any(|earlier| reaches(view, &signed.head(), earlier))
        {
            first.push(signed);
        }
    }
    first
}

/// Whether the signer of the receipt `by` knew of `removal`: that receipt
/// names it, or one before it on its own branch does. Where the removal lies,
/// and which heads the signer names, say nothing.
fn knew<V: View>(view: &V, by: &Kept, removal: &EntryId, reads: &mut Reads) -> bool {
    reads.knew.push((by.chain, *removal, by.number));
    view.namings(&by.chain, removal)
        .iter()
        .filter_map(|id| view.kept(id))
        .any(|naming| reaches(view, &by.head(), naming))
}

/// What a removal that names no entry of a chain leaves there: the work that
/// one of `receipts` covers and whose signer did not know of the removal. No
/// clock is read.
fn finished<V: View>(
    view: &V,
    receipts: &[&Kept],
    removing: &Kept,
    removal: &Removal,
    reads: &mut Reads,
) -> Force {
    if receipts
        .iter()
        .any(|signed| !knew(view, signed, &removing.id, reads))
    {
        reads.dated(Dating::Settled);
        return Force::FINAL;
    }
    reads.dated(Dating::Open);
    cut_by(removing, removal, Rests::VOTERS)
}

/// Whether an entry was written inside the span of the statement it rests
/// on.
///
/// A receipt that counts ([`dates`]), from a receipt signer of the root's owner,
/// that covers the entry and is dated inside the span says it was. Failing that,
/// one dated after the end says it was not. Failing both, the node's clock
/// answers, and that answer is provisional. The writer's own date is never
/// read.
fn in_span<V: View>(
    view: &V,
    kept: &Kept,
    statement: &EntryId,
    span: Span,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let expired = Force::lapsed(
        Lapse::Expired {
            statement: *statement,
        },
        Rests::SIGNERS,
    );
    let mut late = false;
    for (_, receipt) in covering(view, kept).filter(|(signed, _)| dates(view, signed)) {
        if span.is_late(receipt.time) {
            late = true;
        } else if !span.is_early(receipt.time) {
            reads.dated(Dating::Settled);
            return Force::FINAL;
        }
    }
    if let (true, Some(end)) = (late, span.not_after) {
        reads.dated(Dating::Late(end));
        return expired;
    }
    reads.dated(Dating::Open);
    reads.wakes.extend(span.not_before.map(|start| start.0));
    reads
        .wakes
        .extend(span.not_after.and_then(|end| end.0.checked_add(1)));
    if span.is_early(now) {
        Force::lapsed(
            Lapse::NotYet {
                statement: *statement,
            },
            Rests::SIGNERS,
        )
    } else if span.is_late(now) {
        expired
    } else {
        Force {
            provisional: true,
            rests: Rests::SIGNERS,
            ..Force::FINAL
        }
    }
}
