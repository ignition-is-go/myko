//! Standing: how each entry a node keeps stands.
//!
//! Standing is a function of the set of entries the node keeps and, for a
//! provisional answer alone, of the node's clock. The order the entries
//! arrived in plays no part. The node lists it reads are the foundings in
//! that set.
//!
//! The function has two steps, and neither reads its own answer.
//!
//! Admission. An entry is admitted when its rule set is current, the entry
//! before it in its chain is admitted, and its content is what its signer may
//! write: a founding, a designated node's change, a change that rests on an
//! admitted statement, a statement its signer may make, a receipt of a
//! receipt signer. Admission only ever asks whether other entries are
//! admitted, so the admitted set is the smallest one that satisfies the rule
//! and more entries never shrink it. An entry that is not admitted is
//! quarantined, and it is evidence of nothing.
//!
//! Force. A chain forks at the lowest number that holds two admitted entries.
//! An admitted entry below that number is judged as if there were no fork. An
//! entry at or past it stands only while receipts from a majority of the
//! owner's voters cover it, and only a receipt below the fork of its own
//! signer's chain counts there. A statement, a removal or a receipt is in
//! force when it is admitted and stands that way. A change stands when what
//! it rests on is in force, no removal in force cuts it, and its time is
//! inside the statement's span.
//!
//! The rules are written once, over [`View`]. [`reference`] answers a view by
//! reading the whole set each time. [`engine`] answers the same view from
//! indexes it keeps up to date, and judges again only what an arrival can
//! change.

pub mod engine;
pub mod reference;

use myko_entry::{
    Access, ActsBy, Authority, ChainHead, ChainId, Change, Content, Control, Delivery, Durable,
    EntryId, FoundPrincipal, Holder, ListVersion, Malformed, NodeId, NodeList, Opened, Place,
    PrincipalId, PublicKey, Receipt, Removed, Root, RuleSet, Sequence, Span, Statement, WallTime,
    is_majority,
};
use myko_journal::Shelf;

use crate::verdict::{Awaiting, Fork, Lapse, Missing, Refusal, Verdict};

/// How one kept entry stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub verdict: Verdict,
    /// The entry is accepted, and this node's clock or an entry it does not
    /// hold yet can still take that back. It is shown as not yet final.
    pub provisional: bool,
}

impl Standing {
    /// The shelf a kept entry with this standing lies on. A kept entry is
    /// never dropped, so one that is refused now lies in quarantine.
    #[must_use]
    pub const fn shelf(&self) -> Shelf {
        match self.verdict {
            Verdict::Accepted | Verdict::Withheld => Shelf::Accepted,
            Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_) => Shelf::Held,
            Verdict::Pending(_)
            | Verdict::Unjudged(_)
            | Verdict::Refused(_)
            | Verdict::Duplicate => Shelf::Quarantined,
        }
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

    pub(crate) fn statement(&self) -> Option<&Statement> {
        match &self.body {
            Body::Read(Content::Statement(statement)) => Some(statement),
            _ => None,
        }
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

/// What the rules ask about the kept set. Every answer is about admitted
/// entries, except [`View::kept`]. Every list is in entry id order.
pub trait View {
    fn kept(&self, id: &EntryId) -> Option<&Kept>;

    fn is_admitted(&self, id: &EntryId) -> bool;

    /// The admitted founding of `root`.
    fn founding(&self, root: &Root) -> Option<&Kept>;

    /// The grants under `root` that a principal holds.
    fn grants_to(&self, root: &Root, holder: &PrincipalId) -> Vec<EntryId>;

    /// The borrower's halves of a lending.
    fn acceptances_of(&self, lending: &EntryId) -> Vec<EntryId>;

    fn removals_of(&self, statement: &EntryId) -> Vec<EntryId>;

    /// Whether a statement under `root` names `node`: an acts-for statement,
    /// a lending or a grant of that node, or a grant to a principal whose
    /// founding lists it.
    fn names(&self, root: &Root, node: &NodeId) -> bool;

    /// The lowest number of `chain` that holds two entries.
    fn fork_point(&self, chain: &ChainId) -> Option<Sequence>;

    /// Whether another entry has the chain and the number of `kept`.
    fn has_twin(&self, kept: &Kept) -> bool;

    /// The head that the latest receipt below the fork of `signer` names for
    /// `chain`.
    fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead>;

    /// The receipts that name a head for `chain`.
    fn receipts_naming(&self, chain: &ChainId) -> Vec<EntryId>;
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

/// Whether `kept` is admitted, given what else is. The error is the verdict
/// of an entry that is not.
pub fn admit<V: View>(view: &V, kept: &Kept) -> Result<(), Verdict> {
    if kept.rules != RuleSet::CURRENT {
        return Err(Verdict::Pending(Awaiting::Rules(kept.rules)));
    }
    if let Some(before) = &kept.before {
        match view.kept(before) {
            Some(previous) if view.is_admitted(before) => {
                if previous.chain != kept.chain || previous.number.next() != Some(kept.number) {
                    return Err(Verdict::Refused(Refusal::BrokenLink));
                }
            }
            _ => {
                return Err(Verdict::Pending(Awaiting::Predecessor {
                    chain: kept.chain,
                    number: kept.number.previous().unwrap_or(Sequence::FIRST),
                }));
            }
        }
    }
    match &kept.body {
        Body::Withheld => Ok(()),
        Body::Unread(kind) => Err(Verdict::Pending(Awaiting::Reader(kind.clone()))),
        Body::Malformed(malformed) => Err(Verdict::Refused(Refusal::Malformed(malformed.clone()))),
        Body::Read(content) => admit_content(view, kept, content),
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

fn admit_content<V: View>(view: &V, kept: &Kept, content: &Content) -> Result<(), Verdict> {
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
        Content::Statement(statement) => admit_statement(view, kept, statement, owner),
        Content::Change(change) => {
            admit_change(view, kept, change, owner)?;
            agreed(change, owner, &kept.root)
        }
    }
}

/// Whether the signer of a statement may state it under the root.
fn admit_statement<V: View>(
    view: &V,
    kept: &Kept,
    statement: &Statement,
    owner: Owner<'_>,
) -> Result<(), Verdict> {
    let (key, root) = (&kept.key, &kept.root);
    // NOTE(ts): a statement for a principal is signed by one of its voters.
    // One signature is enough until strict commit asks for a majority. A
    // node that only signs receipts speaks for nobody.
    let signed_by = |nodes: &NodeList| {
        if votes(nodes, key) {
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
            if stated.key != *key || NodeId::of_first_key(key) != stated.node {
                Err(Verdict::Unjudged(Missing::KeyReplacement))
            // NOTE(ts): any key can write a well-formed statement of its own
            // node id. It waits like any ungranted write until the owner's
            // list or an admitted statement under the root names the node.
            } else if owner.nodes.member(&stated.node).is_some() || view.names(root, &stated.node) {
                Ok(())
            } else {
                Err(Verdict::Pending(Awaiting::Naming(stated.node)))
            }
        }
        Statement::ActsFor(acts) if acts.principal != owner.id => {
            Err(Verdict::Refused(Refusal::Misplaced))
        }
        Statement::ActsFor(_) | Statement::Grant(_) => signed_by(owner.nodes),
        Statement::Lending(lending) if lending.borrower != owner.id => {
            Err(Verdict::Refused(Refusal::Misplaced))
        }
        Statement::Lending(lending) => {
            let lender = principal(view, &lending.lender).ok_or(Verdict::Pending(
                Awaiting::Founding(Root::Principal(lending.lender)),
            ))?;
            signed_by(&lender.nodes)?;
            if lender.nodes.member(&lending.node).is_some() {
                Ok(())
            } else {
                Err(Verdict::Refused(Refusal::NotTheirNode))
            }
        }
        // NOTE(ts): the signer is checked before the lending is read, so a
        // node that is not the borrower's learns nothing by asking.
        Statement::LendingAccepted(accepted) => {
            signed_by(owner.nodes)?;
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
                removed => signed_by(speaker(view, removed, owner).map_err(Verdict::Pending)?),
            }
        }
    }
}

/// The statement `id`, when it is admitted under `root` with its content.
/// Otherwise the verdict of an entry that rests on it.
fn named<'a, V: View>(view: &'a V, id: &EntryId, root: &Root) -> Result<&'a Statement, Verdict> {
    let waiting = Verdict::Pending(Awaiting::Statement(*id));
    let Some(kept) = view.kept(id) else {
        return Err(waiting);
    };
    if kept.root != *root {
        return Err(Verdict::Refused(Refusal::NotAStatement));
    }
    if !view.is_admitted(id) {
        return Err(waiting);
    }
    match &kept.body {
        Body::Read(Content::Statement(statement)) => Ok(statement),
        Body::Read(_) => Err(Verdict::Refused(Refusal::NotAStatement)),
        Body::Withheld | Body::Unread(_) | Body::Malformed(_) => Err(waiting),
    }
}

/// The node list of the principal a statement speaks for. A lending speaks
/// for its lender, and every other statement for the owner of its root.
fn speaker<'a, V: View>(
    view: &'a V,
    statement: &Statement,
    owner: Owner<'a>,
) -> Result<&'a NodeList, Awaiting> {
    match statement {
        Statement::Lending(lending) => principal(view, &lending.lender)
            .map(|lender| &lender.nodes)
            .ok_or(Awaiting::Founding(Root::Principal(lending.lender))),
        _ => Ok(owner.nodes),
    }
}

/// Whether the writer of a change may make it under the root, as far as
/// admission asks: who it is and what it rests on. Whether what it rests on
/// is in force is asked later, of an admitted change.
fn admit_change<V: View>(
    view: &V,
    kept: &Kept,
    change: &Change,
    owner: Owner<'_>,
) -> Result<(), Verdict> {
    let (key, root) = (&kept.key, &kept.root);
    let refused = |refusal: Refusal| Err(Verdict::Refused(refusal));
    match &change.by {
        ActsBy::Designation(list) if *list != ListVersion::FIRST => {
            Err(Verdict::Unjudged(Missing::ListChange))
        }
        ActsBy::Designation(_) if change.made_for == owner.id => {
            if designated_as(owner.nodes, &change.writer, key) {
                Ok(())
            } else {
                refused(Refusal::NotDesignated)
            }
        }
        ActsBy::Designation(_) => {
            let theirs = principal(view, &change.made_for).ok_or(Verdict::Pending(
                Awaiting::Founding(Root::Principal(change.made_for)),
            ))?;
            if !designated_as(&theirs.nodes, &change.writer, key) {
                return refused(Refusal::NotDesignated);
            }
            // NOTE(ts): a grant sits in its signer's chain and the write in
            // the writer's, so nothing orders their arrival. The write waits.
            if covering_grants(view, root, change).is_empty() {
                Err(Verdict::Pending(Awaiting::Grant(change.made_for)))
            } else {
                Ok(())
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
                    // which name their designation.
                    let Holder::Node(holder) = grant.holder else {
                        return refused(Refusal::NotAStatement);
                    };
                    actor(holder, owner.id)?;
                    if grant.allows(Access::Write, &change.ty, &change.subject) {
                        Ok(())
                    } else {
                        refused(Refusal::OutsideGrant)
                    }
                }
                Statement::Lending(lending) => {
                    actor(lending.node, lending.borrower)?;
                    if principal(view, &lending.lender).is_none() {
                        let founding = Root::Principal(lending.lender);
                        return Err(Verdict::Pending(Awaiting::Founding(founding)));
                    }
                    // NOTE(ts): the lender's half alone lets the node act
                    // for nobody.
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

/// The grants under `root` that let the principal a change is made for
/// make it.
fn covering_grants<V: View>(view: &V, root: &Root, change: &Change) -> Vec<EntryId> {
    view.grants_to(root, &change.made_for)
        .into_iter()
        .filter(|id| {
            matches!(
                view.kept(id).and_then(Kept::statement),
                Some(Statement::Grant(grant))
                    if grant.allows(Access::Write, &change.ty, &change.subject)
            )
        })
        .collect()
}

/// What an admitted entry's judgment read of the clock and of receipts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    /// The moments at which the answer can change: it differs between a
    /// clock before one of them and a clock at or after it.
    pub wakes: Vec<u64>,
    /// The judgment read the receipts that name the entry's chain.
    pub receipts: bool,
}

/// How one kept entry stands, with what its judgment read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub standing: Standing,
    pub reads: Reads,
}

impl Judged {
    fn of(verdict: Verdict) -> Self {
        Self {
            standing: Standing {
                verdict,
                provisional: false,
            },
            reads: Reads::default(),
        }
    }
}

/// Whether a statement allowed an entry at its point in its chain.
enum Force {
    /// It did, and nothing this node lacks decides it.
    Final,
    /// It does by this node's clock, or while an entry a removal names is
    /// not held.
    Provisional,
    Lapsed(Lapse),
}

impl Force {
    /// The force of an entry that needs both.
    const fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Lapsed(lapse), _) | (_, Self::Lapsed(lapse)) => Self::Lapsed(lapse),
            (Self::Provisional, _) | (_, Self::Provisional) => Self::Provisional,
            (Self::Final, Self::Final) => Self::Final,
        }
    }

    /// The force of an entry that needs either. Of two lapses the first is
    /// reported.
    const fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Final, _) | (_, Self::Final) => Self::Final,
            (Self::Provisional, _) | (_, Self::Provisional) => Self::Provisional,
            (Self::Lapsed(lapse), Self::Lapsed(_)) => Self::Lapsed(lapse),
        }
    }
}

/// How `kept` stands. For an entry that is not admitted, the verdict that
/// [`admit`] gives it.
pub fn judge<V: View>(view: &V, kept: &Kept, now: WallTime) -> Judged {
    if view.is_admitted(&kept.id) {
        judge_admitted(view, kept, now)
    } else {
        Judged::of(match admit(view, kept) {
            Err(verdict) => verdict,
            // NOTE(ts): the admitted set is closed under the rule, so this
            // arm is never taken. An entry that could be admitted and is
            // not waits for the entry before it, which is the least it says.
            Ok(()) => Verdict::Pending(Awaiting::Predecessor {
                chain: kept.chain,
                number: kept.number,
            }),
        })
    }
}

/// How an entry stands that is admitted, or would be if it were kept.
pub fn judge_admitted<V: View>(view: &V, kept: &Kept, now: WallTime) -> Judged {
    if is_past_fork(view, kept) && !covered(view, kept) {
        return Judged::of(if view.has_twin(kept) {
            Verdict::Forked(Fork {
                key: kept.key,
                chain: kept.chain,
                number: kept.number,
            })
        } else {
            Verdict::Held
        });
    }
    let change = match &kept.body {
        Body::Withheld => return Judged::of(Verdict::Withheld),
        Body::Read(Content::Change(change)) => change,
        _ => return Judged::of(Verdict::Accepted),
    };
    let mut reads = Reads::default();
    let force = force_of(view, kept, change, now, &mut reads);
    reads.wakes.sort_unstable();
    reads.wakes.dedup();
    let (verdict, provisional) = match force {
        Force::Final => (Verdict::Accepted, false),
        Force::Provisional => (Verdict::Accepted, true),
        Force::Lapsed(lapse) => (Verdict::NotInForce(lapse), false),
    };
    Judged {
        standing: Standing {
            verdict,
            provisional,
        },
        reads,
    }
}

/// Whether `kept` sits at or past the fork of its chain.
fn is_past_fork<V: View>(view: &V, kept: &Kept) -> bool {
    view.has_twin(kept)
        || view
            .fork_point(&kept.chain)
            .is_some_and(|fork| kept.number >= fork)
}

/// Whether an admitted entry is in force as evidence: it sits below the fork
/// of its chain, or a majority covers it.
fn in_force<V: View>(view: &V, kept: &Kept) -> bool {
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
/// head that names an entry this node has not admitted reaches nothing.
fn reaches<V: View>(view: &V, head: &ChainHead, target: &Kept) -> bool {
    matches!(reach(view, Some(head), target), Reach::On)
}

/// Where an entry lies against the head that names a point of its chain.
enum Reach {
    /// It is that head, or an entry the head links back to.
    On,
    Off,
    /// The node has not admitted the entry the head names, and the entry
    /// asked about has a lower number.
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
    let Some(tip) = view
        .kept(&head.entry)
        .filter(|tip| view.is_admitted(&tip.id))
    else {
        return Reach::Unknown;
    };
    // NOTE(ts): a head whose id belongs to another chain or another number
    // names no point of this chain.
    if tip.chain != head.chain || tip.number != head.number {
        return Reach::Off;
    }
    // NOTE(ts): an admitted entry links back through admitted entries only,
    // and below the fork each number holds one. So the walk is needed only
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

/// Whether what an admitted change rests on allowed it.
fn force_of<V: View>(
    view: &V,
    kept: &Kept,
    change: &Change,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    match &change.by {
        ActsBy::Statement(id) => {
            let force = under(view, kept, id, now, reads);
            match view.kept(id).and_then(Kept::statement) {
                // NOTE(ts): a lent node needs both halves. The borrower's
                // half has no span, and its own removal still cuts.
                Some(Statement::Lending(_)) => {
                    force.and(any_of(view, kept, view.acceptances_of(id), now, reads))
                }
                _ => force,
            }
        }
        ActsBy::Designation(_) => {
            match owner(view, &kept.root) {
                Ok(owner) if owner.id != change.made_for => {}
                // A designated node of the root's owner rests on nothing.
                _ => return Force::Final,
            }
            any_of(
                view,
                kept,
                covering_grants(view, &kept.root, change),
                now,
                reads,
            )
        }
    }
}

/// The force of an entry that any one of `statements` allows.
fn any_of<V: View>(
    view: &V,
    kept: &Kept,
    statements: Vec<EntryId>,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let mut force: Option<Force> = None;
    for id in statements {
        let one = under(view, kept, &id, now, reads);
        force = Some(match force {
            Some(other) => other.or(one),
            None => one,
        });
        if matches!(force, Some(Force::Final)) {
            break;
        }
    }
    // NOTE(ts): admission found one, so the list is not empty. If it were,
    // nothing would allow the entry.
    force.unwrap_or(Force::Provisional)
}

/// Whether the statement `id` allowed `kept` at its point in its chain.
fn under<V: View>(view: &V, kept: &Kept, id: &EntryId, now: WallTime, reads: &mut Reads) -> Force {
    let Some((stated, statement)) = view
        .kept(id)
        .and_then(|stated| Some((stated, stated.statement()?)))
    else {
        return Force::Lapsed(Lapse::SetAside { statement: *id });
    };
    if !in_force(view, stated) {
        return Force::Lapsed(Lapse::SetAside { statement: *id });
    }
    // NOTE(ts): each removal in force decides alone. Past the entry it
    // names for this chain nothing stands, whatever a receipt covers and
    // whichever arrived first. Two removals leave what both leave.
    let mut unknown = false;
    for removal_id in view.removals_of(id) {
        let Some((removing, Statement::Removal(removal))) = view
            .kept(&removal_id)
            .and_then(|removing| Some((removing, removing.statement()?)))
        else {
            continue;
        };
        if !in_force(view, removing) {
            continue;
        }
        match reach(view, removal.last_in(&kept.chain), kept) {
            Reach::On => {}
            Reach::Off => {
                return Force::Lapsed(Lapse::Removed {
                    statement: *id,
                    removal: removal_id,
                });
            }
            Reach::Unknown => unknown = true,
        }
    }
    let span = statement.span();
    let timed = if span.is_bounded() {
        in_span(view, kept, id, span, now, reads)
    } else {
        Force::Final
    };
    if unknown {
        timed.and(Force::Provisional)
    } else {
        timed
    }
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
    reads.receipts = true;
    let mut late = false;
    for id in view.receipts_naming(&kept.chain) {
        let Some((signed, receipt)) = view
            .kept(&id)
            .and_then(|signed| Some((signed, signed.receipt()?)))
        else {
            continue;
        };
        // NOTE(ts): a receipt under another root is signed by that root's
        // signers, whom this root's owner never trusted with the time.
        if signed.root != kept.root || !in_force(view, signed) {
            continue;
        }
        let covers = receipt
            .heads()
            .iter()
            .any(|head| head.chain == kept.chain && reaches(view, head, kept));
        if covers {
            if span.is_late(receipt.time) {
                late = true;
            } else if !span.is_early(receipt.time) {
                return Force::Final;
            }
        }
    }
    if late {
        return Force::Lapsed(Lapse::Expired {
            statement: *statement,
        });
    }
    reads.wakes.extend(span.not_before.map(|start| start.0));
    reads
        .wakes
        .extend(span.not_after.and_then(|end| end.0.checked_add(1)));
    if span.is_early(now) {
        Force::Lapsed(Lapse::NotYet {
            statement: *statement,
        })
    } else if span.is_late(now) {
        Force::Lapsed(Lapse::Expired {
            statement: *statement,
        })
    } else {
        Force::Provisional
    }
}
