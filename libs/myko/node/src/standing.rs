//! Standing: how each entry a node keeps stands.
//!
//! Standing is a function of the set of entries the node keeps and, for a
//! provisional answer alone, of the node's clock. The order the entries
//! arrived in plays no part. The node lists it reads are the foundings in
//! that set.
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
//! of the owner's voters cover it, and only a receipt below the fork of its
//! own signer's chain counts there. A statement is in force when it is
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
//! A node that holds an entry as a header knows less, and says so. While the
//! content of such an entry could change an answer, the answer names the
//! entry in [`Standing::lacks`]. It does so too for an entry it does not hold
//! at all while a removal it does hold, or a header that may be one, waits for
//! that entry. An accepted write
//! is provisional as well until a receipt of a voter covers it.
//!
//! # What is held through another root
//!
//! Any key can sign an entry under a root and name in it whatever it likes. The
//! verdict decides what a walk asks and keeps, so the other side can learn it.
//! So a judgment asks what this root says first, and only then who that is or
//! what that entry says. An entry of another root counts as one that is not
//! held. These are all the places that look up something which can be held
//! through another root, with the order of their checks.
//!
//! | Place | First | Then |
//! |---|---|---|
//! | [`link`], the entry before | its root is this one | its chain and number |
//! | `owner` | the founding of this root, which names the owner | the founding of the owner |
//! | the founding of a thing | content and place agree, so it is the first entry of a root of its own | the founding of the owner it names |
//! | a change by a grant | the grant is permitted here, is to the person whom the change names, and covers it | the founding of the person |
//! | a change by a statement | the list of the owner | the statement is permitted here. One of another root is refused, and `Engine::elsewhere` has a walk take that as waiting |
//! | an offer to lend | this root names the lender by the offer alone | the founding of the lender, see below |
//! | `named`, for all that rests on a statement: a change by it, a removal, an acceptance, what an answer lacks | the statement is of this root | it is permitted here. Of an offer the founding of the lender says so, see below |
//! | what a browser sign-in rests on: the session, the login, the page, the keys, and the grant it was made for | the statement is of this root or of the root of the owner, whom this root names. Any other is refused, and `Engine::elsewhere` has a walk take that as waiting | it is permitted there |
//! | the chains of the key of a sign-in | a write here in that sign-in is permitted | whether one of them forks, whatever its root |
//! | the ends of a sign-in | a write here in it is permitted | what the root of the owner says of it |
//! | [`session::awaited`], what an end of a sign-in removes | the entry is of the root of the owner | whether it may state the sign-in again |
//! | [`session::awaited`], what an end of a sign-in names | the entry is of the root where it is looked up | whether the end may count yet, by [`doubt`]. The end itself is refused where the entry is held |
//! | an acceptance | its signer is a voter of the owner | the offer is permitted here |
//! | a removal | what it removes is permitted here | the list of who said it |
//! | `reach`, the head that a removal or a receipt names | the entry is of the root of the chain | whether the chain leads there |
//! | `before_it_links`, `before_it_ends` | the entry is of this root | what is missing before it |
//! | `Engine::right`, who a key belongs to | a grant or a lending that is permitted here names the person | the person's list |
//! | `Engine::awaits_founding`, whether a founding is taken | a grant that is permitted here, or an offer that the owner accepted | something here still waits for the founding |
//! | `Engine::unheld_removals`, `Node::opening_of` in a walk | the root is this one | none |
//! | a source that is asked, for whom a grant is | the grant is permitted here | whether the asker is a node of the person |
//!
//! An offer is the one entry that is judged by a founding which nothing but the
//! entry itself names. So a walk treats what the lender's list says against an
//! offer as it treats an offer that waits, and asks nothing for one that nobody
//! took up. It takes none that no voter of the lender signed, unless a node of
//! the owner gave it.
//!
//! An offer that a voter of the lender did sign counts as this root naming the
//! lender, as one that the owner accepted does. What rests on it stands
//! otherwise at a node that holds the founding of the lender than at one that
//! does not. So whoever has such an offer can tell by what rests on it whether
//! that founding is held here. This is accepted. Only a node of the lender can
//! make such an offer, so it can ask about its own principal and no other. To
//! hold back what rests on the offer would make true offers wait for something
//! that nobody can tell.
//!
//! The rules are written once, over [`View`]. [`reference`] answers a view by
//! reading the whole set each time. [`engine`] answers the same view from
//! indexes it keeps up to date, and judges again only what an arrival can
//! change.

pub mod engine;
pub mod reference;
pub mod session;

use std::{cell::OnceCell, collections::BTreeMap};

use myko_entry::{
    Access, ActsBy, Authority, CONTROL, ChainHead, ChainId, Change, Content, Control, Decision,
    Delivery, Durable, EntryId, Following, FoundPrincipal, Grant, Holder, ListVersion, Malformed,
    NodeId, NodeList, Opened, Place, PrincipalId, PublicKey, Receipt, RecordId, RecordVersion,
    Removal, Removed, Roles, Root, RuleSet, Sequence, Span, Statement, TypeName, WallTime,
    is_majority,
};
use myko_journal::Shelf;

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
            // Said of what is handed over, and never of a kept entry.
            | Verdict::NotCopied(_)
            | Verdict::Duplicate => Shelf::Quarantined,
        }
    }

    /// Whether the entry is accepted, and neither the clock, nor the content
    /// of an entry the node already holds, nor a removal that waits here can
    /// take that back. A node that holds every entry whole then accepts it as
    /// well. A removal that is new to this node can take it back, and so can a
    /// second entry with one number in its own chain, in that of a statement
    /// it rests on, or in that of a signer whose receipt dates or covers it. For
    /// a change made in a session it can be in any chain of the session's key.
    /// Where such a key signed two entries with one number, and one voter
    /// confirmed this one, a voter that confirms the other can take it back.
    /// The end of a session that waits here for a voter to accept its proof does
    /// not count as one that waits, since anybody could make one that no voter
    /// ever accepts.
    ///
    /// A copy of a strict version is the exception. Once a later version is
    /// known, only the copy that is lowest in its chain is accepted. So a
    /// later version, or the content of an earlier copy, can take a settled
    /// copy back. No value that is shown depends on which copy counts.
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
}

impl Kept {
    /// Reads `durable`, an entry of a chain that `key` opened under `root`.
    pub(crate) fn of(durable: &Durable, (key, root): (PublicKey, Root)) -> Self {
        let header = durable.header();
        let body = match durable.delivery() {
            Delivery::Withheld(_) => Body::Withheld,
            Delivery::Full(entry) => match entry.open() {
                // A node keeps the header alone of such an entry, so every
                // holder reads it so.
                Ok(Opened::Content(content)) if session::breach(&content).is_some() => {
                    Body::Withheld
                }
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
        }
    }

    pub(crate) const fn is_full(&self) -> bool {
        !matches!(self.body, Body::Withheld)
    }

    /// Whether this node cannot tell what the entry says, so it may be a
    /// removal or a receipt.
    pub(crate) const fn is_hidden(&self) -> bool {
        matches!(self.body, Body::Withheld | Body::Unread(_))
    }

    /// Whether it is a change of something of type `ty`.
    pub(crate) fn is_change_of(&self, ty: &TypeName) -> bool {
        matches!(&self.body, Body::Read(Content::Change(change)) if change.ty == *ty)
    }

    pub(crate) fn statement(&self) -> Option<&Statement> {
        match &self.body {
            Body::Read(Content::Statement(statement)) => Some(statement),
            Body::Read(Content::Through(through)) => Some(&through.statement),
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

    /// The session in which the key of one wrote this change, or says that a
    /// transaction there is at its end.
    pub(crate) const fn session(&self) -> Option<&EntryId> {
        match &self.body {
            Body::Read(Content::FinishedInSession(finished)) => Some(&finished.session),
            Body::Read(Content::Change(change)) => match &change.by {
                ActsBy::Session { session, .. } => Some(session),
                _ => None,
            },
            _ => None,
        }
    }

    /// The session this was made through, whatever it says.
    pub(crate) const fn used_session(&self) -> Option<&EntryId> {
        match &self.body {
            Body::Read(Content::Through(through)) => Some(&through.session),
            _ => self.session(),
        }
    }

    /// Whether this names the statement `id` under its own root, and not one
    /// that its sign-in rests on.
    pub(crate) fn names_here(&self, id: &EntryId) -> bool {
        let about = match &self.body {
            Body::Read(Content::Change(change)) => rests_on(change),
            _ => match self.statement() {
                Some(Statement::Removal(removal)) => {
                    let Removed::Statement(removed) = &removal.removes;
                    Some(removed)
                }
                Some(Statement::LendingAccepted(accepted)) => Some(&accepted.lending),
                _ => None,
            },
        };
        about == Some(id)
    }

    /// The chains this entry opens: its own, when it is the first of one,
    /// and those of a session's key under each root the session reaches. A
    /// chain id is the hash of a key and a root, so whoever says it is right.
    pub(crate) fn openings(&self) -> Vec<(ChainId, (PublicKey, Root))> {
        let session = match self.statement() {
            Some(Statement::Session(session)) => Some(&session.terms),
            _ => None,
        };
        let reached = session.into_iter().flat_map(|terms| {
            terms
                .rights()
                .iter()
                .map(|right| right.root)
                .chain([self.root])
                .map(|root| (ChainId::of(&terms.key, &root), (terms.key, root)))
        });
        std::iter::once((self.chain, (self.key, self.root)))
            .chain(reached)
            .collect()
    }

    pub(crate) const fn receipt(&self) -> Option<&Receipt> {
        match &self.body {
            Body::Read(Content::Receipt(receipt)) => Some(receipt),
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

    /// Whether something permitted names `key` as a signer under `root`: the
    /// owner's node list, an acts-for statement or a grant of its node, a
    /// grant to a principal that lists it, a lending the owner accepted,
    /// which names the lent node and the lender's voters, a login of a
    /// principal that lists it, a page the owner's people sign in on, or a
    /// session of the owner that reaches the root.
    fn is_named(&self, root: &Root, key: &PublicKey) -> bool;

    /// The borrower's halves of a lending.
    fn acceptances_of(&self, lending: &EntryId) -> Vec<EntryId>;

    fn removals_of(&self, statement: &EntryId) -> Vec<EntryId>;

    /// Every removal of a statement that is held whole, in whatever state.
    fn removals_said(&self, statement: &EntryId) -> Vec<EntryId>;

    /// The entries of `key` under `root` that are removals and not permitted,
    /// or that may be removals and are not in their chain.
    fn waiting(&self, root: &Root, key: &PublicKey) -> Vec<EntryId>;

    /// What `signer` said of `chain` from the number `from` on, as far as the
    /// first head at `to` or later. These are the heads its receipts name in
    /// turn, below the fork of its own chain, without those that go no further
    /// than an earlier one.
    fn words(
        &self,
        signer: &ChainId,
        chain: &ChainId,
        from: Sequence,
        to: Sequence,
    ) -> Vec<ChainHead>;

    /// The receipts that name a head for `chain` at `number` or later.
    fn receipts_from(&self, chain: &ChainId, number: Sequence) -> Vec<EntryId>;

    /// The permitted statements, under whatever root, that a voter accepts the
    /// proof in `entry`.
    fn proofs_accepted(&self, entry: &EntryId) -> Vec<EntryId>;

    /// The permitted statements of a session with the terms that `session`
    /// states, under its root. `session` is one of them.
    fn same_session(&self, session: &EntryId) -> Vec<EntryId>;

    /// Whether a permitted entry of `chain` was made through a session.
    fn is_browsed(&self, chain: &ChainId) -> bool;

    /// Whether any chain that `key` signs, under whatever root, has a fork.
    fn is_key_forked(&self, key: &PublicKey) -> bool;

    /// The keys of the sessions of `person` under `owner`, in order and each
    /// once. The first with a hidden entry is the one an answer names.
    fn session_keys(&self, owner: &PrincipalId, person: &PrincipalId) -> Vec<PublicKey>;

    /// The receipts in the chain of `signer` that name `named`.
    fn namings(&self, signer: &ChainId, named: &Named) -> Vec<EntryId>;

    /// The first entry in the chain of `key` under `root` whose content this
    /// node does not know.
    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId>;

    /// All of them, in the order of their numbers.
    fn all_hidden_in(&self, root: &Root, key: &PublicKey) -> Vec<EntryId>;

    /// Those of [`Self::all_hidden_in`] whose proof a permitted statement
    /// under the same root accepts. The key of a session speaks for more than
    /// its own session only by such a word, so what it hides counts for
    /// others only with one.
    fn vouched_hidden_in(&self, root: &Root, key: &PublicKey) -> Vec<EntryId>;

    /// Those of [`Self::waiting`] whose proof such a statement accepts, in the
    /// order of their numbers. An answer names the first that bears on it.
    fn vouched_waiting(&self, root: &Root, key: &PublicKey) -> Vec<EntryId>;

    /// The newest version of `record` that a permitted entry carries.
    fn newest_version(&self, record: &RecordId) -> Option<RecordVersion>;

    /// The permitted entries that carry `version` of `record`.
    fn carriers(&self, record: &RecordId, version: RecordVersion) -> Vec<EntryId>;
}

/// The owner of a root and the nodes it designated.
#[derive(Clone, Copy)]
pub struct Owner<'a> {
    pub id: PrincipalId,
    pub nodes: &'a NodeList,
}

/// Whether `key` is the key of `node` on `nodes`.
pub fn designated_as(nodes: &NodeList, node: &NodeId, key: &PublicKey) -> bool {
    nodes.member(node).is_some_and(|member| member.key == *key)
}

/// Whether `key` is the key of any node on `nodes`, whatever its role.
fn designated(nodes: &NodeList, key: &PublicKey) -> bool {
    nodes.members().iter().any(|member| member.key == *key)
}

/// Whether `key` is the key of a voter on `nodes`.
pub fn votes(nodes: &NodeList, key: &PublicKey) -> bool {
    nodes
        .members()
        .iter()
        .any(|member| member.key == *key && member.roles.votes())
}

pub fn principal<'a, V: View>(view: &'a V, id: &PrincipalId) -> Option<&'a FoundPrincipal> {
    match &view.founding(&Root::Principal(*id))?.body {
        Body::Read(Content::FoundPrincipal(founding)) => Some(founding),
        _ => None,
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
        .map(|founding| Owner {
            id,
            nodes: &founding.nodes,
        })
        .ok_or(Awaiting::Founding(Root::Principal(id)))
}

/// The proof a change carries that it was agreed, where it needs one.
fn agreed(change: &Change, owner: Owner<'_>, root: &Root) -> Result<(), Verdict> {
    match &change.authority {
        Authority::Relaxed => Ok(()),
        Authority::Strict(decision) | Authority::Level { decision, .. }
            if decision.list != ListVersion::FIRST =>
        {
            Err(Verdict::Unjudged(Missing::ListChange))
        }
        Authority::Strict(decision) | Authority::Level { decision, .. } => {
            let ballot = change.ballot(owner.id, *root, decision.record, decision.list);
            owner
                .nodes
                .verify_majority(&ballot, &decision.round, decision.votes())
                .map_err(Refusal::NoMajority)
                .and_then(|()| {
                    change
                        .verify_ready(
                            &Following::below(owner.id, *root, decision.record),
                            owner.nodes,
                        )
                        .map_err(Refusal::NotReady)
                })
                .map_err(Verdict::Refused)
        }
    }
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
    // NOTE(ts): what is held of another root tells nothing here. If it did, a
    // source could learn by what becomes of the entry that it is held.
    let previous = view
        .kept(before)
        .filter(|previous| previous.root == kept.root);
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
/// under a root that is not its own, and its founding names who signs.
///
/// Such an entry names nobody for the rest of its chain. A lending does so
/// once the borrower accepts it.
fn introduces_its_signer<V: View>(view: &V, kept: &Kept) -> bool {
    match &kept.body {
        Body::Read(Content::FoundPrincipal(_) | Content::FoundThing(_)) => true,
        Body::Read(Content::Statement(statement)) => match &**statement {
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                matches!(
                    view.kept(&removed).and_then(Kept::statement),
                    Some(Statement::Lending(_))
                )
            }
            statement => matches!(statement, Statement::Lending(_)),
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
        // NOTE(ts): a founding names no statement, so only a designated
        // node founds a thing for its owner.
        Content::FoundThing(_) => allowed(designated(owner.nodes, key), Refusal::NotDesignated),
        Content::ChangeNodes(_) => Err(Verdict::Unjudged(Missing::ListChange)),
        Content::Receipt(receipt) if receipt.list != ListVersion::FIRST => {
            Err(Verdict::Unjudged(Missing::ListChange))
        }
        Content::Receipt(receipt) => allowed(
            receipt.owner == owner.id
                && owner
                    .nodes
                    .member(&receipt.signer)
                    .is_some_and(|member| member.key == *key && member.roles.signs_receipts()),
            Refusal::NotAReceiptSigner,
        ),
        Content::Statement(statement) => permit_statement(view, kept, statement, owner, Voice::Key),
        Content::Through(through) => {
            let used = session::used(view, kept, &through.session, owner)?;
            if kept.root != Root::Principal(owner.id) && !used.terms.reaches(&kept.root) {
                return Err(Verdict::Refused(Refusal::OutsideSessionRights));
            }
            session::proven(view, kept, content, through.proof.as_deref(), owner, &used)?;
            permit_statement(
                view,
                kept,
                &through.statement,
                owner,
                Voice::Person(used.person),
            )?;
            session::accepted(view, kept)
        }
        Content::FinishedTransactions(finished) => allowed(
            designated_as(owner.nodes, &finished.writer, key),
            Refusal::NotDesignated,
        ),
        Content::FinishedInSession(finished) => {
            let used = session::used(view, kept, &finished.session, owner)?;
            allowed(
                used.terms.reaches(&kept.root),
                Refusal::OutsideSessionRights,
            )
        }
        Content::Commands(commands) => allowed(
            designated_as(owner.nodes, &commands.writer, key),
            Refusal::NotDesignated,
        ),
        Content::Change(change) => {
            permit_change(view, kept, change, owner)?;
            agreed(change, owner, &kept.root)?;
            session::accepted(view, kept)
        }
    }
}

/// Who speaks in a statement.
#[derive(Clone, Copy)]
enum Voice {
    /// The key that signed the entry.
    Key,
    /// A person, whose proof in the entry names the statement.
    Person(PrincipalId),
}

/// Whether the signer of a statement may state it under the root.
fn permit_statement<V: View>(
    view: &V,
    kept: &Kept,
    statement: &Statement,
    owner: Owner<'_>,
    voice: Voice,
) -> Result<(), Verdict> {
    let (key, root) = (&kept.key, &kept.root);
    // NOTE(ts): a statement for a principal is signed by one of its voters.
    // A node that only signs receipts speaks for nobody. A person speaks for
    // the owner alone: a login under this root is the owner's word, and
    // nobody but a principal says who speaks for it.
    let signed_by = |principal: &PrincipalId, nodes: &NodeList| {
        if match voice {
            Voice::Key => votes(nodes, key),
            Voice::Person(person) => person == *principal && *principal == owner.id,
        } {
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
        Statement::ActsFor(_) | Statement::Grant(_) => signed_by(&owner.id, owner.nodes),
        // NOTE(ts): these serve every thing of an owner, so they sit with
        // the owner and under none of the things.
        Statement::Login(_)
        | Statement::SignInPage(_)
        | Statement::IssuerKeys(_)
        | Statement::Session(_)
            if *root != Root::Principal(owner.id) =>
        {
            Err(Verdict::Refused(Refusal::Misplaced))
        }
        Statement::Login(_) | Statement::SignInPage(_) | Statement::IssuerKeys(_) => {
            signed_by(&owner.id, owner.nodes)
        }
        // NOTE(ts): a voter judges a proof by its own clock and by what it
        // knows, so it says so with its own key.
        Statement::ProofAccepted(_) => match voice {
            Voice::Key => signed_by(&owner.id, owner.nodes),
            Voice::Person(_) => Err(Verdict::Refused(Refusal::NotTheirStatement)),
        },
        Statement::Session(stated) => session::signed_in_for(view, kept, stated, owner),
        Statement::Lending(lending) if lending.borrower != owner.id => {
            Err(Verdict::Refused(Refusal::Misplaced))
        }
        Statement::Lending(lending) => {
            let lender = principal(view, &lending.lender).ok_or(Verdict::Pending(
                Awaiting::Founding(Root::Principal(lending.lender)),
            ))?;
            signed_by(&lending.lender, &lender.nodes)?;
            if lender.nodes.member(&lending.node).is_some() {
                Ok(())
            } else {
                Err(Verdict::Refused(Refusal::NotTheirNode))
            }
        }
        // NOTE(ts): the signer is checked before the lending is read, so a
        // node that is not the borrower's learns nothing by asking.
        Statement::LendingAccepted(accepted) => {
            signed_by(&owner.id, owner.nodes)?;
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
                // What a voter accepted is withdrawn itself, and its
                // acceptance never is.
                Statement::Removal(_) | Statement::ProofAccepted(_) => {
                    Err(Verdict::Refused(Refusal::NotAStatement))
                }
                Statement::Session(session) => {
                    let by = match voice {
                        Voice::Key => session::Ends::Key(key),
                        Voice::Person(person) => session::Ends::Person(person),
                    };
                    session::may_end(view, &removed, session, owner, by)
                }
                Statement::Lending(lending) => {
                    let lender = principal(view, &lending.lender).ok_or(Verdict::Pending(
                        Awaiting::Founding(Root::Principal(lending.lender)),
                    ))?;
                    signed_by(&lending.lender, &lender.nodes)
                }
                _ => signed_by(&owner.id, owner.nodes),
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
        return Err(Verdict::Refused(Refusal::UnderAnotherRoot {
            statement: *id,
        }));
    }
    if !view.is_permitted(id) {
        return Err(waiting);
    }
    match &kept.body {
        Body::Read(Content::Statement(statement)) => Ok(statement),
        Body::Read(Content::Through(through)) => Ok(&through.statement),
        Body::Read(_) => Err(Verdict::Refused(Refusal::NotAStatement)),
        Body::Withheld | Body::Unread(_) | Body::Malformed(_) => Err(waiting),
    }
}

/// The principal a statement speaks for, under a root of `owner`. Its voters
/// remove the statement, and so does the owner in person, through a session.
/// More people may end a session: see [`session::may_end`].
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
        | Statement::NodeKey(_)
        | Statement::Login(_)
        | Statement::SignInPage(_)
        | Statement::IssuerKeys(_)
        | Statement::Session(_)
        | Statement::ProofAccepted(_) => owner,
    }
}

/// The node list of the principal a statement speaks for.
fn speaker<'a, V: View>(
    view: &'a V,
    statement: &Statement,
    owner: Owner<'a>,
) -> Result<&'a NodeList, Awaiting> {
    let id = speaks_for(statement, owner.id);
    principal(view, &id)
        .map(|founding| &founding.nodes)
        .ok_or(Awaiting::Founding(Root::Principal(id)))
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
    stopped_by(view, kept, |refusal| !refusal.is_for_good())
}

/// As [`obstacle`], for whether `kept` leaves something else in doubt. What it
/// names under another root counts as not held then, so it waits for that. If
/// not, how sure this node is would tell what it holds under the other root.
pub fn doubt<V: View>(view: &V, kept: &Kept) -> Option<StoppedBy> {
    stopped_by(view, kept, |refusal| {
        !refusal.is_for_good() || matches!(refusal, Refusal::UnderAnotherRoot { .. })
    })
}

/// What keeps this node from judging the right of `kept`, where a refusal that
/// `may_end` does not settle it.
fn stopped_by<V: View>(
    view: &V,
    kept: &Kept,
    may_end: impl Fn(&Refusal) -> bool,
) -> Option<StoppedBy> {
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
        if matches!(&verdict, Some(Verdict::Refused(refusal)) if !may_end(refusal)) {
            return None;
        }
        if unlinked.is_none()
            && let Err(Verdict::Pending(awaiting)) = link(view, at)
        {
            unlinked = Some(StoppedBy::Awaiting(awaiting));
        }
        // NOTE(ts): it waits for the word of a voter on its proof, and for
        // nothing else. This node knows whose removals bear on it, so it names
        // them and goes on. If it stopped here, a proof that no voter accepts
        // would keep every later write of the session from being dated, and
        // they would all lapse when the session ends.
        if let Some(Verdict::Pending(Awaiting::ProofAcceptance(id))) = &verdict
            && *id == kept.id
            && unlinked.is_none()
        {
            return None;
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
            Some(Verdict::Refused(Refusal::UnderAnotherRoot { statement })) => {
                StoppedBy::Awaiting(Awaiting::Statement(statement))
            }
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
    owner: Owner<'_>,
) -> Result<(), Verdict> {
    let (key, root) = (&kept.key, &kept.root);
    let refused = |refusal: Refusal| Err(Verdict::Refused(refusal));
    match &change.by {
        ActsBy::Designation(_) if change.made_for != owner.id => refused(Refusal::NamesNoGrant),
        ActsBy::Designation(list) | ActsBy::Grant { list, .. } if *list != ListVersion::FIRST => {
            Err(Verdict::Unjudged(Missing::ListChange))
        }
        ActsBy::Designation(_) => {
            if designated_as(owner.nodes, &change.writer, key) {
                Ok(())
            } else {
                refused(Refusal::NotDesignated)
            }
        }
        ActsBy::Grant { grant, .. } => {
            // NOTE(ts): what this root says comes first, and then who that is.
            // Any key can sign a change that names a person. If their founding
            // was read before a grant here names them, what becomes of the
            // change would tell that it is held.
            granted(view, grant, root, change)?;
            let theirs = principal(view, &change.made_for).ok_or(Verdict::Pending(
                Awaiting::Founding(Root::Principal(change.made_for)),
            ))?;
            if designated_as(&theirs.nodes, &change.writer, key) {
                Ok(())
            } else {
                refused(Refusal::NotDesignated)
            }
        }
        ActsBy::Session {
            session,
            grant,
            proof,
        } => {
            let used = session::used(view, kept, session, owner)?;
            // NOTE(ts): undo and every list pass over what a migration wrote.
            // A session holds no such right, so its key hides nothing so.
            if change.migration(root).is_some() {
                return refused(Refusal::MigrationInSession);
            }
            if NodeId::of_first_key(key) != change.writer || used.person != change.made_for {
                return refused(Refusal::NotTheStatedActor);
            }
            // NOTE(ts): a control type decides who decides, so the word of
            // a session is not enough. The rights list never names one, and
            // the proof stands in for it. The list still says which roots
            // the key signs under.
            if &*change.ty.package == CONTROL {
                if *root != Root::Principal(owner.id) && !used.terms.reaches(root) {
                    return refused(Refusal::OutsideSessionRights);
                }
                let content = Content::Change(Box::new(change.clone()));
                session::proven(view, kept, &content, proof.as_deref(), owner, &used)?;
            } else if !used.terms.allows(root, &change.ty) {
                return refused(Refusal::OutsideSessionRights);
            }
            match grant {
                Some(grant) => granted(view, grant, root, change),
                None if change.made_for == owner.id => Ok(()),
                None => refused(Refusal::NamesNoGrant),
            }
        }
        ActsBy::Statement(id) => {
            // NOTE(ts): the first check asks for a statement that this key
            // signs for the writer. A node id is the hash of the node's
            // first key, so the key answers for itself until a key is
            // replaced.
            if NodeId::of_first_key(key) != change.writer
                && !designated_as(owner.nodes, &change.writer, key)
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
                    covers(grant, change)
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
                _ => refused(Refusal::NotAStatement),
            }
        }
    }
}

/// Whether `grant` is held by the principal a change is made for, and covers
/// the change.
fn granted<V: View>(
    view: &V,
    grant: &EntryId,
    root: &Root,
    change: &Change,
) -> Result<(), Verdict> {
    let refused = |refusal: Refusal| Err(Verdict::Refused(refusal));
    match named(view, grant, root)? {
        Statement::Grant(grant) if grant.holder != Holder::Principal(change.made_for) => {
            refused(Refusal::NotTheStatedActor)
        }
        Statement::Grant(grant) => covers(grant, change),
        _ => refused(Refusal::NotAStatement),
    }
}

fn covers(grant: &Grant, change: &Change) -> Result<(), Verdict> {
    // NOTE(ts): a holder of any grant may say what its own build reads.
    // The level waits for every holder, so each must be able to answer.
    let (reads, of_writer) = Control::reads(&change.writer);
    if grant.allows(Access::Write, &change.ty, &change.subject)
        || change.ty == reads && change.subject == of_writer
    {
        Ok(())
    } else {
        Err(Verdict::Refused(Refusal::OutsideGrant))
    }
}

/// What a receipt names besides the heads it covers, by the list it is in.
///
/// Of a removal its signer says that it holds it, in whatever state. Of the
/// end of a session it says that the end counted. So whoever shows a header
/// first and says later what it is ends nothing that was confirmed between.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Named {
    Removal(EntryId),
    End(EntryId),
}

impl Named {
    /// Everything `receipt` names so.
    pub fn all_in(receipt: &Receipt) -> impl Iterator<Item = Self> {
        let removals = receipt.removals().iter().copied().map(Self::Removal);
        removals.chain(receipt.ends().iter().copied().map(Self::End))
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
    /// Everybody who may end this session or withdraw what it rests on.
    session: Option<EntryId>,
    /// The entry does not stand for more than one reason, and each needs a
    /// word of its own. So the content of one entry is of use only where
    /// somebody of every kind here hides one.
    all: bool,
}

impl Rests {
    /// What the end of a session adds to an answer that it leaves standing.
    pub(crate) const fn on_voters_too(self) -> Self {
        Self {
            voters: true,
            ..self
        }
    }

    const NOBODY: Self = Self {
        voters: false,
        signers: false,
        lender: None,
        session: None,
        all: false,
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
            session: self.session.or(other.session),
            all: self.all || other.all,
        }
    }

    /// Those who could undo two lapses, when each could undo one. Every
    /// voter signs receipts, so a lapse that rests on both rests on the
    /// signers.
    fn both(self, other: Self) -> Self {
        let one = |rests: Self| Self {
            voters: rests.voters && (rests.all || !rests.signers),
            ..rests
        };
        Self {
            all: true,
            ..one(self).or(one(other))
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
    /// Each time it asked whether a signer named something: the signer's
    /// chain, what it was, and the number up to which the chain was read.
    pub knew: Vec<(ChainId, Named, Sequence)>,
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
/// A lent write, or an entry with a proof, waits for that content when it may
/// be the acceptance it needs. An accepted entry is provisional while the
/// content could take it back, until a receipt of a voter covers the entry.
pub fn answer<V: View>(view: &V, kept: &Kept, judged: &Judged) -> Standing {
    let mut standing = judged.standing.clone();
    let mut rests = judged.rests;
    match &standing.verdict {
        Verdict::Refused(Refusal::NoAcceptance)
        | Verdict::Pending(Awaiting::ProofAcceptance(_)) => rests.voters = true,
        Verdict::Accepted | Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_) => {}
        _ => return standing,
    }
    let Ok(owner) = owner(view, &kept.root) else {
        return standing;
    };
    let hidden = |nodes: &NodeList, counts: fn(Roles) -> bool| {
        nodes
            .members()
            .iter()
            .filter(|member| counts(member.roles))
            .find_map(|member| view.hidden_in(&kept.root, &member.key))
    };
    let spares = Spares::new(view, kept, owner);
    // NOTE(ts): every voter signs receipts, so the signers include them.
    let mut asked = [
        rests
            .signers
            .then(|| hidden(owner.nodes, Roles::signs_receipts)),
        // The owner speaks through a session too, once a voter accepted it.
        rests.voters.then(|| {
            hidden(owner.nodes, Roles::votes).or_else(|| {
                let sessions = view.session_keys(&owner.id, &owner.id);
                sessions
                    .iter()
                    .find_map(|key| view.vouched_hidden_in(&kept.root, key).first().copied())
            })
        }),
        rests.lender.map(|lender| {
            principal(view, &lender).and_then(|lender| hidden(&lender.nodes, Roles::votes))
        }),
        rests
            .session
            .map(|session| session::hidden_end(view, &session, owner, &spares)),
    ]
    .into_iter()
    .flatten();
    standing.lacks = if rests.all {
        // The first hidden entry of each kind, and none unless each has one.
        asked
            .collect::<Option<Vec<_>>>()
            .and_then(|each| each.first().copied())
    } else {
        asked.find_map(|one| one)
    }
    .or_else(|| match standing.verdict {
        // NOTE(ts): past a fork an entry stands by the word of the voters,
        // also when it rests on no statement.
        Verdict::Accepted => awaited(view, kept, owner, &spares).or_else(|| {
            waiting(view, &kept.root, voting_keys(owner.nodes))
                .filter(|header| rests.voters && header.is_hidden())
                .find_map(|header| before_it_links(view, header))
        }),
        _ => None,
    });
    let Some(lacked) = standing.lacks else {
        return standing;
    };
    match standing.verdict {
        Verdict::Refused(_) | Verdict::Pending(_) => {
            standing.verdict = Verdict::Pending(Awaiting::Content(lacked));
        }
        Verdict::Accepted if !standing.provisional => {
            standing.provisional =
                !in_force_over(view, kept).any(|(signed, _)| votes(owner.nodes, &signed.key));
        }
        _ => {}
    }
    standing
}

/// What the receipts of voters keep of an entry against whoever is no voter of
/// the owner.
///
/// Such a signer ends a session, or withdraws a statement through one, and
/// never cuts what a voter confirmed before it knew ([`uncut`]). So an entry of
/// theirs that this node cannot read, or that waits, leaves the answer as it
/// is while one voter covers the entry and did not name theirs.
pub struct Spares<'a, V> {
    view: &'a V,
    kept: &'a Kept,
    owner: Owner<'a>,
    words: OnceCell<Vec<&'a Kept>>,
}

impl<'a, V: View> Spares<'a, V> {
    const fn new(view: &'a V, kept: &'a Kept, owner: Owner<'a>) -> Self {
        Self {
            view,
            kept,
            owner,
            words: OnceCell::new(),
        }
    }

    /// Whether nothing that `other` says could take the entry back.
    pub fn from(&self, other: &Kept) -> bool {
        if votes(self.owner.nodes, &other.key) {
            return false;
        }
        // NOTE(ts): an earlier receipt that this node cannot read may name
        // what the later one leaves out.
        let reads_all_before = |signed: &Kept| {
            self.view
                .hidden_in(&signed.root, &signed.key)
                .and_then(|hidden| self.view.kept(&hidden))
                .is_none_or(|hidden| hidden.number > signed.number)
        };
        self.words
            .get_or_init(|| {
                first_words(self.view, self.kept)
                    .into_iter()
                    .filter(|signed| reads_all_before(signed))
                    .collect()
            })
            .iter()
            .any(|signed| {
                let end = Named::End(other.id);
                !knew(self.view, signed, end, &mut Reads::default())
            })
    }
}

/// The entry that a removal held here waits for, when that removal could
/// withdraw what `kept` rests on once the entry arrives. A header that waits
/// may be such a removal.
fn awaited<V: View>(
    view: &V,
    kept: &Kept,
    owner: Owner<'_>,
    spares: &Spares<'_, V>,
) -> Option<EntryId> {
    if let Some(session) = kept.session()
        && let Some(waited) = session::awaited(view, session, owner, spares)
    {
        return Some(waited);
    }
    let Body::Read(Content::Change(change)) = &kept.body else {
        return None;
    };
    let under = rests_on(change)?;
    let statement = view.kept(under)?.statement()?;
    // The voters that may remove the statement itself, and the sessions
    // through which the owner may.
    let speakers = speaker(view, statement, owner).ok()?;
    let sessions = if speaks_for(statement, owner.id) == owner.id {
        view.session_keys(&owner.id, &owner.id)
    } else {
        Vec::new()
    };
    let of_the_statement = waiting(view, &kept.root, voting_keys(speakers))
        .chain(vouched_waiting(view, &kept.root, sessions.into_iter()))
        .filter(|removal| removal.is_hidden() || removal.removes().as_ref() == Some(under))
        .find_map(|removal| before_it_links(view, removal));
    if of_the_statement.is_some() || !matches!(statement, Statement::Lending(_)) {
        return of_the_statement;
    }
    let sessions = view.session_keys(&owner.id, &owner.id);
    waiting(view, &kept.root, voting_keys(owner.nodes))
        .chain(vouched_waiting(view, &kept.root, sessions.into_iter()))
        .find_map(|removal| {
            if removal.is_hidden() {
                before_it_links(view, removal)
            } else {
                before_it_ends(view, removal, under, owner)
            }
        })
}

/// The removals that `keys` signed and that wait for an entry, and the
/// headers that do.
fn waiting<'a, V: View>(
    view: &'a V,
    root: &'a Root,
    keys: impl Iterator<Item = PublicKey> + 'a,
) -> impl Iterator<Item = &'a Kept> {
    keys.flat_map(|key| view.waiting(root, &key))
        .filter_map(|id| view.kept(&id))
}

/// As [`waiting`], of the keys of sessions: what a voter accepted.
fn vouched_waiting<'a, V: View>(
    view: &'a V,
    root: &'a Root,
    keys: impl Iterator<Item = PublicKey> + 'a,
) -> impl Iterator<Item = &'a Kept> {
    keys.flat_map(|key| view.vouched_waiting(root, &key))
        .filter_map(|id| view.kept(&id))
}

fn voting_keys(nodes: &NodeList) -> impl Iterator<Item = PublicKey> {
    nodes
        .members()
        .iter()
        .filter(|member| member.roles.votes())
        .map(|member| member.key)
}

/// The entry that `removal`, signed by a voter of the borrower, waits for,
/// when it may remove an acceptance of `lending`.
fn before_it_ends<V: View>(
    view: &V,
    removal: &Kept,
    lending: &EntryId,
    owner: Owner<'_>,
) -> Option<EntryId> {
    let removed = removal.removes()?;
    let unlinked = |kept: &Kept| (!view.is_linked(&kept.id)).then(|| before_it_links(view, kept));
    // It never links, so it never says anything.
    let removal_waits = unlinked(removal);
    if removal_waits == Some(None) {
        return None;
    }
    let Some(half) = view.kept(&removed).filter(|it| it.root == removal.root) else {
        return removal_waits.flatten().or(Some(removed));
    };
    let by_the_owner = votes(owner.nodes, &half.key)
        || view.session_keys(&owner.id, &owner.id).contains(&half.key);
    if !by_the_owner {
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
        // NOTE(ts): as in `link`, what is held of another root is not here.
        let previous = view.kept(&before).filter(|it| it.root == at.root);
        let Some(previous) = previous else {
            return Some(before);
        };
        if previous.chain != at.chain || previous.number.next() != Some(at.number) {
            return None;
        }
        at = previous;
    }
}

/// The statement a change is written under. `None` for a designated node of
/// the root's owner, which rests on nothing, and for the owner in person. What
/// a session rests on besides is in [`session::rests_on`].
pub const fn rests_on(change: &Change) -> Option<&EntryId> {
    match &change.by {
        ActsBy::Designation(_) => None,
        ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => Some(id),
        ActsBy::Session { grant, .. } => grant.as_ref(),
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
    pub fn is_cut_for_good(&self) -> bool {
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
            (Some(_), Some(_)) => Self {
                rests: self.rests.both(other.rests),
                ..self
            },
            (None, None) => Self {
                lapse: None,
                provisional: self.provisional || other.provisional,
                rests: self.rests.or(other.rests),
            },
        }
    }
}

/// How `kept` stands, whether or not the view holds it.
pub fn judge<V: View>(view: &V, kept: &Kept, now: WallTime) -> Judged {
    if let Err(verdict) = link(view, kept) {
        return Judged::of(false, unlinked(view, kept, verdict));
    }
    match admit(view, kept) {
        Admission::Unnamed(verdict) => Judged::of(false, verdict),
        Admission::Permitted | Admission::Not(Verdict::Withheld) => judge_force(view, kept, now),
        Admission::Not(verdict) => Judged::of(true, verdict),
    }
}

/// The answer to an entry that is not linked for the reason in `verdict`.
///
/// Whether a session allows an entry is read from the entry and the session
/// alone, and a session never changes. So one it does not allow is refused at
/// once, and nobody waits for the entries before it.
pub fn unlinked<V: View>(view: &V, kept: &Kept, verdict: Verdict) -> Verdict {
    if !matches!(verdict, Verdict::Pending(Awaiting::Predecessor { .. })) {
        return verdict;
    }
    match permit(view, kept) {
        Err(
            refused @ Verdict::Refused(
                Refusal::OutsideSessionRights
                | Refusal::NotTheSessionKey
                | Refusal::MigrationInSession,
            ),
        ) => refused,
        _ => verdict,
    }
}

/// How an entry in its chain stands that is permitted, or is a header alone.
pub fn judge_force<V: View>(view: &V, kept: &Kept, now: WallTime) -> Judged {
    if is_outdated_copy(view, kept) {
        return Judged::of(true, Verdict::Refused(Refusal::StaleRecordVersion));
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
    if let Some(proof) = session::acceptance(view, kept) {
        judged.rests.voters |= proof.is_past_fork;
        if !proof.is_in_force {
            judged.standing.verdict = Verdict::NotInForce(Lapse::SetAside {
                statement: proof.statement,
            });
            return judged;
        }
    }
    let force = match &kept.body {
        Body::Read(Content::Change(change)) => force_of(view, kept, change, now, &mut judged.reads),
        // NOTE(ts): it says which entries were one transaction, so it is worth
        // what a write of its session at this place is worth.
        Body::Read(Content::FinishedInSession(finished)) => {
            session::holds(view, kept, &finished.session, now, &mut judged.reads)
        }
        _ => return judged,
    };
    judged.standing.provisional = force.provisional;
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
    let Some(Decision { record, .. }) = change.authority.decision() else {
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
        .any(|carrier| {
            matches!(
                &carrier.body,
                Body::Read(Content::Change(change)) if change.motion_hash() == motion
            )
        })
}

/// Whether `kept` sits at or past the fork of its chain.
pub fn is_past_fork<V: View>(view: &V, kept: &Kept) -> bool {
    view.has_twin(kept)
        || view
            .fork_point(&kept.chain)
            .is_some_and(|fork| kept.number >= fork)
}

/// Whether a permitted statement or receipt is in force: it sits below the
/// fork of its chain, or a majority covers it.
///
/// What a person said themselves does not ask where it lies. The start of a
/// session carries their sign-in for its terms, and a statement through one a
/// proof that a voter accepted. The key that signed the entry lies with a
/// server, which could fork the chain when it likes, and take away what
/// voters confirmed on such a statement long before.
fn in_force<V: View>(view: &V, kept: &Kept) -> bool {
    if let Some(acceptance) = session::acceptance(view, kept) {
        return acceptance.is_in_force;
    }
    matches!(kept.statement(), Some(Statement::Session(_))) || counts(view, kept)
}

/// Whether an entry sits below the fork of its chain, or a majority covers it.
fn counts<V: View>(view: &V, kept: &Kept) -> bool {
    !is_past_fork(view, kept) || covered(view, kept)
}

/// Whether `kept` stands at or past the fork of its chain.
///
/// Receipts from a majority of the owner's voters decide it for any chain. The
/// key of a session needs less, since whoever holds it could sign a second
/// entry with an old number long after. There one voter is enough, as long as
/// none covers another branch.
///
/// This is asked of the chain and not of the entry. Else a header in it would
/// be held back, and what follows the header would stand.
fn covered<V: View>(view: &V, kept: &Kept) -> bool {
    let is_of_a_browser = || {
        view.is_browsed(&kept.chain)
            && owner(view, &kept.root).is_ok_and(|owner| !votes(owner.nodes, &kept.key))
    };
    has_majority(view, kept) || is_of_a_browser() && confirmed(view, kept) && !has_rival(view, kept)
}

/// Whether a voter of the owner covers an entry of the chain of `kept` that is
/// on another branch.
///
/// As in [`confirmed`], where the receipt lies says nothing. A head that this
/// node has not linked, past the number of `kept`, may be on either branch, and
/// no rival is known then.
fn has_rival<V: View>(view: &V, kept: &Kept) -> bool {
    let Ok(owner) = owner(view, &kept.root) else {
        return false;
    };
    let fork = view
        .fork_point(&kept.chain)
        .map_or(kept.number, |fork| fork.min(kept.number));
    let line = line_from(view, kept, fork);
    view.receipts_from(&kept.chain, fork)
        .iter()
        .filter_map(|id| view.kept(id))
        .filter(|signed| signed.root == kept.root && votes(owner.nodes, &signed.key))
        .filter_map(|signed| signed.receipt()?.head_in(&kept.chain))
        .any(|head| {
            if head.number < kept.number {
                line.get(&head.number) != Some(&head.entry)
            } else {
                matches!(reach(view, Some(head), kept), Reach::Off)
            }
        })
}

/// Whether receipts from a majority of the owner's voters cover this entry.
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
fn has_majority<V: View>(view: &V, kept: &Kept) -> bool {
    owner(view, &kept.root)
        .is_ok_and(|owner| is_majority(voters_for(view, kept, owner), owner.nodes.voters()))
}

/// How many voters of the owner speak for the branch of `kept` and name it, or
/// an entry that links back to it.
fn voters_for<V: View>(view: &V, kept: &Kept, owner: Owner<'_>) -> usize {
    let fork = view
        .fork_point(&kept.chain)
        .map_or(kept.number, |fork| fork.min(kept.number));
    let line = line_from(view, kept, fork);
    owner
        .nodes
        .members()
        .iter()
        .filter(|member| member.roles.votes())
        .filter(|member| {
            let signer = ChainId::of(&member.key, &kept.root);
            let words = view.words(&signer, &kept.chain, fork, kept.number);
            words.split_last().is_some_and(|(last, before)| {
                before
                    .iter()
                    .all(|word| line.get(&word.number) == Some(&word.entry))
                    && reaches(view, last, kept)
            })
        })
        .count()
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
        let speaking = voters_for(view, signed, owner);
        is_majority(speaking, owner.nodes.voters())
            || speaking > 0 && !votes(owner.nodes, &signed.key)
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
    // NOTE(ts): an entry of another root counts as one that is not held. Else
    // what a removal leaves would tell that it is.
    let tip = view.kept(&head.entry).filter(|tip| tip.root == target.root);
    let Some(tip) = tip.filter(|tip| view.is_linked(&tip.id)) else {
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
    if let ActsBy::Session { session, .. } = &change.by {
        let (mut force, span) = session::allows(view, kept, session, reads);
        let mut spans = vec![(session, span)];
        if let Some(grant) = rests_on(change) {
            let (granted, span) = allows(view, kept, grant, reads);
            force = force.and(granted.and(withdrawable(view, grant)));
            spans.push((grant, span));
        }
        // NOTE(ts): one receipt has to lie in every span. Two that lie in one
        // each would let the write count though the session was over before
        // the right began.
        return force.and(in_spans(view, kept, &spans, Daters::Voters, now, reads));
    }
    let Some(id) = rests_on(change) else {
        return Force::FINAL;
    };
    under(view, kept, id, now, reads).and(withdrawable(view, id))
}

/// Who may still withdraw the statement `id`.
fn withdrawable<V: View>(view: &V, id: &EntryId) -> Force {
    // Whoever may withdraw the statement could have done so.
    let lender = match view.kept(id).and_then(Kept::statement) {
        Some(Statement::Lending(lending)) => Some(lending.lender),
        _ => None,
    };
    Force {
        rests: Rests {
            lender,
            ..Rests::VOTERS
        },
        ..Force::FINAL
    }
}

/// Whether the statement `id` allowed `kept` at its point in its chain, and in
/// the time of the statement.
pub fn under<V: View>(
    view: &V,
    kept: &Kept,
    id: &EntryId,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let (force, span) = allows(view, kept, id, reads);
    if force.lapse.is_some() {
        return force;
    }
    // NOTE(ts): asked of who wrote, and not of what the statement is.
    let daters = if kept.session().is_some() {
        Daters::Voters
    } else {
        Daters::Signers
    };
    force.and(in_spans(view, kept, &[(id, span)], daters, now, reads))
}

/// Whether the statement `id` allowed `kept` at its point in its chain,
/// whenever that was, and the span that the statement gives.
///
/// A lending needs both halves in force: the lender's and one acceptance. The
/// removal of any acceptance withdraws the borrower's half, for good. If
/// another acceptance stood in for it, whoever delivers one late would give
/// back what was taken away.
fn allows<V: View>(view: &V, kept: &Kept, id: &EntryId, reads: &mut Reads) -> (Force, Span) {
    let set_aside = Force::lapsed(Lapse::SetAside { statement: *id }, Rests::VOTERS);
    let Some((stated, statement)) = view
        .kept(id)
        .and_then(|stated| Some((stated, stated.statement()?)))
    else {
        return (set_aside, Span::default());
    };
    let halves = match statement {
        Statement::Lending(_) => Some(view.acceptances_of(id)),
        _ => None,
    };
    let cuts: Vec<Cut<'_>> = std::iter::once(id)
        .chain(halves.iter().flatten())
        .flat_map(|id| removals(view, id))
        .collect();
    let mut force = uncut(view, kept, &cuts, reads);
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
    (force, statement.span())
}

/// Whose receipts say when an entry was there.
#[derive(Clone, Copy)]
pub enum Daters {
    Signers,
    /// For what is written in a session, against each span it has to lie in.
    /// Its key lies with a server, and a receipt that dates a write back keeps
    /// it for good. So the owner of the root says it through a node that may
    /// speak for them.
    Voters,
}

/// One removal, as it bears on an entry.
#[derive(Clone, Copy)]
pub struct Cut<'a> {
    pub removing: &'a Kept,
    pub removal: &'a Removal,
    /// The entry that let the removal reach the one it is asked about, when
    /// the removal alone does not. It restates a session under other keys of
    /// the provider. Whoever signed it made the cut.
    pub since: Option<&'a Kept>,
    /// It ends a session, and withdraws no statement that a change names.
    pub is_end: bool,
}

impl<'a> Cut<'a> {
    pub fn of(removing: &'a Kept) -> Option<Self> {
        match removing.statement()? {
            Statement::Removal(removal) => Some(Self {
                removing,
                removal,
                since: None,
                is_end: false,
            }),
            _ => None,
        }
    }

    /// The entries that make the cut. A signer knew of it once it named each.
    fn made(&self) -> impl Iterator<Item = Named> {
        let is_end = self.is_end;
        let made = std::iter::once(self.removing).chain(self.since);
        made.map(move |one| {
            if is_end {
                Named::End(one.id)
            } else {
                Named::Removal(one.id)
            }
        })
    }

    /// Whether a last entry that the removal names cuts finished work too. It
    /// does when a voter of the root's owner signed the removal, and when the
    /// voters of a lender withdraw what they lent. Anybody else ends a
    /// session, or speaks through one, and one key is all it takes.
    fn is_the_owners<V: View>(&self, view: &V, kept: &Kept) -> bool {
        let Removed::Statement(removed) = self.removal.removes;
        let lent = || {
            matches!(self.removing.body, Body::Read(Content::Statement(_)))
                && matches!(
                    view.kept(&removed).and_then(Kept::statement),
                    Some(Statement::Lending(_))
                )
        };
        self.since.is_none()
            && (owner(view, &kept.root).is_ok_and(|owner| votes(owner.nodes, &self.removing.key))
                || lent())
    }
}

/// The permitted removals of the statement `id`, in the order of their ids.
///
/// NOTE(ts): a removal cuts wherever it lies in its signer's chain, past a
/// fork and uncovered too. If a fork set it aside, any second entry with its
/// number would give back what it took away.
fn removals<'a, V: View>(view: &'a V, id: &EntryId) -> Vec<Cut<'a>> {
    view.removals_of(id)
        .iter()
        .filter_map(|removal| Cut::of(view.kept(removal)?))
        .collect()
}

/// Whether every one of `cuts` leaves `kept` standing.
///
/// Each removal decides alone, and two leave what both leave. One that names
/// the last entry of this chain cuts everything past it, whatever a receipt
/// covers. One that names none leaves the work that was finished, and so does
/// one that is not [`Cut::is_the_owners`], whatever it names.
pub fn uncut<V: View>(view: &V, kept: &Kept, cuts: &[Cut<'_>], reads: &mut Reads) -> Force {
    let mut force = Force::FINAL;
    let mut finishing = None;
    for cut in cuts {
        let reached = cut
            .removal
            .last_in(&kept.chain)
            .map(|last| reach(view, Some(last), kept));
        let left = match reached {
            Some(Reach::On) => Force::FINAL,
            Some(reached) if cut.is_the_owners(view, kept) => left_by(cut, reached),
            reached => {
                let receipts = finishing.get_or_insert_with(|| first_words(view, kept));
                let left = finished(view, receipts, cut, reads);
                // NOTE(ts): the entry it names may never come, and whoever
                // signed it can name what it likes. So finished work does not
                // wait to learn where that entry lies.
                match reached {
                    Some(reached @ Reach::Unknown) if left.lapse.is_some() => left_by(cut, reached),
                    _ => left,
                }
            }
        };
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
const fn left_by(cut: &Cut<'_>, reached: Reach) -> Force {
    match reached {
        Reach::On => Force::FINAL,
        Reach::Unknown => Force {
            provisional: true,
            ..Force::FINAL
        },
        Reach::Off => cut_by(cut, Rests::NOBODY),
    }
}

const fn cut_by(cut: &Cut<'_>, rests: Rests) -> Force {
    let Removed::Statement(statement) = cut.removal.removes;
    Force::lapsed(
        Lapse::Removed {
            statement,
            removal: cut.removing.id,
        },
        rests,
    )
}

/// The receipts that cover `kept`, each with the entry it is, wherever their
/// chains fork.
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
        })
}

/// Whether a voter of the owner confirmed `kept`. As for finished work, a fork
/// of that voter's chain takes nothing back.
fn confirmed<V: View>(view: &V, kept: &Kept) -> bool {
    !first_words(view, kept).is_empty()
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
        .map(|(signed, _)| signed)
        .filter(|signed| votes(owner.nodes, &signed.key))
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

/// Whether the signer of the receipt `by` knew of what `named` says: that
/// receipt names it, or one before it on its own branch does. Where the removal
/// lies, and which heads the signer names, say nothing.
fn knew<V: View>(view: &V, by: &Kept, named: Named, reads: &mut Reads) -> bool {
    reads.knew.push((by.chain, named, by.number));
    view.namings(&by.chain, &named)
        .iter()
        .filter_map(|id| view.kept(id))
        .any(|naming| reaches(view, &by.head(), naming))
}

/// What a removal that names no entry of a chain leaves there: the work that
/// one of `receipts` covers and whose signer did not know of the removal. No
/// clock is read.
fn finished<V: View>(view: &V, receipts: &[&Kept], cut: &Cut<'_>, reads: &mut Reads) -> Force {
    if receipts
        .iter()
        .any(|signed| cut.made().any(|one| !knew(view, signed, one, reads)))
    {
        reads.dated(Dating::Settled);
        return Force::FINAL;
    }
    reads.dated(Dating::Open);
    cut_by(cut, Rests::VOTERS)
}

/// Whether an entry was written inside the span of each statement it rests on.
///
/// A receipt that counts ([`dates`]), from one of the `daters` of the root's
/// owner, that covers the entry and is dated inside every span says it was.
/// Failing that, one dated after an end says it was not. Failing both, the
/// node's clock answers, and that answer is provisional. The writer's own date
/// is never read.
fn in_spans<V: View>(
    view: &V,
    kept: &Kept,
    spans: &[(&EntryId, Span)],
    daters: Daters,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    // The spans lie over each other from the last start to the first end.
    let start = spans
        .iter()
        .filter_map(|(id, span)| Some((span.not_before?, *id)))
        .max_by_key(|(start, _)| *start);
    let end = spans
        .iter()
        .filter_map(|(id, span)| Some((span.not_after?, *id)))
        .min_by_key(|(end, _)| *end);
    let shared = Span {
        not_before: start.map(|(start, _)| start),
        not_after: end.map(|(end, _)| end),
    };
    if !shared.is_bounded() {
        return Force::FINAL;
    }
    let rests = match daters {
        Daters::Signers => Rests::SIGNERS,
        Daters::Voters => Rests::VOTERS,
    };
    let counts = |signed: &Kept| match daters {
        Daters::Signers => true,
        Daters::Voters => {
            owner(view, &signed.root).is_ok_and(|owner| votes(owner.nodes, &signed.key))
        }
    };
    let mut late = false;
    for (_, receipt) in
        covering(view, kept).filter(|(signed, _)| counts(signed) && dates(view, signed))
    {
        if shared.is_late(receipt.time) {
            late = true;
        } else if !shared.is_early(receipt.time) {
            reads.dated(Dating::Settled);
            return Force::FINAL;
        }
    }
    let expired = |statement: &EntryId| {
        Force::lapsed(
            Lapse::Expired {
                statement: *statement,
            },
            rests,
        )
    };
    if let (true, Some((end, statement))) = (late, end) {
        reads.dated(Dating::Late(end));
        return expired(statement);
    }
    reads.dated(Dating::Open);
    reads.wakes.extend(start.map(|(start, _)| start.0));
    reads
        .wakes
        .extend(end.and_then(|(end, _)| end.0.checked_add(1)));
    match (start, end) {
        (_, Some((_, statement))) if shared.is_late(now) => expired(statement),
        (Some((_, statement)), _) if shared.is_early(now) => Force::lapsed(
            Lapse::NotYet {
                statement: *statement,
            },
            rests,
        ),
        _ => Force {
            provisional: true,
            rests,
            ..Force::FINAL
        },
    }
}
