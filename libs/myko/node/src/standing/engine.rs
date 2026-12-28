//! The node's own answer: the standing of every kept entry, kept up to date
//! as entries arrive.
//!
//! It answers [`View`] from indexes, so judging one entry reads what that
//! entry rests on and not the whole set. An arrival is handled in two steps,
//! as the function is written. First the entries that waited for it are
//! tried again, each waking those that waited for it in turn. What is linked,
//! named and permitted only grows, whatever arrives and as header or whole,
//! so the order plays no part and nothing is ever made again from the start.
//! Then every entry whose force the arrival can change is judged again.
//! Force reads permission and never another entry's force, so one pass is
//! enough, in any order.
//!
//! What an arrival can change is found through the dependents of what
//! changed: the changes that rest on a statement, the entries past a fork
//! that a receipt may cover, the entries whose time a receipt may settle.
//! The list errs on the wide side. A wide list costs a judgment that
//! changes nothing, and a narrow one would leave an old answer in place.
//!
//! An entry whose signer nothing permitted names waits for that name and for
//! nothing else, so it costs one try when it arrives and one when the name
//! does.

use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

use myko_entry::{
    Access, ActsBy, ChainHead, ChainId, Change, Content, Decision, EntryId, FoundPrincipal, Grant,
    Holder, NodeId, PrincipalId, PublicKey, RecordId, RecordVersion, Removed, Root, Sequence,
    Statement, Subject, TypeName, WallTime,
};
use myko_journal::Shelf;

use super::{
    Admission, Awaiting, Body, Dating, Force, Judged, Kept, Lapse, Owner, Reads, Refusal, Rests,
    Standing, Verdict, View, admit, answer, is_judged, judge, judge_force, link, obstacle, owner,
    rests_on, speaks_for, uncut, under, votes,
};
use crate::verdict::{ChainStop, Fork, StoppedBy};

/// A question linking and permission ask whose answer can change. An entry
/// that is not permitted is tried again when the answer to one it asked
/// changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Asked {
    /// Whether an entry is kept, linked and permitted.
    Entry(EntryId),
    Founding(Root),
    /// Whether a list, or a lender's vote, names a key under a root.
    Key(Root, PublicKey),
    /// Whether a statement under a root names a node itself.
    Node(Root, NodeId),
    Acceptances(EntryId),
}

/// Whether the signer of an entry may write under its root, so that the entry
/// can change what a node shows or serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Right {
    /// The signer is named under the root, and nothing lets it write there. Or
    /// what did was removed before this entry, for good.
    No,
    /// What let the signer write was removed or ended, by all that is held. Only
    /// an entry that is not here could say that it might still write at this
    /// point.
    Lapsed,
    /// Nothing names the signer, or what does is not in force yet.
    Open,
    Yes,
}

/// What a newly linked entry does to the shape of its chain.
#[derive(Clone, Copy)]
enum Reshaped {
    Nothing,
    /// It is the second entry with its number, at or past an earlier fork.
    /// The first is a twin now.
    Twinned,
    /// It forks its chain at its number. The entries from there to before
    /// the earlier fork, if there was one, are past a fork now.
    Forked {
        was: Option<Sequence>,
    },
}

/// The kept set, what is linked and permitted, and indexes over both.
#[derive(Default)]
struct Facts {
    kept: BTreeMap<EntryId, Kept>,
    linked: BTreeSet<EntryId>,
    /// The linked entries of each chain by number. A number with two is a
    /// fork.
    lines: BTreeMap<ChainId, BTreeMap<Sequence, BTreeSet<EntryId>>>,
    /// The lowest forked number of each forked chain.
    forks: BTreeMap<ChainId, Sequence>,
    /// The linked entries whose signer is named.
    in_chain: BTreeSet<EntryId>,
    /// The kept entries of each chain that are not linked.
    loose: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The entry of each chain with the highest number that is in it.
    tops: BTreeMap<ChainId, ChainHead>,
    /// The chains under each root whose key is named there.
    named_chains: BTreeMap<Root, BTreeSet<ChainId>>,
    /// The entries in the chain of a key under a root that this node cannot
    /// read.
    hidden: BTreeMap<(Root, PublicKey), BTreeSet<(Sequence, EntryId)>>,
    permitted: BTreeSet<EntryId>,
    /// The founding of each root.
    roots: BTreeMap<Root, EntryId>,
    keys: BTreeSet<(Root, PublicKey)>,
    nodes: BTreeSet<(Root, NodeId)>,
    /// The roots where a principal holds a grant.
    granting: BTreeMap<PrincipalId, BTreeSet<Root>>,
    /// The grants a principal holds under a root.
    grants: BTreeMap<(Root, PrincipalId), BTreeSet<EntryId>>,
    acceptances: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The accepted lendings of each lender under a root.
    lent: BTreeMap<(Root, PrincipalId), BTreeSet<EntryId>>,
    removals: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The receipts that name a head for a chain, by the head's number.
    receipts: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The chains under each root with a linked entry, named or not.
    rooted: BTreeMap<Root, BTreeSet<ChainId>>,
    /// The withheld entries of each chain, linked.
    withheld: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The statements under a root that let a node act or read there.
    speaking: BTreeMap<(Root, NodeId), BTreeSet<EntryId>>,
    /// The principals whose founding lists a key.
    listed: BTreeMap<PublicKey, BTreeSet<PrincipalId>>,
    /// The highest head that a receipt under a root names for each chain.
    reported: BTreeMap<Root, BTreeMap<ChainId, ChainHead>>,
    /// The receipts in a signer's chain that name a further head for a chain
    /// than every earlier one: the number of the receipt, and the head. Both
    /// numbers rise along the list.
    words: BTreeMap<(ChainId, ChainId), Vec<(Sequence, ChainHead)>>,
    /// The receipts in a signer's chain that name a removal.
    namings: BTreeMap<(ChainId, EntryId), BTreeSet<EntryId>>,
    /// The entries under a root that are removals, or that are for all this
    /// node can tell, whether or not anything links or permits them.
    doubtful: BTreeMap<Root, BTreeSet<EntryId>>,
    /// Those of a key under a root that say nothing yet: a removal that is not
    /// permitted, and an entry that is hidden and not in its chain.
    waiting: BTreeMap<(Root, PublicKey), BTreeSet<EntryId>>,
    /// The entries of each chain that are not permitted, but for those that
    /// are known to be refused for good.
    unjudged: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The principals under each root whose statements permitted changes rest
    /// on.
    speakers: BTreeMap<Root, BTreeSet<PrincipalId>>,
    /// The entries that carry each decided version of each strict record,
    /// the lowest number first.
    decided: BTreeMap<RecordId, BTreeMap<RecordVersion, BTreeSet<(Sequence, EntryId)>>>,
    /// The questions asked since tracing began, while it is on.
    asked: RefCell<Vec<Asked>>,
    tracing: Cell<bool>,
}

impl Facts {
    fn ask(&self, asked: Asked) {
        if self.tracing.get() {
            self.asked.borrow_mut().push(asked);
        }
    }

    /// The answer `question` gives, with every question it asked in turn.
    fn trace<T>(&self, question: impl FnOnce(&Self) -> T) -> (T, Vec<Asked>) {
        self.asked.borrow_mut().clear();
        self.tracing.set(true);
        let answer = question(self);
        self.tracing.set(false);
        (answer, std::mem::take(&mut *self.asked.borrow_mut()))
    }

    /// Takes a newly linked entry into its chain's line.
    fn link(&mut self, id: EntryId) -> Reshaped {
        let Some(kept) = self.kept.get(&id) else {
            return Reshaped::Nothing;
        };
        self.linked.insert(id);
        if let Some(loose) = self.loose.get_mut(&kept.chain) {
            loose.remove(&(kept.number, id));
            if loose.is_empty() {
                self.loose.remove(&kept.chain);
            }
        }
        let at = self
            .lines
            .entry(kept.chain)
            .or_default()
            .entry(kept.number)
            .or_default();
        at.insert(id);
        self.rooted.entry(kept.root).or_default().insert(kept.chain);
        if !kept.is_full() {
            self.withheld
                .entry(kept.chain)
                .or_default()
                .insert((kept.number, id));
        }
        let was = self.forks.get(&kept.chain).copied();
        if at.len() != 2 {
            // Alone, or one more branch of a fork that is known.
            Reshaped::Nothing
        } else if was.is_none_or(|was| kept.number < was) {
            self.forks.insert(kept.chain, kept.number);
            Reshaped::Forked { was }
        } else {
            Reshaped::Twinned
        }
    }

    /// Notes that a linked entry is in its chain.
    fn place(&mut self, id: EntryId) {
        let Some(kept) = self.kept.get(&id) else {
            return;
        };
        if !self.in_chain.insert(id) {
            return;
        }
        let head = kept.head();
        self.tops
            .entry(kept.chain)
            .and_modify(|top| {
                if top.number < head.number {
                    *top = head;
                }
            })
            .or_insert(head);
        if self.is_named(&kept.root, &kept.key) {
            self.named_chains
                .entry(kept.root)
                .or_default()
                .insert(kept.chain);
        }
        if kept.is_hidden() {
            let signer = (kept.root, kept.key);
            self.hidden
                .entry(signer)
                .or_default()
                .insert((kept.number, id));
            self.end_wait(&id, signer);
        }
    }

    /// Notes whether this node can judge an entry that is in its chain.
    fn note_judged(&mut self, id: &EntryId, judged: bool) {
        let Some(kept) = self.kept.get(id) else {
            return;
        };
        let place = (kept.number, *id);
        if !judged {
            self.unjudged.entry(kept.chain).or_default().insert(place);
        } else if let Some(unjudged) = self.unjudged.get_mut(&kept.chain) {
            unjudged.remove(&place);
        }
    }

    /// Notes whether a newly kept entry is a removal, or may be.
    fn doubt(&mut self, id: EntryId) {
        let Some(kept) = self.kept.get(&id) else {
            return;
        };
        let doubtful = self.doubtful.entry(kept.root).or_default();
        let waiting = self.waiting.entry((kept.root, kept.key)).or_default();
        if kept.removes().is_some() || kept.is_hidden() {
            doubtful.insert(id);
            waiting.insert(id);
        } else {
            doubtful.remove(&id);
            waiting.remove(&id);
        }
    }

    /// Notes that a removal, or an entry that may be one, waits no more.
    fn end_wait(&mut self, id: &EntryId, signer: (Root, PublicKey)) {
        if let Some(waiting) = self.waiting.get_mut(&signer) {
            waiting.remove(id);
        }
    }

    /// Takes the word of a receipt with `number` in its chain on the chain of
    /// `head`. The receipts of a chain may be read in any order, since one
    /// held as a header is read when its content arrives.
    fn say(&mut self, signer: ChainId, number: Sequence, head: ChainHead) {
        let words = self.words.entry((signer, head.chain)).or_default();
        let after = words.partition_point(|(signed, _)| *signed < number);
        let said = after
            .checked_sub(1)
            .and_then(|before| words.get(before))
            .is_some_and(|(_, before)| before.number >= head.number);
        if said {
            return;
        }
        let further = words.partition_point(|(_, other)| other.number <= head.number);
        words.splice(after..further.max(after), [(number, head)]);
    }

    /// The words of a signer on a chain that lie below the fork of its own.
    fn words_of(&self, signer: &ChainId, chain: &ChainId) -> &[(Sequence, ChainHead)] {
        let words = self
            .words
            .get(&(*signer, *chain))
            .map_or(&[][..], Vec::as_slice);
        let below = self.forks.get(signer).map_or(words.len(), |fork| {
            words.partition_point(|(signed, _)| signed < fork)
        });
        words.get(..below).unwrap_or_default()
    }

    /// Notes that content is about to take the place of a header.
    fn uncover(&mut self, id: &EntryId) {
        let Some(kept) = self.kept.get(id) else {
            return;
        };
        if let Some(hidden) = self.hidden.get_mut(&(kept.root, kept.key)) {
            hidden.remove(&(kept.number, *id));
        }
    }

    fn name_key(&mut self, root: Root, key: PublicKey, changed: &mut Vec<Asked>) {
        if self.keys.insert((root, key)) {
            changed.push(Asked::Key(root, key));
            // A lender's statements were in the chain before its name was.
            let chain = ChainId::of(&key, &root);
            if self.tops.contains_key(&chain) {
                self.named_chains.entry(root).or_default().insert(chain);
            }
        }
    }

    fn name_list(&mut self, root: Root, id: &PrincipalId, voters: bool, changed: &mut Vec<Asked>) {
        let keys: Vec<PublicKey> = super::principal(self, id)
            .into_iter()
            .flat_map(|founding| founding.nodes.members())
            .filter(|member| !voters || member.roles.votes())
            .map(|member| member.key)
            .collect();
        for key in keys {
            self.name_key(root, key, changed);
        }
    }

    fn name_node(&mut self, root: Root, node: NodeId, changed: &mut Vec<Asked>) {
        if self.nodes.insert((root, node)) {
            changed.push(Asked::Node(root, node));
        }
    }

    /// Takes a newly permitted entry into the indexes. Returns the questions
    /// whose answer changed.
    fn permit(&mut self, id: EntryId) -> Vec<Asked> {
        self.permitted.insert(id);
        let mut changed = vec![Asked::Entry(id)];
        let Some(kept) = self.kept.get(&id) else {
            return changed;
        };
        let (root, chain, number, founds) = (kept.root, kept.chain, kept.number, kept.founds);
        if let Some(root) = founds {
            self.roots.insert(root, id);
            changed.push(Asked::Founding(root));
        }
        let Body::Read(content) = &kept.body else {
            return changed;
        };
        match content {
            Content::FoundPrincipal(FoundPrincipal { .. }) => {
                if let Some(Root::Principal(principal)) = founds {
                    let keys: Vec<_> = super::principal(self, &principal)
                        .into_iter()
                        .flat_map(|founding| founding.nodes.members())
                        .map(|member| member.key)
                        .collect();
                    for key in keys {
                        self.listed.entry(key).or_default().insert(principal);
                    }
                    let mut under = self.granting.get(&principal).cloned().unwrap_or_default();
                    under.insert(root);
                    for root in under {
                        self.name_list(root, &principal, false, &mut changed);
                    }
                }
            }
            Content::FoundThing(founding) => {
                let owner = founding.owner;
                self.name_list(root, &owner, false, &mut changed);
            }
            Content::Receipt(receipt) => {
                for head in receipt.heads() {
                    self.reported
                        .entry(root)
                        .or_default()
                        .entry(head.chain)
                        .and_modify(|known| {
                            // NOTE(ts): two branches can end at one number. Which
                            // of them this is does not follow which came first.
                            if (known.number, known.entry) < (head.number, head.entry) {
                                *known = *head;
                            }
                        })
                        .or_insert(*head);
                    self.receipts
                        .entry(head.chain)
                        .or_default()
                        .insert((head.number, id));
                }
                let (heads, removals) = (receipt.heads().to_vec(), receipt.removals().to_vec());
                for head in heads {
                    self.say(chain, number, head);
                }
                for removal in removals {
                    self.namings.entry((chain, removal)).or_default().insert(id);
                }
            }
            Content::Statement(statement) => {
                let statement = statement.clone();
                self.permit_statement(id, root, &statement, &mut changed);
            }
            Content::Change(change) => {
                if let Some(decision) = change.authority.decision() {
                    self.decided
                        .entry(RecordId::new(root, &change.ty, &change.subject))
                        .or_default()
                        .entry(decision.record)
                        .or_default()
                        .insert((number, id));
                }
                let stated = rests_on(change)
                    .and_then(|on| self.kept.get(on))
                    .and_then(Kept::statement);
                if let Some(statement) = stated
                    && let Ok(owner) = owner(self, &root)
                {
                    let speaker = speaks_for(statement, owner.id);
                    self.speakers.entry(root).or_default().insert(speaker);
                }
            }
            Content::ChangeNodes(_) | Content::FinishedTransactions(_) | Content::Commands(_) => {}
        }
        changed
    }

    fn permit_statement(
        &mut self,
        id: EntryId,
        root: Root,
        statement: &Statement,
        changed: &mut Vec<Asked>,
    ) {
        match statement {
            Statement::Grant(Grant { holder, .. }) => match holder {
                Holder::Node(node) => {
                    self.speaking.entry((root, *node)).or_default().insert(id);
                    self.name_node(root, *node, changed);
                }
                Holder::Principal(holder) => {
                    self.grants.entry((root, *holder)).or_default().insert(id);
                    self.granting.entry(*holder).or_default().insert(root);
                    self.name_list(root, holder, false, changed);
                }
            },
            Statement::ActsFor(acts) => {
                self.speaking
                    .entry((root, acts.node))
                    .or_default()
                    .insert(id);
                self.name_node(root, acts.node, changed);
            }
            Statement::LendingAccepted(accepted) => {
                self.acceptances
                    .entry(accepted.lending)
                    .or_default()
                    .insert(id);
                changed.push(Asked::Acceptances(accepted.lending));
                if let Some(Statement::Lending(lending)) =
                    self.kept.get(&accepted.lending).and_then(Kept::statement)
                {
                    let (node, lender) = (lending.node, lending.lender);
                    self.speaking
                        .entry((root, node))
                        .or_default()
                        .insert(accepted.lending);
                    self.lent
                        .entry((root, lender))
                        .or_default()
                        .insert(accepted.lending);
                    self.name_node(root, node, changed);
                    self.name_list(root, &lender, true, changed);
                }
            }
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                self.removals.entry(removed).or_default().insert(id);
                if let Some(key) = self.kept.get(&id).map(|kept| kept.key) {
                    self.end_wait(&id, (root, key));
                }
            }
            // A lending names nobody until the borrower accepts it.
            Statement::Lending(_) | Statement::NodeKey(_) => {}
        }
    }

    fn listed<T: Copy>(set: Option<&BTreeSet<T>>) -> Vec<T> {
        set.into_iter().flatten().copied().collect()
    }
}

impl View for Facts {
    fn kept(&self, id: &EntryId) -> Option<&Kept> {
        self.ask(Asked::Entry(*id));
        self.kept.get(id)
    }

    fn is_linked(&self, id: &EntryId) -> bool {
        self.ask(Asked::Entry(*id));
        self.linked.contains(id)
    }

    fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        self.forks.get(chain).copied()
    }

    fn has_twin(&self, kept: &Kept) -> bool {
        self.lines
            .get(&kept.chain)
            .and_then(|line| line.get(&kept.number))
            .is_some_and(|at| at.iter().any(|other| *other != kept.id))
    }

    fn is_permitted(&self, id: &EntryId) -> bool {
        self.ask(Asked::Entry(*id));
        self.permitted.contains(id)
    }

    fn founding(&self, root: &Root) -> Option<&Kept> {
        self.ask(Asked::Founding(*root));
        self.kept.get(self.roots.get(root)?)
    }

    fn is_named(&self, root: &Root, key: &PublicKey) -> bool {
        self.ask(Asked::Key(*root, *key));
        if self.keys.contains(&(*root, *key)) {
            return true;
        }
        let node = NodeId::of_first_key(key);
        self.ask(Asked::Node(*root, node));
        self.nodes.contains(&(*root, node))
    }

    fn acceptances_of(&self, lending: &EntryId) -> Vec<EntryId> {
        self.ask(Asked::Acceptances(*lending));
        Self::listed(self.acceptances.get(lending))
    }

    fn removals_of(&self, statement: &EntryId) -> Vec<EntryId> {
        Self::listed(self.removals.get(statement))
    }

    fn waiting(&self, root: &Root, key: &PublicKey) -> Vec<EntryId> {
        Self::listed(self.waiting.get(&(*root, *key)))
    }

    fn words(
        &self,
        signer: &ChainId,
        chain: &ChainId,
        from: Sequence,
        to: Sequence,
    ) -> Vec<ChainHead> {
        let words = self.words_of(signer, chain);
        let first = words.partition_point(|(_, head)| head.number < from);
        let last = words.partition_point(|(_, head)| head.number < to);
        words
            .get(first..words.len().min(last.saturating_add(1)))
            .into_iter()
            .flatten()
            .map(|(_, head)| *head)
            .collect()
    }

    fn receipts_from(&self, chain: &ChainId, number: Sequence) -> Vec<EntryId> {
        self.receipts
            .get(chain)
            .into_iter()
            .flatten()
            .rev()
            .take_while(|(head, _)| *head >= number)
            .map(|(_, id)| *id)
            .collect()
    }

    fn namings(&self, signer: &ChainId, removal: &EntryId) -> Vec<EntryId> {
        Self::listed(self.namings.get(&(*signer, *removal)))
    }

    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId> {
        let hidden = self.hidden.get(&(*root, *key))?;
        hidden.first().map(|(_, id)| *id)
    }

    fn newest_version(&self, record: &RecordId) -> Option<RecordVersion> {
        let (newest, _) = self.decided.get(record)?.last_key_value()?;
        Some(*newest)
    }

    fn carriers(&self, record: &RecordId, version: RecordVersion) -> Vec<EntryId> {
        self.decided
            .get(record)
            .and_then(|versions| versions.get(&version))
            .into_iter()
            .flatten()
            .map(|(_, id)| *id)
            .collect()
    }
}

/// Which entries to judge again when the standing of one may have changed.
#[derive(Default)]
struct Dependents {
    /// The changes that name a statement.
    users: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The receipts and removals that name an entry as a head.
    naming: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The entries of a chain whose judgment read the receipts naming it.
    dated: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// Those of them that one more receipt can change.
    undecided: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The entries whose judgment asked whether a signer knew of a removal,
    /// by the signer's chain and the removal, with the number it asked up to.
    knew: BTreeMap<(ChainId, EntryId), BTreeSet<(Sequence, EntryId)>>,
    /// The entries whose judgment read the clock, by the moment at which
    /// their answer can change.
    wakes: BTreeMap<u64, BTreeSet<EntryId>>,
}

pub struct Engine {
    facts: Facts,
    openings: BTreeMap<ChainId, (PublicKey, Root)>,
    judged: BTreeMap<EntryId, Judged>,
    now: WallTime,
    /// The entries that are not permitted, by a question they asked.
    waits: BTreeMap<Asked, BTreeSet<EntryId>>,
    waiting: BTreeMap<EntryId, Vec<Asked>>,
    /// The entries of each chain that this node cannot judge yet, for want
    /// of another entry or of a build that reads them.
    unjudged: BTreeMap<ChainId, BTreeSet<EntryId>>,
    /// The entries under each root that are refused since the statement they
    /// name lies under another one.
    crossed: BTreeMap<Root, BTreeSet<EntryId>>,
    dependents: Dependents,
    /// Since when this node holds each entry whose right it cannot judge, and
    /// since when it knows the fork of each forked chain, as of its start.
    since: BTreeMap<EntryId, WallTime>,
    forked: BTreeMap<ChainId, WallTime>,
    judgments: u64,
}

/// The shelf of each entry that an arrival or the clock put on a new one, or
/// that became an outdated copy where it lay.
pub type Moves = Vec<(EntryId, Shelf)>;

/// The shelf each touched entry lay on before and whether it was permitted.
/// `None` for a new one.
type Before = BTreeMap<EntryId, Option<(Shelf, bool)>>;

const fn lies(standing: &Standing) -> (Shelf, bool) {
    (standing.shelf(), standing.is_permitted())
}

/// What an arrival made new, in the order it did.
#[derive(Default)]
struct Fresh {
    linked: Vec<(EntryId, Reshaped)>,
    /// The headers that are in their chain now.
    withheld: Vec<EntryId>,
    permitted: Vec<EntryId>,
}

impl Engine {
    pub(crate) fn new(now: WallTime) -> Self {
        Self {
            facts: Facts::default(),
            openings: BTreeMap::new(),
            judged: BTreeMap::new(),
            now,
            waits: BTreeMap::new(),
            waiting: BTreeMap::new(),
            unjudged: BTreeMap::new(),
            crossed: BTreeMap::new(),
            dependents: Dependents::default(),
            since: BTreeMap::new(),
            forked: BTreeMap::new(),
            judgments: 0,
        }
    }

    /// The key and the root of a chain, from its first entry.
    pub(crate) fn opening(&self, chain: &ChainId) -> Option<(PublicKey, Root)> {
        self.openings.get(chain).copied()
    }

    pub(crate) fn kept(&self, id: &EntryId) -> Option<&Kept> {
        self.facts.kept.get(id)
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = &EntryId> {
        self.facts.kept.keys()
    }

    pub(crate) fn standing(&self, id: &EntryId) -> Option<Standing> {
        let kept = self.facts.kept.get(id)?;
        Some(answer(&self.facts, kept, self.judged.get(id)?))
    }

    /// How many times an entry was tried or judged, since the engine was
    /// made. Tests measure the cost of an arrival by it.
    pub(crate) const fn judgments(&self) -> u64 {
        self.judgments
    }

    pub(crate) fn owner(&self, root: &Root) -> Result<Owner<'_>, Awaiting> {
        owner(&self.facts, root)
    }

    /// What the founding of `root` says a thing is of.
    pub(crate) fn thing_type(&self, root: &Root) -> Option<&TypeName> {
        match &self.facts.founding(root)?.body {
            Body::Read(Content::FoundThing(founding)) => Some(&founding.ty),
            _ => None,
        }
    }

    pub(crate) fn principal(&self, id: &PrincipalId) -> Option<&FoundPrincipal> {
        super::principal(&self.facts, id)
    }

    pub(crate) fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        self.facts.fork_point(chain)
    }

    /// The change that carries the newest finished version of `record`.
    pub(crate) fn newest_decided(&self, record: &RecordId) -> Option<(&Change, &Decision)> {
        let (_, carriers) = self.facts.decided.get(record)?.last_key_value()?;
        let (_, first) = carriers.first()?;
        match &self.facts.kept.get(first)?.body {
            Body::Read(Content::Change(change)) => Some((change, change.authority.decision()?)),
            _ => None,
        }
    }

    /// Whether the founding of `root` is permitted.
    pub(crate) fn holds_founding(&self, root: &Root) -> bool {
        self.facts.roots.contains_key(root)
    }

    /// Whether a chain of `key` that something permitted names has a fork.
    pub(crate) fn is_frozen(&self, key: &PublicKey) -> bool {
        self.facts.forks.keys().any(|chain| {
            self.facts.tops.contains_key(chain)
                && self.openings.get(chain).is_some_and(|(of, _)| of == key)
        })
    }

    /// The entry with the highest number that is in `chain`.
    pub(crate) fn tip(&self, chain: &ChainId) -> Option<ChainHead> {
        self.facts.tops.get(chain).copied()
    }

    /// The linked entry of `chain` with the highest number, whether or not
    /// anything names its signer. The next entry of the node's own chain
    /// follows it.
    pub(crate) fn last(&self, chain: &ChainId) -> Option<ChainHead> {
        let (_, at) = self.facts.lines.get(chain)?.last_key_value()?;
        Some(self.facts.kept.get(at.first()?)?.head())
    }

    /// The chains under `root` whose key something permitted names, and that
    /// have an entry. A lender's offer alone does not list its chain.
    pub(crate) fn chains_under(&self, root: &Root) -> Vec<ChainId> {
        Facts::listed(self.facts.named_chains.get(root))
    }

    /// The same from the first one after `after` on.
    pub(crate) fn chains_after(
        &self,
        root: &Root,
        after: Option<ChainId>,
    ) -> impl Iterator<Item = ChainId> + '_ {
        let from = after.map_or(Bound::Unbounded, Bound::Excluded);
        self.facts
            .named_chains
            .get(root)
            .into_iter()
            .flat_map(move |chains| chains.range((from, Bound::Unbounded)))
            .copied()
    }

    /// Whether `chain` is one of [`Engine::chains_under`] `root`.
    pub(crate) fn is_under(&self, root: &Root, chain: &ChainId) -> bool {
        self.facts
            .named_chains
            .get(root)
            .is_some_and(|chains| chains.contains(chain))
    }

    /// The furthest head of `chain` that `signer` named below the fork of its
    /// own chain.
    pub(crate) fn furthest_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        self.facts
            .words_of(signer, chain)
            .last()
            .map(|(_, head)| *head)
    }

    /// The head of `chain` that the next receipt in the chain `own` names: the
    /// last entry before a fork and before the first entry whose right this
    /// node cannot judge. A receipt says that its signer knew of no removal but
    /// those it names. Of an entry that the signer cannot judge it does not
    /// know whose removals to name, so it covers none.
    ///
    /// A signer names one entry at one number, so for a forked chain it repeats
    /// what it named before when that goes further.
    pub(crate) fn head_to_name(&mut self, own: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        let judged = self.judged_head(chain);
        if self.fork_point(chain).is_none() {
            return judged;
        }
        judged
            .into_iter()
            .chain(self.furthest_head(own, chain))
            .max_by_key(|head| head.number)
    }

    /// The last entry of `chain` before a fork and before the first entry that
    /// this node cannot judge.
    fn judged_head(&mut self, chain: &ChainId) -> Option<ChainHead> {
        let mut end = None;
        while let Some(first) = self
            .facts
            .unjudged
            .get(chain)
            .and_then(BTreeSet::first)
            .copied()
        {
            let kept = self.facts.kept.get(&first.1)?;
            if !is_judged(&self.facts, kept) {
                end = Some(first);
                break;
            }
            // It waited for a statement that is refused for good. That does
            // not change, so it is asked once.
            self.facts.note_judged(&first.1, true);
        }
        let fork = self.facts.forks.get(chain).and_then(|number| {
            let at = self.facts.lines.get(chain)?.get(number)?;
            Some((*number, *at.first()?))
        });
        match end.into_iter().chain(fork).min() {
            Some((_, id)) => {
                let before = self.facts.kept.get(&id)?.before?;
                Some(self.facts.kept.get(&before)?.head())
            }
            None => self.tip(chain),
        }
    }

    /// The chains under `root` that a receipt in the chain `own` does not cover
    /// to their end, by the rule of [`Self::head_to_name`]. A chain of a key
    /// that nothing names is there when an arrival could name it.
    pub(crate) fn stops(&self, root: &Root, own: &ChainId) -> Vec<ChainStop> {
        self.openings
            .iter()
            .filter(|(_, (_, under))| under == root)
            .filter_map(|(chain, (key, _))| {
                let is_named = self.facts.is_named(root, key);
                let (number, entry, by, since) = self.stop(chain, key, is_named)?;
                Some(ChainStop {
                    chain: *chain,
                    key: *key,
                    is_named,
                    entry,
                    number,
                    by,
                    since,
                    reached: self.reached(own, chain),
                })
            })
            .collect()
    }

    fn stop(
        &self,
        chain: &ChainId,
        key: &PublicKey,
        is_named: bool,
    ) -> Option<(Sequence, EntryId, StoppedBy, WallTime)> {
        let line = self.facts.lines.get(chain);
        let fork = self.facts.forks.get(chain).and_then(|number| {
            let entry = *line?.get(number)?.first()?;
            let fork = Fork {
                key: *key,
                chain: *chain,
                number: *number,
            };
            let since = self.forked.get(chain).copied().unwrap_or(self.now);
            Some((*number, entry, StoppedBy::Fork(fork), since))
        });
        let below = |number: &Sequence| fork.as_ref().is_none_or(|(fork, ..)| number < fork);
        let unjudged = self
            .facts
            .unjudged
            .get(chain)
            .into_iter()
            .flatten()
            .copied();
        // The entries of a key that nothing names are linked and in no chain.
        let unnamed = line
            .filter(|_| !is_named)
            .into_iter()
            .flatten()
            .flat_map(|(number, at)| at.iter().map(|id| (*number, *id)))
            .filter(|(_, id)| !self.facts.in_chain.contains(id));
        // NOTE(ts): one that claims a number the chain has already is no reason
        // to stop. It may be a second branch, or garbage.
        let last = line.and_then(BTreeMap::last_key_value);
        let loose = self.facts.loose.get(chain).into_iter().flatten().copied();
        let loose = loose.filter(|(number, _)| last.is_none_or(|(last, _)| last < number));
        let first = |entries: &mut dyn Iterator<Item = (Sequence, EntryId)>| {
            entries
                .take_while(|(number, _)| below(number))
                .find_map(|(number, id)| {
                    let by = obstacle(&self.facts, self.facts.kept.get(&id)?)?;
                    Some((number, id, by))
                })
        };
        first(&mut unjudged.into_iter())
            .or_else(|| first(&mut unnamed.into_iter()))
            .or_else(|| first(&mut loose.into_iter()))
            .map(|(number, id, by)| {
                let since = self.since.get(&id).copied().unwrap_or(self.now);
                (number, id, by, since)
            })
            .or(fork)
    }

    /// The furthest head of `chain` that the receipts in the chain `own` name,
    /// and the date of the first that did.
    fn reached(&self, own: &ChainId, chain: &ChainId) -> Option<(ChainHead, WallTime)> {
        let (number, head) = self.facts.words_of(own, chain).last()?;
        let signed = self.facts.lines.get(own)?.get(number)?.first()?;
        Some((*head, self.facts.kept.get(signed)?.receipt()?.time))
    }

    /// What the next receipt in the chain `own` under `root` names as the
    /// removals its signer holds: those the chain has not named before.
    ///
    /// The node may hold a removal that waits for another entry, or its header
    /// alone. Either is named too. A header is named when its key may remove
    /// something here, since it may be a removal. A name that turns out to be
    /// of something else says nothing.
    ///
    /// Any key can sign an entry under any root. So what a stranger signed is
    /// left out. Only the voters of a principal that a statement speaks for
    /// remove it, and the receipt covers no change whose statement this node
    /// lacks ([`Self::head_to_name`]). So whoever may withdraw what it covers is
    /// known here.
    pub(crate) fn removals_to_name(&self, root: &Root, own: &ChainId) -> Vec<EntryId> {
        let Some(doubtful) = self.facts.doubtful.get(root) else {
            return Vec::new();
        };
        let Ok(owner) = self.owner(root).map(|owner| owner.id) else {
            return Vec::new();
        };
        let removers: BTreeSet<PublicKey> = std::iter::once(&owner)
            .chain(self.facts.speakers.get(root).into_iter().flatten())
            .filter_map(|id| self.principal(id))
            .flat_map(|founding| founding.nodes.members())
            .filter(|member| member.roles.votes())
            .map(|member| member.key)
            .collect();
        // NOTE(ts): a node whose own chain forked signs nothing more in it, so
        // what one of its receipts names, every later one follows.
        doubtful
            .iter()
            .filter(|id| !self.facts.namings.contains_key(&(*own, **id)))
            .filter_map(|id| self.facts.kept.get(id))
            .filter(|kept| removers.contains(&kept.key))
            .map(|kept| kept.id)
            .collect()
    }

    /// The grant that `key` names when it writes one more change of `ty` and
    /// `subject` under `root` for `holder`: of those that allow the write,
    /// the one that ends last. When none does, one that covers it, so the
    /// refusal says why. `None` when no grant covers it.
    pub(crate) fn grant_for(
        &self,
        root: &Root,
        holder: &PrincipalId,
        key: &PublicKey,
        ty: &TypeName,
        subject: &Subject,
    ) -> Option<EntryId> {
        let chain = ChainId::of(key, root);
        let after = self.last(&chain);
        self.facts
            .grants
            .get(&(*root, *holder))
            .into_iter()
            .flatten()
            .filter_map(|id| match self.facts.kept.get(id)?.statement()? {
                Statement::Grant(grant) if grant.allows(Access::Write, ty, subject) => {
                    // The next entry of the writer's chain. Nothing holds it,
                    // so its own id reads nothing.
                    let next = Kept {
                        id: *id,
                        chain,
                        number: after.map_or(Some(Sequence::FIRST), |head| head.number.next())?,
                        key: *key,
                        root: *root,
                        rules: myko_entry::RuleSet::CURRENT,
                        before: after.map(|head| head.entry),
                        founds: None,
                        body: Body::Withheld,
                    };
                    let force = under(&self.facts, &next, id, self.now, &mut Reads::default());
                    let allows = force.lapse.is_none();
                    let end = grant.not_after.map_or(u64::MAX, |end| end.0);
                    Some((allows, end, Reverse(*id)))
                }
                _ => None,
            })
            .max()
            .map(|(_, _, Reverse(id))| id)
    }

    /// How `kept` would stand if it arrived now. Nothing changes.
    pub(crate) fn would(&self, kept: &Kept) -> Standing {
        answer(&self.facts, kept, &judge(&self.facts, kept, self.now))
    }

    /// The lowest number of `chain` at which an entry is linked and held as a
    /// header alone.
    pub(crate) fn first_withheld(&self, chain: &ChainId) -> Option<Sequence> {
        self.withheld(chain, None).next().map(|(number, _)| number)
    }

    /// Takes one entry into the kept set, or its content when the node held
    /// its header alone.
    pub(crate) fn arrive(&mut self, kept: Kept) -> Moves {
        let id = kept.id;
        self.openings
            .entry(kept.chain)
            .or_insert((kept.key, kept.root));
        self.facts.uncover(&id);
        if kept.is_full()
            && let Some(withheld) = self.facts.withheld.get_mut(&kept.chain)
        {
            withheld.remove(&(kept.number, id));
        }
        // The entry is placed again, now with what it says.
        self.facts.in_chain.remove(&id);
        self.facts.kept.insert(id, kept);
        self.facts.doubt(id);
        let mut queue = self.woken(&[Asked::Entry(id)]);
        queue.push(id);
        self.settle(queue)
    }

    /// Moves the clock, and judges again what read it across a moment at
    /// which its answer can change. The clock may move either way.
    pub(crate) fn tick(&mut self, now: WallTime) -> Moves {
        if now == self.now {
            return Vec::new();
        }
        let (low, high) = (now.0.min(self.now.0), now.0.max(self.now.0));
        self.now = now;
        let due: BTreeSet<EntryId> = self
            .dependents
            .wakes
            .range((Bound::Excluded(low), Bound::Included(high)))
            .flat_map(|(_, ids)| ids)
            .copied()
            .collect();
        let mut before = Before::new();
        for id in due {
            self.rejudge(id, &mut before);
        }
        self.moves(before)
    }

    fn moves(&self, before: Before) -> Moves {
        before
            .into_iter()
            .filter_map(|(id, before)| {
                let now = lies(&self.judged.get(&id)?.standing);
                (before != Some(now)).then_some((id, now.0))
            })
            .collect()
    }

    /// The entries that wait for an answer to one of `changed`.
    fn woken(&self, changed: &[Asked]) -> Vec<EntryId> {
        changed
            .iter()
            .filter_map(|asked| self.waits.get(asked))
            .flatten()
            .copied()
            .collect()
    }

    /// Tries `queue` until nothing more is linked, named or permitted, then
    /// judges again what the entries that are new so can change.
    fn settle(&mut self, mut queue: Vec<EntryId>) -> Moves {
        let mut before = Before::new();
        let mut fresh = Fresh::default();
        while let Some(id) = queue.pop() {
            if !self.facts.permitted.contains(&id) {
                let changed = self.attempt(id, &mut fresh, &mut before);
                queue.extend(self.woken(&changed));
            }
        }
        let mut dirty = BTreeSet::new();
        for id in &fresh.permitted {
            self.register(id);
        }
        for (id, reshaped) in &fresh.linked {
            self.mark_linked(id, *reshaped, &mut dirty);
        }
        dirty.extend(fresh.withheld);
        for id in &fresh.permitted {
            self.mark_permitted(id, &mut dirty);
        }
        for id in dirty {
            self.rejudge(id, &mut before);
        }
        self.moves(before)
    }

    /// Tries one entry that is not permitted. Returns the questions whose
    /// answer it changed.
    fn attempt(&mut self, id: EntryId, fresh: &mut Fresh, before: &mut Before) -> Vec<Asked> {
        let Some(kept) = self.facts.kept.get(&id) else {
            return Vec::new();
        };
        self.judgments = self.judgments.saturating_add(1);
        let mut changed = Vec::new();
        if !self.facts.linked.contains(&id) {
            let (linked, asked) = self.facts.trace(|facts| link(facts, kept));
            if let Err(verdict) = linked {
                let loose = self.facts.loose.entry(kept.chain).or_default();
                loose.insert((kept.number, id));
                self.since.entry(id).or_insert(self.now);
                self.wait(id, asked);
                self.set(id, Judged::of(false, verdict), before);
                return changed;
            }
            let chain = kept.chain;
            let reshaped = self.facts.link(id);
            if matches!(reshaped, Reshaped::Forked { .. }) {
                self.forked.insert(chain, self.now);
            }
            fresh.linked.push((id, reshaped));
            changed.push(Asked::Entry(id));
        }
        let Some(kept) = self.facts.kept.get(&id) else {
            return changed;
        };
        let (admission, asked) = self.facts.trace(|facts| admit(facts, kept));
        let is_judged = match &admission {
            Admission::Permitted => true,
            Admission::Not(verdict) | Admission::Unnamed(verdict) => {
                matches!(verdict, Verdict::Refused(why) if why.is_for_good())
            }
        };
        if is_judged {
            self.since.remove(&id);
        } else {
            self.since.entry(id).or_insert(self.now);
        }
        match admission {
            Admission::Permitted => {
                self.wait(id, Vec::new());
                self.facts.place(id);
                self.facts.note_judged(&id, is_judged);
                changed.extend(self.facts.permit(id));
                fresh.permitted.push(id);
            }
            Admission::Not(Verdict::Withheld) => {
                self.wait(id, Vec::new());
                self.facts.place(id);
                self.facts.note_judged(&id, is_judged);
                fresh.withheld.push(id);
            }
            Admission::Not(verdict) => {
                self.wait(id, asked);
                self.facts.place(id);
                self.facts.note_judged(&id, is_judged);
                self.set(id, Judged::of(true, verdict), before);
            }
            Admission::Unnamed(verdict) => {
                self.wait(id, asked);
                self.set(id, Judged::of(false, verdict), before);
            }
        }
        changed
    }

    /// Has `id` wait for the questions in `asked` and for no other.
    fn wait(&mut self, id: EntryId, asked: Vec<Asked>) {
        for asked in self.waiting.remove(&id).into_iter().flatten() {
            if let Some(waiting) = self.waits.get_mut(&asked) {
                waiting.remove(&id);
                if waiting.is_empty() {
                    self.waits.remove(&asked);
                }
            }
        }
        if asked.is_empty() {
            return;
        }
        for asked in &asked {
            self.waits.entry(*asked).or_default().insert(id);
        }
        self.waiting.insert(id, asked);
    }

    /// Lists a newly permitted entry under the statement it names, or under
    /// the heads it names.
    fn register(&mut self, id: &EntryId) {
        let Some(Body::Read(content)) = self.facts.kept.get(id).map(|kept| &kept.body) else {
            return;
        };
        let heads = match content {
            Content::Change(change) => {
                if let ActsBy::Statement(named) | ActsBy::Grant { grant: named, .. } = &change.by {
                    self.dependents.users.entry(*named).or_default().insert(*id);
                }
                return;
            }
            Content::Receipt(receipt) => receipt.heads(),
            Content::Statement(statement) => match &**statement {
                Statement::Removal(removal) => removal.last(),
                _ => return,
            },
            _ => return,
        };
        for head in heads {
            self.dependents
                .naming
                .entry(head.entry)
                .or_default()
                .insert(*id);
        }
    }

    /// Marks what a newly linked entry can change.
    fn mark_linked(&self, id: &EntryId, reshaped: Reshaped, dirty: &mut BTreeSet<EntryId>) {
        let Some(kept) = self.facts.kept.get(id) else {
            return;
        };
        // NOTE(ts): every entry from a new fork up to an earlier one may now
        // need cover, and a receipt among them stops counting toward any.
        // Those past the earlier fork needed it before. So a key that signs
        // many entries with one number costs no more for the last of them.
        let line = self.facts.lines.get(&kept.chain);
        let newly_past = match reshaped {
            Reshaped::Nothing => None,
            Reshaped::Twinned => line.map(|line| line.range(kept.number..=kept.number)),
            Reshaped::Forked { was: Some(was) } => line.map(|line| line.range(kept.number..was)),
            Reshaped::Forked { was: None } => line.map(|line| line.range(kept.number..)),
        };
        for other in newly_past.into_iter().flatten().flat_map(|(_, at)| at) {
            self.mark(*other, dirty);
        }
        // NOTE(ts): a receipt or a removal that named this entry before it
        // was linked reaches it only now.
        for naming in self.dependents.naming.get(id).into_iter().flatten() {
            self.mark_reached(naming, &BTreeSet::new(), dirty);
        }
    }

    /// Marks what a newly permitted entry can change.
    fn mark_permitted(&mut self, id: &EntryId, dirty: &mut BTreeSet<EntryId>) {
        dirty.insert(*id);
        let untouched = self.untouched_by(id);
        self.mark_reached(id, &untouched, dirty);
        self.mark_copies(id, dirty);
    }

    /// Marks the entries that carry the version a newly permitted one does,
    /// and those that carry the version below. Whatever is lower was judged
    /// beside a later version before.
    fn mark_copies(&self, id: &EntryId, dirty: &mut BTreeSet<EntryId>) {
        let Some(kept) = self.facts.kept.get(id) else {
            return;
        };
        let Body::Read(Content::Change(change)) = &kept.body else {
            return;
        };
        let Some(decision) = change.authority.decision() else {
            return;
        };
        let record = RecordId::new(kept.root, &change.ty, &change.subject);
        let versions = self.facts.decided.get(&record);
        for (_, copies) in versions
            .into_iter()
            .flat_map(|versions| versions.range(..=decision.record).rev().take(2))
        {
            dirty.extend(copies.iter().map(|(_, copy)| *copy));
        }
    }

    /// Marks what may change when an entry counts for the first time, or
    /// reaches further than it did, but for the entries `untouched` by it. A
    /// receipt then only adds to what receipts
    /// say of an entry's time, so an entry whose time is settled stays out.
    /// It takes something back only when it names a removal, and a later
    /// receipt of its signer is held already.
    fn mark_reached(
        &self,
        id: &EntryId,
        untouched: &BTreeSet<EntryId>,
        dirty: &mut BTreeSet<EntryId>,
    ) {
        let Some(receipt) = self.facts.kept.get(id).and_then(Kept::receipt) else {
            for dependent in self.resting_on(id) {
                if !untouched.contains(&dependent) {
                    self.mark(dependent, dirty);
                }
            }
            return;
        };
        let signed = self
            .facts
            .kept
            .get(id)
            .map(|kept| (kept.chain, kept.number));
        for removal in receipt.removals() {
            if let Some((signer, number)) = signed
                && let Some(asked) = self.dependents.knew.get(&(signer, *removal))
            {
                dirty.extend(
                    asked
                        .iter()
                        .rev()
                        .take_while(|(up_to, _)| *up_to >= number)
                        .map(|(_, id)| *id),
                );
            }
        }
        for head in receipt.heads() {
            for past in self.past_fork(&head.chain) {
                self.mark(past, dirty);
            }
            let undecided = self
                .dependents
                .undecided
                .get(&head.chain)
                .into_iter()
                .flatten()
                .take_while(|(number, _)| *number <= head.number)
                .map(|(_, id)| id)
                .filter(|id| {
                    self.judged.get(*id).is_none_or(|judged| {
                        !matches!(judged.reads.dating, Dating::Late(end) if receipt.time > end)
                    })
                });
            dirty.extend(undecided);
        }
    }

    /// The entries that rest on what the new removal `id` withdraws and whose
    /// answer it leaves as it is. So many removals of one statement cost each
    /// entry one look at each, and no look at the earlier ones again.
    fn untouched_by(&mut self, id: &EntryId) -> BTreeSet<EntryId> {
        let mut untouched = BTreeSet::new();
        for resting in self.resting_on(id) {
            let Some(reads) = self.reads_beside(&resting, id) else {
                continue;
            };
            untouched.insert(resting);
            for (signer, removal, number) in &reads.knew {
                self.dependents
                    .knew
                    .entry((*signer, *removal))
                    .or_default()
                    .insert((*number, resting));
            }
            if let Some(judged) = self.judged.get_mut(&resting) {
                judged.reads.join(reads);
            }
        }
        untouched
    }

    /// What the judgment of `resting` reads more once the removal `id` is
    /// held. `None` when its answer has to be made again.
    fn reads_beside(&mut self, resting: &EntryId, id: &EntryId) -> Option<Reads> {
        let (judged, kept) = (self.judged.get(resting)?, self.facts.kept.get(resting)?);
        let removing = self.facts.kept.get(id)?;
        let Some(Statement::Removal(new)) = removing.statement() else {
            return None;
        };
        let mut reads = Reads::default();
        let same = match &judged.standing.verdict {
            // A removal of the same statement with a lower id cuts it, and
            // that one is the reason that is given.
            Verdict::NotInForce(Lapse::Removed { statement, removal }) => {
                removal < id
                    && new.removes == Removed::Statement(*statement)
                    && (judged.rests == Rests::NOBODY || new.last_in(&kept.chain).is_none())
            }
            Verdict::Accepted => {
                self.judgments = self.judgments.saturating_add(1);
                uncut(&self.facts, kept, &[(removing, new)], &mut reads).is_final()
            }
            _ => false,
        };
        same.then_some(reads)
    }

    fn past_fork(&self, chain: &ChainId) -> Vec<EntryId> {
        match (self.facts.forks.get(chain), self.facts.lines.get(chain)) {
            (Some(fork), Some(line)) => line
                .range(*fork..)
                .flat_map(|(_, at)| at)
                .copied()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Marks an entry and everything whose standing rests on it, and on
    /// that in turn.
    fn mark(&self, id: EntryId, dirty: &mut BTreeSet<EntryId>) {
        let mut seen = BTreeSet::new();
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                dirty.insert(id);
                stack.extend(self.resting_on(&id));
            }
        }
    }

    /// The entries whose force reads whether `id` is in force, or what it
    /// says.
    fn resting_on(&self, id: &EntryId) -> Vec<EntryId> {
        if !self.facts.permitted.contains(id) {
            return Vec::new();
        }
        match self.facts.kept.get(id).map(|kept| &kept.body) {
            Some(Body::Read(Content::Receipt(receipt))) => {
                let mut resting = Vec::new();
                for head in receipt.heads() {
                    // The entries past the fork of a chain it names, which
                    // it may cover, and those whose time it may settle.
                    resting.extend(self.past_fork(&head.chain));
                    resting.extend(
                        self.dependents
                            .dated
                            .get(&head.chain)
                            .into_iter()
                            .flatten()
                            .map(|(_, id)| *id),
                    );
                }
                resting
            }
            Some(Body::Read(Content::Statement(statement))) => {
                self.resting_on_statement(id, statement)
            }
            _ => Vec::new(),
        }
    }

    fn resting_on_statement(&self, id: &EntryId, statement: &Statement) -> Vec<EntryId> {
        let users = |id: &EntryId| Facts::listed(self.dependents.users.get(id));
        match statement {
            Statement::Grant(_) | Statement::ActsFor(_) | Statement::Lending(_) => users(id),
            Statement::LendingAccepted(accepted) => users(&accepted.lending),
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                match self.facts.kept.get(&removed).and_then(Kept::statement) {
                    Some(Statement::LendingAccepted(accepted)) => users(&accepted.lending),
                    _ => users(&removed),
                }
            }
            Statement::NodeKey(_) => Vec::new(),
        }
    }

    /// Judges again an entry whose force counts. The verdict of any other
    /// follows from what it waits for.
    fn rejudge(&mut self, id: EntryId, before: &mut Before) {
        self.judgments = self.judgments.saturating_add(1);
        let Some(kept) = self.facts.kept.get(&id) else {
            return;
        };
        let withheld = !kept.is_full() && self.facts.in_chain.contains(&id);
        if !withheld && !self.facts.permitted.contains(&id) {
            return;
        }
        let judged = judge_force(&self.facts, kept, self.now);
        self.set(id, judged, before);
    }

    /// Stores a judgment, and lists the entry under what the judgment read.
    fn set(&mut self, id: EntryId, judged: Judged, before: &mut Before) {
        let Some(kept) = self.facts.kept.get(&id) else {
            return;
        };
        let (chain, place) = (kept.chain, (kept.number, id));
        let old = self.judged.get(&id);
        before
            .entry(id)
            .or_insert_with(|| old.map(|old| lies(&old.standing)));
        for wake in old.into_iter().flat_map(|old| &old.reads.wakes) {
            if let Some(waking) = self.dependents.wakes.get_mut(wake) {
                waking.remove(&id);
                if waking.is_empty() {
                    self.dependents.wakes.remove(wake);
                }
            }
        }
        for wake in &judged.reads.wakes {
            self.dependents.wakes.entry(*wake).or_default().insert(id);
        }
        // NOTE(ts): an entry is never taken off these two lists. Listing one
        // that no longer reads receipts costs a judgment that changes
        // nothing.
        if judged.reads.dating != Dating::Unread {
            self.dependents
                .dated
                .entry(chain)
                .or_default()
                .insert(place);
        }
        for (signer, removal, number) in &judged.reads.knew {
            self.dependents
                .knew
                .entry((*signer, *removal))
                .or_default()
                .insert((*number, id));
        }
        if matches!(judged.reads.dating, Dating::Open | Dating::Late(_)) {
            self.dependents
                .undecided
                .entry(chain)
                .or_default()
                .insert(place);
        } else if let Some(undecided) = self.dependents.undecided.get_mut(&chain) {
            undecided.remove(&place);
        }
        if matches!(
            judged.standing.verdict,
            Verdict::Pending(_) | Verdict::Unjudged(_) | Verdict::Refused(Refusal::NoAcceptance)
        ) {
            self.unjudged.entry(chain).or_default().insert(id);
        } else if let Some(unjudged) = self.unjudged.get_mut(&chain) {
            unjudged.remove(&id);
            if unjudged.is_empty() {
                self.unjudged.remove(&chain);
            }
        }
        if self.elsewhere(kept, &judged.standing.verdict).is_some() {
            self.crossed.entry(kept.root).or_default().insert(id);
        }
        self.judged.insert(id, judged);
    }

    /// The root's permitted founding, and the founding of its owner.
    pub(crate) fn foundings(&self, root: &Root) -> Vec<EntryId> {
        let owner = self.owner(root).map(|owner| Root::Principal(owner.id));
        [Some(*root), owner.ok().filter(|owner| owner != root)]
            .into_iter()
            .flatten()
            .filter_map(|root| self.facts.roots.get(&root).copied())
            .collect()
    }

    /// Every root with a chain under it.
    pub(crate) fn roots(&self) -> impl Iterator<Item = &Root> {
        self.facts.rooted.keys()
    }

    /// Every chain under `root` with a linked entry.
    pub(crate) fn rooted(&self, root: &Root) -> impl Iterator<Item = &ChainId> {
        self.facts.rooted.get(root).into_iter().flatten()
    }

    pub(crate) fn is_in_chain(&self, id: &EntryId) -> bool {
        self.facts.in_chain.contains(id)
    }

    pub(crate) fn is_linked(&self, id: &EntryId) -> bool {
        self.facts.linked.contains(id)
    }

    /// The linked entries of `chain` past `after`, by number.
    pub(crate) fn line(
        &self,
        chain: &ChainId,
        after: Option<Sequence>,
    ) -> impl Iterator<Item = (Sequence, EntryId)> + '_ {
        let from = after.map_or(Bound::Unbounded, Bound::Excluded);
        self.facts
            .lines
            .get(chain)
            .into_iter()
            .flat_map(move |line| line.range((from, Bound::Unbounded)))
            .flat_map(|(number, at)| at.iter().map(|id| (*number, *id)))
    }

    /// The linked entries of `chain` with this number.
    pub(crate) fn at(&self, chain: &ChainId, number: Sequence) -> Vec<EntryId> {
        Facts::listed(
            self.facts
                .lines
                .get(chain)
                .and_then(|line| line.get(&number)),
        )
    }

    /// The entries held as headers alone in `chain` past `after`, by number.
    pub(crate) fn withheld<'a>(
        &'a self,
        chain: &ChainId,
        after: Option<Sequence>,
    ) -> impl Iterator<Item = (Sequence, EntryId)> + use<'a> {
        // NOTE(ts): every id with the number after the last one comes after
        // this, since no id is less than the least.
        let from = after.map_or(Some(Sequence::FIRST), Sequence::next);
        self.facts
            .withheld
            .get(chain)
            .into_iter()
            .filter_map(move |withheld| from.map(|from| withheld.range((from, EntryId::LEAST)..)))
            .flatten()
            .copied()
    }

    /// The newest entry of each branch of `chain`.
    pub(crate) fn tips(&self, chain: &ChainId) -> Vec<EntryId> {
        let Some(fork) = self.facts.fork_point(chain) else {
            return self
                .last(chain)
                .map(|head| head.entry)
                .into_iter()
                .collect();
        };
        let past: Vec<_> = self
            .line(chain, fork.previous())
            .map(|(_, id)| id)
            .collect();
        let before: BTreeSet<_> = past
            .iter()
            .filter_map(|id| self.facts.kept.get(id)?.before)
            .collect();
        past.into_iter().filter(|id| !before.contains(id)).collect()
    }

    /// The highest head that receipts under `root` name for each chain.
    pub(crate) fn reported(&self, root: &Root) -> impl Iterator<Item = &ChainHead> {
        self.facts
            .reported
            .get(root)
            .into_iter()
            .flat_map(BTreeMap::values)
    }

    /// The one of these for `chain`.
    pub(crate) fn reported_of(&self, root: &Root, chain: &ChainId) -> Option<&ChainHead> {
        self.facts.reported.get(root)?.get(chain)
    }

    pub(crate) fn unjudged(&self, chain: &ChainId) -> impl Iterator<Item = &EntryId> {
        self.unjudged.get(chain).into_iter().flatten()
    }

    /// The statement that `kept`, which is judged so, names under another root.
    /// A node that does not hold that root cannot refuse it, and waits for the
    /// statement.
    pub(crate) fn elsewhere(&self, kept: &Kept, verdict: &Verdict) -> Option<EntryId> {
        if *verdict != Verdict::Refused(Refusal::NotAStatement) {
            return None;
        }
        let Body::Read(content) = &kept.body else {
            return None;
        };
        let named = match content {
            Content::Change(change) => match &change.by {
                ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => *id,
                ActsBy::Designation(_) => return None,
            },
            Content::Statement(statement) => match &**statement {
                Statement::Removal(removal) => {
                    let Removed::Statement(id) = removal.removes;
                    id
                }
                Statement::LendingAccepted(accepted) => accepted.lending,
                _ => return None,
            },
            _ => return None,
        };
        let stated = self.facts.kept.get(&named)?;
        (stated.root != kept.root).then_some(named)
    }

    /// Whether `kept`, which is judged so, is an offer that was refused by what
    /// the founding of the lender says. That is of another root, and nothing here
    /// names the lender but the offer. A node without that founding waits.
    pub(crate) fn is_refused_by_lender(kept: &Kept, verdict: &Verdict) -> bool {
        matches!(
            verdict,
            Verdict::Refused(Refusal::NotTheirStatement | Refusal::NotTheirNode)
        ) && matches!(kept.statement(), Some(Statement::Lending(_)))
    }

    /// Whether the owner of the root accepted the offer `id`, which waits here.
    /// Then this root names the lender. The signer of an acceptance is checked
    /// before the offer is read.
    pub(crate) fn is_taken_up(&self, id: &EntryId) -> bool {
        let waits = Verdict::Pending(Awaiting::Statement(*id));
        let mut waiting = self.waits.get(&Asked::Entry(*id)).into_iter().flatten();
        waiting.any(|half| {
            let kept = self.facts.kept.get(half).and_then(Kept::statement);
            matches!(kept, Some(Statement::LendingAccepted(accepted)) if accepted.lending == *id)
                && self.standing(half).is_some_and(|now| now.verdict == waits)
        })
    }

    /// The entries under `root` of which [`Engine::elsewhere`] says that.
    pub(crate) fn crossed(&self, root: &Root) -> impl Iterator<Item = &EntryId> {
        self.crossed.get(root).into_iter().flatten()
    }

    /// Whether something under `root` that counts names the principal: it owns
    /// the root, holds a grant there, or lent a node to it.
    pub(crate) fn names_principal(&self, root: &Root, id: &PrincipalId) -> bool {
        self.owner(root).is_ok_and(|owner| owner.id == *id)
            || self
                .facts
                .granting
                .get(id)
                .is_some_and(|roots| roots.contains(root))
            || self.facts.lent.contains_key(&(*root, *id))
    }

    /// Whether the signer of `id` may say what it says.
    pub(crate) fn is_permitted(&self, id: &EntryId) -> bool {
        self.facts.permitted.contains(id)
    }

    /// Whether this node takes the founding of `root` for what it holds under
    /// `of`, or under any root: the founding of a thing that `root` owns waits
    /// for it, or an offer that was taken up, or a permitted grant names the
    /// principal it founds.
    ///
    /// Any key can sign an entry that names a principal, so nothing else that
    /// waits brings a founding in.
    pub(crate) fn awaits_founding(&self, root: &Root, of: Option<&Root>) -> bool {
        let is_granted = |id| {
            let roots = self.facts.granting.get(id);
            roots.is_some_and(|roots| of.is_none_or(|of| roots.contains(of)))
        };
        matches!(root, Root::Principal(id) if is_granted(id))
            || self
                .waits
                .get(&Asked::Founding(*root))
                .into_iter()
                .flatten()
                .filter_map(|id| self.facts.kept.get(id))
                .filter(|kept| of.is_none_or(|of| kept.root == *of))
                .any(|kept| {
                    kept.founds.is_some()
                        || matches!(kept.statement(), Some(Statement::Lending(_)))
                            && self.waits_for(&kept.id, root)
                            && self.is_taken_up(&kept.id)
                })
    }

    /// Whether `id` waits for the founding of `root`. An offer that was judged by
    /// it is asked again when that changes, and waits for nothing.
    fn waits_for(&self, id: &EntryId, root: &Root) -> bool {
        let waits = Verdict::Pending(Awaiting::Founding(*root));
        self.standing(id).is_some_and(|now| now.verdict == waits)
    }

    /// Whether the statement `id` lets its holder act now, by this node's
    /// clock and by the removals it holds.
    fn speaks_now(&self, id: &EntryId) -> bool {
        self.force_now(id)
            .is_some_and(|force| force.lapse.is_none())
    }

    /// Whether a statement under `root` that was for a node with `key` was
    /// removed or is past its end.
    pub(crate) fn lapsed_for(&self, root: &Root, key: &PublicKey) -> bool {
        let node = NodeId::of_first_key(key);
        let through = Facts::listed(self.facts.listed.get(key))
            .into_iter()
            .flat_map(|principal| Facts::listed(self.facts.grants.get(&(*root, principal))));
        Facts::listed(self.facts.speaking.get(&(*root, node)))
            .into_iter()
            .chain(through)
            .filter_map(|id| self.force_now(&id)?.lapse)
            .any(|lapse| matches!(lapse, Lapse::Removed { .. } | Lapse::Expired { .. }))
    }

    fn force_now(&self, id: &EntryId) -> Option<Force> {
        // NOTE(ts): asked of an entry past every number, which nothing
        // finished before and no removal names.
        let next = self.facts.kept.get(id).map(|stated| Kept {
            number: Sequence::LAST,
            body: Body::Withheld,
            ..stated.clone()
        })?;
        let mut reads = Reads::default();
        Some(under(&self.facts, &next, id, self.now, &mut reads))
    }

    pub(crate) fn statement(&self, id: &EntryId) -> Option<&Statement> {
        self.facts.kept.get(id)?.statement()
    }

    /// Every statement under `root` that lets a node or a principal act or
    /// read there now.
    pub(crate) fn speaking_under(&self, root: &Root) -> Vec<EntryId> {
        let of_nodes = self.facts.speaking.iter();
        let of_nodes = of_nodes.filter(|((under, _), _)| under == root);
        let of_principals = self.facts.grants.iter();
        let of_principals = of_principals.filter(|((under, _), _)| under == root);
        let ids: BTreeSet<EntryId> = of_nodes
            .flat_map(|(_, ids)| ids)
            .chain(of_principals.flat_map(|(_, ids)| ids))
            .copied()
            .collect();
        ids.into_iter().filter(|id| self.speaks_now(id)).collect()
    }

    /// The statements under `root` that let `node` act or read there now.
    pub(crate) fn speaking(&self, root: &Root, node: &NodeId) -> Vec<EntryId> {
        Facts::listed(self.facts.speaking.get(&(*root, *node)))
            .into_iter()
            .filter(|id| self.speaks_now(id))
            .collect()
    }

    /// The grants under `root` that a principal that lists `key` holds now,
    /// each with that principal.
    pub(crate) fn granted_through(
        &self,
        root: &Root,
        key: &PublicKey,
    ) -> Vec<(EntryId, PrincipalId)> {
        Facts::listed(self.facts.listed.get(key))
            .into_iter()
            .flat_map(|principal| {
                Facts::listed(self.facts.grants.get(&(*root, principal)))
                    .into_iter()
                    .map(move |id| (id, principal))
            })
            .filter(|(id, _)| self.speaks_now(id))
            .collect()
    }

    /// Whether the list of the root's owner has a node with `key`.
    pub(crate) fn lists(&self, root: &Root, key: &PublicKey) -> bool {
        self.owner(root).is_ok_and(|owner| {
            owner
                .nodes
                .members()
                .iter()
                .any(|member| member.key == *key)
        })
    }

    /// Whether the signer of `kept` may write at that point. `kept` need not be
    /// held.
    pub(crate) fn right(&self, kept: &Kept) -> Right {
        let (root, key) = (kept.root, kept.key);
        if self.owner(&root).is_err() {
            return Right::Open;
        }
        if self.lists(&root, &key) {
            return Right::Yes;
        }
        let lets_write = |id: &EntryId| match self.statement(id) {
            Some(Statement::Grant(grant)) => grant.access.allows(Access::Write),
            Some(Statement::ActsFor(_) | Statement::Lending(_)) => true,
            _ => false,
        };
        let node = self.facts.speaking.get(&(root, NodeId::of_first_key(&key)));
        let through = self
            .facts
            .listed
            .get(&key)
            .into_iter()
            .flatten()
            .flat_map(|principal| {
                // NOTE(ts): a voter of a lender signs the removal of what it
                // lent.
                let lent = self
                    .principal(principal)
                    .is_some_and(|lender| votes(&lender.nodes, &key));
                let lent = lent.then(|| self.facts.lent.get(&(root, *principal)));
                let grants = self.facts.grants.get(&(root, *principal));
                grants.into_iter().chain(lent.flatten()).flatten()
            });
        let best = node
            .into_iter()
            .flatten()
            .chain(through)
            .filter(|id| lets_write(id))
            .map(|id| self.right_by(kept, id))
            .max();
        best.unwrap_or_else(|| {
            if self.facts.is_named(&root, &key) {
                Right::No
            } else {
                Right::Open
            }
        })
    }

    /// The same, by one statement that lets the signer write.
    fn right_by(&self, kept: &Kept, id: &EntryId) -> Right {
        let force = under(&self.facts, kept, id, self.now, &mut Reads::default());
        if force.lapse.is_none() {
            Right::Yes
        } else if force.is_cut_for_good() {
            Right::No
        } else if matches!(
            force.lapse,
            Some(Lapse::Removed { .. } | Lapse::Expired { .. })
        ) {
            Right::Lapsed
        } else {
            Right::Open
        }
    }

    /// The removals that a receipt under `root` names and this node does not
    /// hold there.
    pub(crate) fn unheld_removals(&self, root: &Root) -> BTreeSet<EntryId> {
        let signers = self
            .owner(root)
            .into_iter()
            .flat_map(|owner| owner.nodes.members())
            .map(|member| ChainId::of(&member.key, root));
        signers
            .flat_map(|chain| {
                self.facts
                    .namings
                    .range((chain, EntryId::LEAST)..)
                    .take_while(move |((of, _), _)| *of == chain)
            })
            .map(|((_, removal), _)| *removal)
            .filter(|removal| {
                let kept = self.facts.kept.get(removal);
                kept.is_none_or(|kept| kept.root != *root)
            })
            .collect()
    }

    /// The grants under `root` that stand now and whose principal this node
    /// does not hold the founding of, so it cannot tell which nodes they are
    /// for.
    pub(crate) fn unlisted(&self, root: &Root) -> Vec<EntryId> {
        self.facts
            .granting
            .iter()
            .filter(|(id, roots)| roots.contains(root) && self.principal(id).is_none())
            .flat_map(|(id, _)| Facts::listed(self.facts.grants.get(&(*root, *id))))
            .filter(|id| self.speaks_now(id))
            .collect()
    }

    /// Every node that may hold something of `root` now, whatever lets it:
    /// the owner's list, a statement that names the node, or a grant to a
    /// principal that lists it.
    pub(crate) fn holders(&self, root: &Root) -> BTreeSet<NodeId> {
        let members = |id: &PrincipalId| {
            self.principal(id)
                .into_iter()
                .flat_map(|founding| founding.nodes.members())
                .map(|member| member.node)
        };
        let mut holders: BTreeSet<_> = self
            .owner(root)
            .into_iter()
            .flat_map(|owner| owner.nodes.members())
            .map(|member| member.node)
            .collect();
        holders.extend(
            self.facts
                .nodes
                .range((*root, NodeId::LEAST)..)
                .take_while(|(under, _)| under == root)
                .filter(|(_, node)| !self.speaking(root, node).is_empty())
                .map(|(_, node)| *node),
        );
        for (principal, roots) in &self.facts.granting {
            if roots.contains(root)
                && Facts::listed(self.facts.grants.get(&(*root, *principal)))
                    .iter()
                    .any(|id| self.speaks_now(id))
            {
                holders.extend(members(principal));
            }
        }
        holders
    }
}
