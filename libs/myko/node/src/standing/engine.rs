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
    Access, ActsBy, CONTROL, ChainHead, ChainId, Content, EntryId, FoundPrincipal, Grant, Holder,
    NodeId, PrincipalId, PublicKey, Removed, Root, Sequence, Statement, Subject, TypeName,
    WallTime,
};
use myko_journal::{Journal, JournalError, Record, Shelf};

use crate::state::Judges;

use super::{
    Admission, Awaiting, Body, Dating, Judged, Kept, Owner, Reads, Standing, Verdict, View, admit,
    answer,
    cold::{Cold, Run},
    judge, judge_force, link, owner, under,
};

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
    removals: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The receipts that name a head for a chain, by the head's number.
    receipts: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The receipts in a signer's chain that name a head for a chain, by
    /// their number in the signer's chain.
    signed: BTreeMap<(ChainId, ChainId), BTreeMap<Sequence, BTreeSet<EntryId>>>,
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
        let at = self
            .lines
            .entry(kept.chain)
            .or_default()
            .entry(kept.number)
            .or_default();
        at.insert(id);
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
            self.hidden
                .entry((kept.root, kept.key))
                .or_default()
                .insert((kept.number, id));
        }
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
                    self.receipts
                        .entry(head.chain)
                        .or_default()
                        .insert((head.number, id));
                    self.signed
                        .entry((chain, head.chain))
                        .or_default()
                        .entry(number)
                        .or_default()
                        .insert(id);
                }
            }
            Content::Statement(statement) => {
                let statement = statement.clone();
                self.permit_statement(id, root, &statement, &mut changed);
            }
            Content::Change(_) | Content::ChangeNodes(_) => {}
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
                Holder::Node(node) => self.name_node(root, *node, changed),
                Holder::Principal(holder) => {
                    self.grants.entry((root, *holder)).or_default().insert(id);
                    self.granting.entry(*holder).or_default().insert(root);
                    self.name_list(root, holder, false, changed);
                }
            },
            Statement::ActsFor(acts) => self.name_node(root, acts.node, changed),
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
                    self.name_node(root, node, changed);
                    self.name_list(root, &lender, true, changed);
                }
            }
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                self.removals.entry(removed).or_default().insert(id);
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

    fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        let receipts = self.signed.get(&(*signer, *chain))?;
        let (_, latest) = match self.forks.get(signer) {
            Some(fork) => receipts.range(..*fork).next_back()?,
            None => receipts.iter().next_back()?,
        };
        let receipt = self.kept.get(latest.first()?)?.receipt()?;
        receipt
            .heads()
            .iter()
            .find(|head| head.chain == *chain)
            .copied()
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

    fn receipts_by(&self, signer: &ChainId, chain: &ChainId, number: Sequence) -> Vec<EntryId> {
        self.signed
            .get(&(*signer, *chain))
            .into_iter()
            // The latest first, since it is the likeliest to have seen more.
            .flat_map(|receipts| receipts.range(..=number).rev())
            .flat_map(|(_, ids)| ids)
            .copied()
            .collect()
    }

    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId> {
        let hidden = self.hidden.get(&(*root, *key))?;
        hidden.first().map(|(_, id)| *id)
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
    /// The entries whose judgment asked what a signer had seen of a chain,
    /// by the signer's chain and that one, with the number it asked up to.
    seen: BTreeMap<(ChainId, ChainId), BTreeSet<(Sequence, EntryId)>>,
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
    dependents: Dependents,
    judgments: u64,
    /// The settled entries that this engine left on the disk.
    cold: Cold,
    /// The entries read back from the disk and not judged again yet.
    thawed: Vec<EntryId>,
    /// The statements whose users were asked for since the last sweep.
    asked_users: RefCell<BTreeSet<EntryId>>,
    /// The entries whose place or judgment changed since the last fold.
    touched: BTreeSet<EntryId>,
}

/// An entry that an arrival or the clock put on another shelf.
#[derive(Debug, Clone, Copy)]
pub struct Moved {
    pub id: EntryId,
    /// `None` for an entry that is new.
    pub was: Option<Shelf>,
}

pub type Moves = Vec<Moved>;

/// What the engine asks the journal to keep: which entries it holds in
/// memory, and the runs of those it does not.
pub struct Marks {
    /// Each entry with whether it is linked, or `None` for one that is no
    /// longer in memory.
    pub hot: Vec<(EntryId, Option<bool>)>,
    pub runs: Vec<(ChainId, Sequence, Option<Run>)>,
}

/// The shelf each touched entry lay on before, `None` for a new one.
type Before = BTreeMap<EntryId, Option<Shelf>>;

/// What an arrival made new, in the order it did.
#[derive(Default)]
struct Fresh {
    linked: Vec<(EntryId, Reshaped)>,
    /// The headers that are in their chain now.
    withheld: Vec<EntryId>,
    permitted: Vec<EntryId>,
}

impl Judges for Engine {
    fn root_of(&self, chain: &ChainId) -> Option<Root> {
        self.opening(chain).map(|(_, root)| root)
    }

    fn accepts(&self, record: &Record) -> bool {
        match self.judged.get(&record.header().id()) {
            Some(judged) => judged.standing.shelf() == Shelf::Accepted,
            None => self.is_cold(record),
        }
    }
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
            dependents: Dependents::default(),
            judgments: 0,
            cold: Cold::default(),
            thawed: Vec::new(),
            asked_users: RefCell::default(),
            touched: BTreeSet::new(),
        }
    }

    /// The engine as it was when the journal stored `runs` and the entries in
    /// `hot`, each with whether it was linked. The clock may have moved since.
    pub(crate) fn restore<J: Journal>(
        now: WallTime,
        openings: BTreeMap<ChainId, (PublicKey, Root)>,
        runs: Vec<(ChainId, Sequence, Run)>,
        hot: Vec<(Kept, bool)>,
        journal: &J,
    ) -> Result<Self, JournalError> {
        let mut engine = Self {
            openings,
            cold: Cold::of(runs),
            ..Self::new(now)
        };
        let mut queue = Vec::new();
        for (kept, linked) in hot {
            let id = kept.id;
            engine.facts.kept.insert(id, kept);
            if linked {
                engine.facts.link(id);
            }
            queue.push(id);
        }
        let all = queue.iter().copied().collect();
        engine.settle(queue, all, journal)?;
        Ok(engine)
    }

    /// Whether every number of each chain up to its last linked one is held
    /// in memory or lies in a run.
    pub(crate) fn is_whole(&self) -> bool {
        self.openings.keys().all(|chain| {
            let line = self.facts.lines.get(chain);
            let linked = line.map(|line| line.keys().copied().collect());
            self.cold.is_whole(chain, linked.unwrap_or_default())
        })
    }

    /// Whether `record` was left on the disk: the entry its chain has at its
    /// number, accepted for good.
    pub(crate) fn is_cold(&self, record: &Record) -> bool {
        !self.facts.kept.contains_key(&record.header().id())
            && self
                .cold
                .holds(&record.header().chain(), record.number())
                .is_some()
    }

    /// Whether an entry of `chain` with this number was left on the disk.
    pub(crate) fn is_past(&self, chain: &ChainId, number: Sequence) -> bool {
        self.cold.holds(chain, number).is_some()
    }

    /// Everything in memory and every run, for a journal that holds no marks.
    pub(crate) fn all_marks(&mut self) -> Marks {
        self.touched.extend(self.facts.kept.keys());
        let mut marks = self.fold();
        marks.runs = self.cold.all();
        marks
    }

    /// The standing of an entry that was left on the disk.
    pub(crate) fn standing_on_disk(&self, record: &Record) -> Option<Standing> {
        if !self.is_cold(record) {
            return None;
        }
        let kept = Kept::of(record.durable(), self.opening(&record.header().chain())?);
        let judged = judge_force(&self.facts, &kept, self.now);
        Some(answer(&self.facts, &kept, &judged))
    }

    /// Takes a cold entry back into memory. It is judged before the arrival
    /// that asked for it is done.
    fn thaw(&mut self, kept: Kept) {
        let (id, chain, number) = (kept.id, kept.chain, kept.number);
        let Some(by) = self.cold.take(&chain, number) else {
            return;
        };
        self.facts.kept.insert(id, kept);
        self.facts.linked.insert(id);
        self.facts
            .lines
            .entry(chain)
            .or_default()
            .entry(number)
            .or_default()
            .insert(id);
        self.facts.in_chain.insert(id);
        self.facts.permitted.insert(id);
        if let Some(by) = by {
            self.dependents.users.entry(by).or_default().insert(id);
        }
        self.judged.insert(id, Judged::of(true, Verdict::Accepted));
        self.thawed.push(id);
    }

    /// Brings `id` into memory when it was left on the disk.
    fn bring<J: Journal>(&mut self, id: &EntryId, journal: &J) -> Result<(), JournalError> {
        if self.cold.is_empty() || self.facts.kept.contains_key(id) {
            return Ok(());
        }
        if let Some(record) = journal.entry(id)?
            && self.is_cold(&record)
            && let Some(opening) = self.opening(&record.header().chain())
        {
            self.thaw(Kept::of(record.durable(), opening));
        }
        Ok(())
    }

    /// The cold entry of `chain` with this number.
    fn cold_at<J: Journal>(
        &self,
        chain: &ChainId,
        number: Sequence,
        journal: &J,
    ) -> Result<Kept, JournalError> {
        let opening = self.opening(chain);
        journal
            .at(chain, number)?
            .iter()
            .find(|record| self.is_cold(record))
            .and_then(|record| Some(Kept::of(record.durable(), opening?)))
            .ok_or_else(|| JournalError(format!("it no longer holds entry {number:?} of {chain}")))
    }

    /// The entries the rules read to link and permit `kept`.
    fn read_for(&self, kept: &Kept) -> [Option<EntryId>; 2] {
        let before = kept
            .before
            .filter(|_| !self.facts.linked.contains(&kept.id));
        let named = match &kept.body {
            Body::Read(Content::Change(change)) => match &change.by {
                ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => Some(*id),
                ActsBy::Designation(_) => None,
            },
            Body::Read(Content::Statement(statement)) => match &**statement {
                Statement::LendingAccepted(accepted) => Some(accepted.lending),
                Statement::Removal(removal) => {
                    let Removed::Statement(removed) = removal.removes;
                    Some(removed)
                }
                _ => None,
            },
            _ => None,
        };
        [before, named]
    }

    /// Brings what the rules read to judge `kept`, an entry that may not
    /// arrive, into memory.
    pub(crate) fn prepare<J: Journal>(
        &mut self,
        kept: &Kept,
        journal: &J,
    ) -> Result<(), JournalError> {
        for id in self.read_for(kept).into_iter().flatten() {
            self.bring(&id, journal)?;
        }
        for id in std::mem::take(&mut self.thawed) {
            self.rejudge(id, &mut Before::new());
        }
        Ok(())
    }

    /// Judges again, on the disk, the cold entries that rest on a statement
    /// whose force may have changed. Those that no longer stand for good come
    /// back into memory.
    fn sweep<J: Journal>(&mut self, before: &mut Before, journal: &J) -> Result<(), JournalError> {
        for statement in std::mem::take(self.asked_users.get_mut()) {
            for (chain, number) in self.cold.resting_on(&statement) {
                let kept = self.cold_at(&chain, number, journal)?;
                self.judgments = self.judgments.saturating_add(1);
                let judged = judge_force(&self.facts, &kept, self.now);
                if !judged.is_settled() {
                    let id = kept.id;
                    self.thaw(kept);
                    self.set(id, judged, before);
                }
            }
        }
        self.thawed.clear();
        Ok(())
    }

    /// The place of an entry that can be left on the disk, and the statement
    /// it rests on: an accepted change that no clock, no receipt and no
    /// waiting entry reads, below any fork and not the last of its chain.
    fn foldable(&self, id: &EntryId) -> Option<(ChainId, Sequence, Option<EntryId>)> {
        let kept = self.facts.kept.get(id)?;
        let Body::Read(Content::Change(change)) = &kept.body else {
            return None;
        };
        let (last, _) = self.facts.lines.get(&kept.chain)?.last_key_value()?;
        let settled = self.facts.permitted.contains(id)
            && &*change.ty.package != CONTROL
            && kept.number < *last
            && self
                .facts
                .forks
                .get(&kept.chain)
                .is_none_or(|fork| kept.number < *fork)
            && self.judged.get(id)?.is_settled()
            && !self.dependents.naming.contains_key(id)
            && !self.waits.contains_key(&Asked::Entry(*id));
        let by = match &change.by {
            ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => Some(*id),
            ActsBy::Designation(_) => None,
        };
        settled.then_some((kept.chain, kept.number, by))
    }

    /// Leaves on the disk what no longer needs to be in memory, and returns
    /// what changed since the last call for the journal to keep. The journal
    /// must hold every entry the engine does, or be about to.
    pub(crate) fn fold(&mut self) -> Marks {
        let touched = std::mem::take(&mut self.touched);
        for id in &touched {
            let Some((chain, number, by)) = self.foldable(id) else {
                continue;
            };
            self.facts.kept.remove(id);
            self.facts.linked.remove(id);
            if let Some(line) = self.facts.lines.get_mut(&chain) {
                line.remove(&number);
            }
            self.facts.in_chain.remove(id);
            self.facts.permitted.remove(id);
            self.judged.remove(id);
            if let Some(by) = &by
                && let Some(users) = self.dependents.users.get_mut(by)
            {
                users.remove(id);
                if users.is_empty() {
                    self.dependents.users.remove(by);
                }
            }
            self.cold.add(chain, number, by);
        }
        let hot = touched
            .into_iter()
            .map(|id| {
                let held = self.facts.kept.contains_key(&id);
                (id, held.then(|| self.facts.linked.contains(&id)))
            })
            .collect();
        Marks {
            hot,
            runs: self.cold.changed(),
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

    pub(crate) fn principal(&self, id: &PrincipalId) -> Option<&FoundPrincipal> {
        super::principal(&self.facts, id)
    }

    pub(crate) fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        self.facts.fork_point(chain)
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

    pub(crate) fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        self.facts.counted_head(signer, chain)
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
        let line = self.facts.lines.get(chain)?;
        let withheld = |id| self.facts.kept.get(id).is_some_and(|kept| !kept.is_full());
        line.iter()
            .find(|(_, at)| at.iter().any(withheld))
            .map(|(number, _)| *number)
    }

    /// Takes one entry into the kept set, or its content when the node held
    /// its header alone.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read. The engine is of no
    /// use then.
    pub(crate) fn arrive<J: Journal>(
        &mut self,
        kept: Kept,
        journal: &J,
    ) -> Result<Moves, JournalError> {
        let id = kept.id;
        // The entry before this one may be the last of its chain no longer.
        self.touched.extend(kept.before);
        self.openings
            .entry(kept.chain)
            .or_insert((kept.key, kept.root));
        self.facts.uncover(&id);
        // The entry is placed again, now with what it says.
        self.facts.in_chain.remove(&id);
        self.facts.kept.insert(id, kept);
        let mut queue = self.woken(&[Asked::Entry(id)]);
        queue.push(id);
        self.settle(queue, BTreeSet::new(), journal)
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
            .filter_map(|(id, was)| {
                let now = self.judged.get(&id)?.standing.shelf();
                (was != Some(now)).then_some(Moved { id, was })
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
    ///
    /// `dirty` are entries to judge again whatever arrived. An engine that is
    /// restored judges every entry it holds, and trusts the runs.
    fn settle<J: Journal>(
        &mut self,
        mut queue: Vec<EntryId>,
        mut dirty: BTreeSet<EntryId>,
        journal: &J,
    ) -> Result<Moves, JournalError> {
        let restoring = !dirty.is_empty();
        let mut before = Before::new();
        let mut fresh = Fresh::default();
        while let Some(id) = queue.pop() {
            if !self.facts.permitted.contains(&id) {
                let changed = self.attempt(id, &mut fresh, &mut before, journal)?;
                queue.extend(self.woken(&changed));
            }
        }
        for id in &fresh.permitted {
            for head in self.register(id) {
                self.bring(&head, journal)?;
            }
        }
        for (id, reshaped) in &fresh.linked {
            self.mark_linked(id, *reshaped, &mut dirty);
        }
        dirty.extend(fresh.withheld);
        for id in &fresh.permitted {
            self.mark_permitted(id, &mut dirty);
        }
        dirty.extend(&self.thawed);
        for id in dirty {
            self.rejudge(id, &mut before);
        }
        if restoring {
            self.asked_users.get_mut().clear();
        }
        self.sweep(&mut before, journal)?;
        Ok(self.moves(before))
    }

    /// Tries one entry that is not permitted. Returns the questions whose
    /// answer it changed.
    fn attempt<J: Journal>(
        &mut self,
        id: EntryId,
        fresh: &mut Fresh,
        before: &mut Before,
        journal: &J,
    ) -> Result<Vec<Asked>, JournalError> {
        let read = self.facts.kept.get(&id).map(|kept| self.read_for(kept));
        for id in read.into_iter().flatten().flatten() {
            self.bring(&id, journal)?;
        }
        let Some(kept) = self.facts.kept.get(&id) else {
            return Ok(Vec::new());
        };
        self.judgments = self.judgments.saturating_add(1);
        let mut changed = Vec::new();
        if !self.facts.linked.contains(&id) {
            let (linked, asked) = self.facts.trace(|facts| link(facts, kept));
            if let Err(verdict) = linked {
                self.wait(id, asked);
                self.set(id, Judged::of(false, verdict), before);
                return Ok(changed);
            }
            // NOTE(ts): a linked entry that is not past the last one forks
            // its chain, and every entry from there on is judged again.
            let (chain, number) = (kept.chain, kept.number);
            for number in self.cold.from(&chain, number) {
                let kept = self.cold_at(&chain, number, journal)?;
                self.thaw(kept);
            }
            let reshaped = self.facts.link(id);
            fresh.linked.push((id, reshaped));
            changed.push(Asked::Entry(id));
        }
        let Some(kept) = self.facts.kept.get(&id) else {
            return Ok(changed);
        };
        let (admission, asked) = self.facts.trace(|facts| admit(facts, kept));
        match admission {
            Admission::Permitted => {
                self.wait(id, Vec::new());
                self.facts.place(id);
                changed.extend(self.facts.permit(id));
                fresh.permitted.push(id);
            }
            Admission::Not(Verdict::Withheld) => {
                self.wait(id, Vec::new());
                self.facts.place(id);
                fresh.withheld.push(id);
            }
            Admission::Not(verdict) => {
                self.wait(id, asked);
                self.facts.place(id);
                self.set(id, Judged::of(true, verdict), before);
            }
            Admission::Unnamed(verdict) => {
                self.wait(id, asked);
                self.set(id, Judged::of(false, verdict), before);
            }
        }
        Ok(changed)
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
    /// the heads it names. Returns those heads.
    fn register(&mut self, id: &EntryId) -> Vec<EntryId> {
        let Some(Body::Read(content)) = self.facts.kept.get(id).map(|kept| &kept.body) else {
            return Vec::new();
        };
        let heads = match content {
            Content::Change(change) => {
                if let ActsBy::Statement(named) | ActsBy::Grant { grant: named, .. } = &change.by {
                    self.dependents.users.entry(*named).or_default().insert(*id);
                }
                return Vec::new();
            }
            Content::Receipt(receipt) => receipt.heads(),
            Content::Statement(statement) => match &**statement {
                Statement::Removal(removal) => removal.last(),
                _ => return Vec::new(),
            },
            _ => return Vec::new(),
        };
        let heads: Vec<EntryId> = heads.iter().map(|head| head.entry).collect();
        for head in &heads {
            self.dependents.naming.entry(*head).or_default().insert(*id);
        }
        heads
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
            self.mark_reached(naming, dirty);
        }
    }

    /// Marks what a newly permitted entry can change.
    fn mark_permitted(&self, id: &EntryId, dirty: &mut BTreeSet<EntryId>) {
        dirty.insert(*id);
        self.mark_reached(id, dirty);
    }

    /// Marks what may change when an entry counts for the first time, or
    /// reaches further than it did. A receipt then only adds to what receipts
    /// say of an entry's time, so an entry whose time is settled stays out.
    /// It takes something back only when it shows that its signer had seen a
    /// removal before a receipt that is held already.
    fn mark_reached(&self, id: &EntryId, dirty: &mut BTreeSet<EntryId>) {
        let Some(receipt) = self.facts.kept.get(id).and_then(Kept::receipt) else {
            for dependent in self.resting_on(id) {
                self.mark(dependent, dirty);
            }
            return;
        };
        let signed = self
            .facts
            .kept
            .get(id)
            .map(|kept| (kept.chain, kept.number));
        for head in receipt.heads() {
            if let Some((signer, number)) = signed
                && let Some(asked) = self.dependents.seen.get(&(signer, head.chain))
            {
                dirty.extend(
                    asked
                        .iter()
                        .rev()
                        .take_while(|(up_to, _)| *up_to >= number)
                        .map(|(_, id)| *id),
                );
            }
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
        let users = |id: &EntryId| {
            self.asked_users.borrow_mut().insert(*id);
            Facts::listed(self.dependents.users.get(id))
        };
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
        self.touched.insert(id);
        let (chain, place) = (kept.chain, (kept.number, id));
        let old = self.judged.get(&id);
        before
            .entry(id)
            .or_insert_with(|| old.map(|old| old.standing.shelf()));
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
        // NOTE(ts): an entry is never taken off this list. Listing one
        // that no longer reads receipts costs a judgment that changes
        // nothing.
        if judged.reads.dating != Dating::Unread {
            self.dependents
                .dated
                .entry(chain)
                .or_default()
                .insert(place);
        }
        for (signer, of, number) in &judged.reads.seen {
            self.dependents
                .seen
                .entry((*signer, *of))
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
        self.judged.insert(id, judged);
    }
}
