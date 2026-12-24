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
//! own signer's chain counts there. A statement or a receipt is in force
//! when it is permitted and stands that way. A removal is in force once it is
//! permitted, wherever its chain forks, so a fork takes away and never gives
//! back. A change stands when the statement it names is in force, no removal
//! cuts it, and its time is inside the statement's span.
//!
//! A node that holds an entry as a header knows less, and says so. While the
//! content of such an entry could change an answer, the answer names the
//! entry in [`Standing::lacks`]. An accepted write is provisional as well
//! until a receipt of a voter covers it.
//!
//! The rules are written once, over [`View`]. [`reference`] answers a view by
//! reading the whole set each time. [`engine`] answers the same view from
//! indexes it keeps up to date, and judges again only what an arrival can
//! change.

pub mod engine;
pub mod reference;
pub mod session;

use myko_entry::{
    Access, ActsBy, Authority, CONTROL, ChainHead, ChainId, Change, Content, Control, Delivery,
    Durable, EntryId, FoundPrincipal, Grant, Holder, ListVersion, Malformed, NodeId, NodeList,
    Opened, Place, PrincipalId, PublicKey, Receipt, Removal, Removed, Roles, Root, RuleSet,
    Sequence, Span, Statement, WallTime, is_majority,
};
use myko_journal::Shelf;

use crate::verdict::{Awaiting, Fork, Lapse, Missing, Refusal, Verdict};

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
    /// can tell. There may be more than one. The next is named when the
    /// content of this one arrives.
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

    /// Whether the entry is accepted, and neither the clock nor the content
    /// of an entry the node already holds can take that back. A node that
    /// holds every entry whole then accepts it as well.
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
    /// A kind this build does not read.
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

    pub(crate) fn statement(&self) -> Option<&Statement> {
        match &self.body {
            Body::Read(Content::Statement(statement)) => Some(statement),
            Body::Read(Content::Through(through)) => Some(&through.statement),
            _ => None,
        }
    }

    /// The statement this entry would withdraw.
    pub(crate) fn removes(&self) -> Option<EntryId> {
        match self.statement()? {
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                Some(removed)
            }
            _ => None,
        }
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

    /// The head that the latest receipt below the fork of `signer` names for
    /// `chain`.
    fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead>;

    /// The receipts that name a head for `chain` at `number` or later.
    fn receipts_from(&self, chain: &ChainId, number: Sequence) -> Vec<EntryId>;

    /// The permitted statements, under whatever root, that a voter accepts the
    /// proof in `entry`.
    fn proofs_accepted(&self, entry: &EntryId) -> Vec<EntryId>;

    /// The permitted statements of a session with the terms that `session`
    /// states, under its root. `session` is one of them.
    fn same_session(&self, session: &EntryId) -> Vec<EntryId>;

    /// Whether any chain that `key` signs, under whatever root, has a fork.
    fn is_key_forked(&self, key: &PublicKey) -> bool;

    /// The keys of the sessions of `person` under `owner`, in order and each
    /// once. The first with a hidden entry is the one an answer names.
    fn session_keys(&self, owner: &PrincipalId, person: &PrincipalId) -> Vec<PublicKey>;

    /// The receipts in the chain of `signer`, up to `number` there, that name
    /// a head for `chain`.
    fn receipts_by(&self, signer: &ChainId, chain: &ChainId, number: Sequence) -> Vec<EntryId>;

    /// The first entry in the chain of `key` under `root` whose content this
    /// node does not know.
    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId>;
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
fn votes(nodes: &NodeList, key: &PublicKey) -> bool {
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
        Authority::Strict(decision) if decision.list != ListVersion::FIRST => {
            Err(Verdict::Unjudged(Missing::ListChange))
        }
        Authority::Strict(decision) => {
            let ballot = change.ballot(owner.id, *root, decision.record, decision.list);
            owner
                .nodes
                .verify_majority(&ballot, decision.votes())
                .map_err(|refused| Verdict::Refused(Refusal::NoMajority(refused)))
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
    // One signature is enough until strict commit asks for a majority. A
    // node that only signs receipts speaks for nobody. A person speaks for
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
        return Err(Verdict::Refused(Refusal::NotAStatement));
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
            let theirs = principal(view, &change.made_for).ok_or(Verdict::Pending(
                Awaiting::Founding(Root::Principal(change.made_for)),
            ))?;
            if !designated_as(&theirs.nodes, &change.writer, key) {
                return refused(Refusal::NotDesignated);
            }
            granted(view, grant, root, change)
        }
        ActsBy::Session {
            session,
            grant,
            proof,
        } => {
            let used = session::used(view, kept, session, owner)?;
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
    if grant.allows(Access::Write, &change.ty, &change.subject) {
        Ok(())
    } else {
        Err(Verdict::Refused(Refusal::OutsideGrant))
    }
}

/// Whether a later receipt can change what receipts said of an entry's time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dating {
    /// The judgment read no receipt.
    #[default]
    Unread,
    /// A receipt decided it. Only the loss of that receipt, by a fork of its
    /// signer's chain, or an earlier word of its signer changes it.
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
    /// a receipt where receipts decide a fork.
    voters: bool,
    /// The receipt signers of the root's owner, by a receipt that dates the
    /// entry or shows what its signer had seen.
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
    /// Each time it asked what a signer had seen of a chain: the signer's
    /// chain, that chain, and the number up to which the signer's was read.
    pub seen: Vec<(ChainId, ChainId, Sequence)>,
}

impl Reads {
    fn dated(&mut self, dating: Dating) {
        self.dating = self.dating.max(dating);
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
    // NOTE(ts): every voter signs receipts, so the signers include them.
    let mut asked = [
        rests
            .signers
            .then(|| hidden(owner.nodes, Roles::signs_receipts)),
        rests.voters.then(|| hidden(owner.nodes, Roles::votes)),
        rests.lender.map(|lender| {
            principal(view, &lender).and_then(|lender| hidden(&lender.nodes, Roles::votes))
        }),
        rests
            .session
            .map(|session| session::hidden_end(view, &session)),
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
    };
    let Some(lacked) = standing.lacks else {
        return standing;
    };
    match standing.verdict {
        Verdict::Refused(_) | Verdict::Pending(_) => {
            standing.verdict = Verdict::Pending(Awaiting::Content(lacked));
        }
        Verdict::Accepted if !standing.provisional => {
            standing.provisional =
                !covering(view, kept).any(|(signed, _)| votes(owner.nodes, &signed.key));
        }
        _ => {}
    }
    standing
}

/// An entry under `root` that this node holds as a header alone and that may
/// speak for `id`: one of a voter, or of the principal's own session.
fn hidden_word_of<V: View>(view: &V, root: &Root, id: &PrincipalId) -> Option<EntryId> {
    let voters = principal(view, id)
        .into_iter()
        .flat_map(|founding| founding.nodes.members())
        .filter(|member| member.roles.votes())
        .map(|member| member.key);
    let sessions = owner(view, root)
        .into_iter()
        .flat_map(|owner| view.session_keys(&owner.id, id));
    voters
        .chain(sessions)
        .find_map(|key| view.hidden_in(root, &key))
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

    /// The force of an entry that needs both. Of two lapses, one that nothing
    /// could change is the answer.
    fn and(self, other: Self) -> Self {
        match (self.lapse, other.lapse) {
            (Some(_), None) => self,
            (None, Some(_)) => other,
            (Some(_), Some(_)) if self.rests == Rests::NOBODY => self,
            (Some(_), Some(_)) if other.rests == Rests::NOBODY => other,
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
            refused @ Verdict::Refused(Refusal::OutsideSessionRights | Refusal::NotTheSessionKey),
        ) => refused,
        _ => verdict,
    }
}

/// How an entry in its chain stands that is permitted, or is a header alone.
pub fn judge_force<V: View>(view: &V, kept: &Kept, now: WallTime) -> Judged {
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
    let Body::Read(Content::Change(change)) = &kept.body else {
        return judged;
    };
    let force = force_of(view, kept, change, now, &mut judged.reads);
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
    judged.reads.seen.sort_unstable();
    judged.reads.seen.dedup();
    judged
}

/// Whether `kept` sits at or past the fork of its chain.
fn is_past_fork<V: View>(view: &V, kept: &Kept) -> bool {
    view.has_twin(kept)
        || view
            .fork_point(&kept.chain)
            .is_some_and(|fork| kept.number >= fork)
}

/// Whether a permitted entry is in force as evidence: it sits below the fork
/// of its chain, or a majority covers it. One with a proof needs the
/// acceptance of the proof in force as well.
fn in_force<V: View>(view: &V, kept: &Kept) -> bool {
    counts(view, kept)
        && session::acceptance(view, kept).is_none_or(|acceptance| acceptance.is_in_force)
}

/// Whether an entry sits below the fork of its chain, or a majority covers it.
fn counts<V: View>(view: &V, kept: &Kept) -> bool {
    !is_past_fork(view, kept) || covered(view, kept)
}

/// Whether receipts from a majority of the owner's voters cover this entry.
/// Two majorities share a voter, and a signer names one entry at one number,
/// so at most one branch of a fork is covered.
///
/// A receipt from a signer with no vote never counts here. If it did, adding
/// a receipt signer would change which branch stands. A receipt at or past
/// the fork of its own signer's chain never counts either, so this asks
/// nothing about whether a receipt is covered.
fn covered<V: View>(view: &V, kept: &Kept) -> bool {
    let Ok(owner) = owner(view, &kept.root) else {
        return false;
    };
    let covering = owner
        .nodes
        .members()
        .iter()
        .filter(|member| member.roles.votes())
        .filter(|member| {
            view.counted_head(&ChainId::of(&member.key, &kept.root), &kept.chain)
                .is_some_and(|head| reaches(view, &head, kept))
        })
        .count();
    is_majority(covering, owner.nodes.voters())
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
    // Whoever may withdraw the statement could have done so.
    let withdrawn_by = |lender| Force {
        rests: Rests {
            lender,
            ..Rests::VOTERS
        },
        ..Force::FINAL
    };
    let id = match &change.by {
        // A designated node of the root's owner rests on nothing.
        ActsBy::Designation(_) => return Force::FINAL,
        ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => id,
        ActsBy::Session { session, grant, .. } => {
            let force = session::holds(view, kept, session, now, reads);
            let Some(grant) = grant else {
                return force;
            };
            return force
                .and(under(view, kept, grant, now, reads))
                .and(withdrawn_by(None));
        }
    };
    let force = under(view, kept, id, now, reads);
    // NOTE(ts): asked of a lapsed entry too. A lapse that a receipt could
    // still undo hides no removal, which nothing undoes.
    match view.kept(id).and_then(Kept::statement) {
        Some(Statement::Lending(lending)) => force
            .and(borrowed(view, kept, id, reads))
            .and(withdrawn_by(Some(lending.lender))),
        _ => force.and(withdrawn_by(None)),
    }
}

/// Whether the borrower's half of a lending allowed `kept`.
///
/// One acceptance that stands is enough. The removal of any acceptance
/// withdraws the borrower's half, for good. If another acceptance stood in
/// for it, whoever delivers one late would give back what was taken away.
fn borrowed<V: View>(view: &V, kept: &Kept, lending: &EntryId, reads: &mut Reads) -> Force {
    let acceptances = view.acceptances_of(lending);
    let accepted = acceptances
        .iter()
        .filter_map(|id| view.kept(id))
        .any(|half| in_force(view, half));
    let half = if accepted {
        Force {
            rests: Rests::VOTERS,
            ..Force::FINAL
        }
    } else {
        Force::lapsed(
            Lapse::SetAside {
                statement: *lending,
            },
            Rests::VOTERS,
        )
    };
    acceptances
        .iter()
        .flat_map(|id| removals(view, id))
        .fold(half, |force, (removing, removal)| {
            force.and(leaves(view, kept, (removing, removal), None, reads))
        })
}

/// Whether the statement `id` allowed `kept` at its point in its chain.
pub fn under<V: View>(
    view: &V,
    kept: &Kept,
    id: &EntryId,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let set_aside = Force::lapsed(Lapse::SetAside { statement: *id }, Rests::VOTERS);
    let Some(stated) = view.kept(id) else {
        return set_aside;
    };
    let Some(statement) = stated.statement() else {
        return set_aside;
    };
    let mut force = uncut(view, kept, id, reads);
    // NOTE(ts): receipts can bring a statement past a fork in force. Nothing
    // undoes a removal, so a removal is the reason that is given.
    if !in_force(view, stated) {
        force = set_aside.and(force);
    }
    let span = statement.span();
    if !span.is_bounded() || force.lapse.is_some() {
        return force;
    }
    force.and(in_span(view, kept, id, span, now, reads))
}

/// The permitted removals of the statement `id`.
///
/// NOTE(ts): a removal cuts wherever it lies in its signer's chain, past a
/// fork and uncovered too. If a fork set it aside, any second entry with its
/// number would give back what it took away.
fn removals<'a, V: View>(view: &'a V, id: &EntryId) -> Vec<(&'a Kept, &'a Removal)> {
    view.removals_of(id)
        .iter()
        .filter_map(|removal| {
            let removing = view.kept(removal)?;
            match removing.statement()? {
                Statement::Removal(removal) => Some((removing, removal)),
                _ => None,
            }
        })
        .collect()
}

/// Whether every removal of the statement `id` leaves `kept` standing.
///
/// Each removal decides alone. Past the entry it names for this chain
/// nothing stands, whatever a receipt covers and whichever arrived first.
/// Two removals leave what both leave.
fn uncut<V: View>(view: &V, kept: &Kept, id: &EntryId, reads: &mut Reads) -> Force {
    removals(view, id)
        .into_iter()
        .fold(Force::FINAL, |force, (removing, removal)| {
            force.and(leaves(view, kept, (removing, removal), None, reads))
        })
}

/// What one removal leaves of `kept`.
///
/// Only a voter of the root's owner cuts what a voter of the owner has
/// confirmed. A removal by anybody else, a session's key among them, leaves
/// what was finished before: see [`finished`]. A lender that names no last
/// entry leaves what any receipt signer of the borrower has confirmed.
///
/// `since` is the entry that let the removal reach `kept`, when the removal
/// alone does not. Whoever signed that entry made the cut, and not the voter.
fn leaves<V: View>(
    view: &V,
    kept: &Kept,
    (removing, removal): (&Kept, &Removal),
    since: Option<&Kept>,
    reads: &mut Reads,
) -> Force {
    let last = removal.last_in(&kept.chain);
    let force = left_by(removing, removal, reach(view, last, kept));
    if force.lapse.is_none() {
        return force;
    }
    let Removed::Statement(removed) = removal.removes;
    let lent = matches!(
        view.kept(&removed).and_then(Kept::statement),
        Some(Statement::Lending(_))
    );
    let made = || std::iter::once(removing).chain(since);
    if lent && last.is_none() {
        return finished(view, kept, made, Rests::SIGNERS, force, reads);
    }
    let by_a_voter =
        || owner(view, &kept.root).is_ok_and(|owner| votes(owner.nodes, &removing.key));
    if since.is_none() && by_a_voter() {
        return force;
    }
    finished(view, kept, made, Rests::VOTERS, force, reads)
}

/// What one removal leaves of an entry that lies at `reached` against the
/// last entry it names. Nothing that arrives later gives back what it cuts.
const fn left_by(removing: &Kept, removal: &Removal, reached: Reach) -> Force {
    match reached {
        Reach::On => Force::FINAL,
        Reach::Unknown => Force {
            provisional: true,
            ..Force::FINAL
        },
        Reach::Off => {
            let Removed::Statement(statement) = removal.removes;
            Force::lapsed(
                Lapse::Removed {
                    statement,
                    removal: removing.id,
                },
                Rests::NOBODY,
            )
        }
    }
}

/// Whether the signer of `by` had seen `what` when it signed `by`: its own
/// chain up to there holds `what`, or a receipt that names a head reaching
/// it. What a signer once named it has seen, whatever its later receipts
/// leave out. A head the node has not linked may reach it, and counts. `by`
/// lies below the fork of its chain, so every entry with a lower number is
/// one it links back to.
fn had_seen<V: View>(view: &V, by: &Kept, what: &Kept, reads: &mut Reads) -> bool {
    let holds = |head: &ChainHead, of: &Kept| !matches!(reach(view, Some(head), of), Reach::Off);
    reads.seen.push((by.chain, what.chain, by.number));
    holds(&by.head(), what)
        || view
            .receipts_by(&by.chain, &what.chain, by.number)
            .iter()
            .filter_map(|id| view.kept(id))
            .filter_map(Kept::receipt)
            .flat_map(Receipt::heads)
            .any(|head| holds(head, what))
}

/// The receipts in force that cover `kept`, each with the entry it is.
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
                && in_force(view, signed)
                && receipt
                    .heads()
                    .iter()
                    .any(|head| head.chain == kept.chain && reaches(view, head, kept))
        })
}

/// Whether a receipt in force of a voter of the owner covers `kept`.
fn confirmed<V: View>(view: &V, kept: &Kept) -> bool {
    owner(view, &kept.root)
        .is_ok_and(|owner| covering(view, kept).any(|(signed, _)| votes(owner.nodes, &signed.key)))
}

/// Whether work was finished before somebody who may not cut finished work
/// withdrew what it rests on. `made` is what they signed, and `cut` is the
/// answer when it was not.
///
/// It was when a receipt in force of one of `rests`, the owner's voters or
/// its receipt signers, covers it, and whoever signed that receipt had not
/// seen all of `made`. A signer names the last entry of every chain it holds, so its
/// later receipts say nothing of what came first. No clock is read.
///
/// A receipt at or past the fork of its signer's chain does not answer, even
/// when a majority covers it. A signer that named the removal could sign on
/// another branch as if it had not.
fn finished<'a, V: View, M: Iterator<Item = &'a Kept>>(
    view: &V,
    kept: &Kept,
    made: impl Fn() -> M,
    rests: Rests,
    cut: Force,
    reads: &mut Reads,
) -> Force {
    let Ok(owner) = owner(view, &kept.root) else {
        return cut;
    };
    let mut receipts: Vec<&Kept> = covering(view, kept)
        .map(|(signed, _)| signed)
        .filter(|signed| !is_past_fork(view, signed))
        .filter(|signed| rests.signers || votes(owner.nodes, &signed.key))
        .collect();
    receipts.sort_unstable_by_key(|signed| (signed.number, signed.id));
    // NOTE(ts): a signer that had seen the removal at one receipt had seen it
    // at every later one, so the first of each chain answers for the rest.
    let mut asked: Vec<&Kept> = Vec::new();
    for signed in receipts {
        if asked
            .iter()
            .any(|earlier| matches!(reach(view, Some(&signed.head()), earlier), Reach::On))
        {
            continue;
        }
        if !made().all(|one| had_seen(view, signed, one, reads)) {
            reads.dated(Dating::Settled);
            return Force {
                rests,
                ..Force::FINAL
            };
        }
        asked.push(signed);
    }
    reads.dated(Dating::Open);
    Force { rests, ..cut }
}

/// Whether an entry was written inside the span of the statement it rests
/// on.
///
/// A receipt in force, from a receipt signer of the root's owner, that
/// covers the entry and is dated inside the span says it was. Failing that,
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
    for (_, receipt) in covering(view, kept) {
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
