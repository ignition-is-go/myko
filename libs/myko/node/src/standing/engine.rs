//! The node's own answer: the standing of every kept entry, kept up to date
//! as entries arrive.
//!
//! It answers [`View`] from indexes, so judging one entry reads what that
//! entry rests on and not the whole set. An arrival is handled in two steps,
//! as the function is written. First the entries that waited for it are
//! tried for admission, each waking those that waited for it in turn.
//! Admission only grows, so the order plays no part. Then every admitted
//! entry whose force the arrival can change is judged again. Force reads
//! admission and never another entry's force, so one pass is enough, in any
//! order.
//!
//! What an arrival can change is found through the dependents of what
//! changed: the changes that rest on a statement, the entries past a fork
//! that a receipt may cover, the entries whose time a receipt may settle.
//! The list errs on the wide side. A wide list costs a judgment that
//! changes nothing, and a narrow one would leave an old answer in place.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

use myko_entry::{
    ActsBy, ChainHead, ChainId, Content, EntryId, FoundPrincipal, Grant, Holder, NodeId,
    PrincipalId, PublicKey, Removed, Root, Sequence, Statement, WallTime,
};
use myko_journal::Shelf;

use super::{
    Awaiting, Body, Judged, Kept, Owner, Standing, Verdict, View, admit, judge, judge_admitted,
    owner,
};

/// A question admission asks whose answer can change. An entry that is not
/// admitted is tried again when the answer to one it asked changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Asked {
    /// Whether an entry is kept, admitted, and held with its content.
    Entry(EntryId),
    Founding(Root),
    /// Which principals list a node.
    Lists(NodeId),
    Grants(Root, PrincipalId),
    /// Whether a statement under a root names a node itself.
    Naming(Root, NodeId),
    Acceptances(EntryId),
}

/// The kept set, the admitted entries, and indexes over the admitted ones.
#[derive(Default)]
struct Facts {
    kept: BTreeMap<EntryId, Kept>,
    admitted: BTreeSet<EntryId>,
    /// The founding of each root.
    roots: BTreeMap<Root, EntryId>,
    /// The principals whose founding lists a node.
    lists: BTreeMap<NodeId, BTreeSet<PrincipalId>>,
    /// The entries of each chain by number. A number with two is a fork.
    lines: BTreeMap<ChainId, BTreeMap<Sequence, BTreeSet<EntryId>>>,
    /// The lowest forked number of each forked chain.
    forks: BTreeMap<ChainId, Sequence>,
    frozen: BTreeSet<PublicKey>,
    /// The grants a principal holds under a root.
    grants: BTreeMap<(Root, PrincipalId), BTreeSet<EntryId>>,
    /// The nodes that an acts-for statement, a lending or a grant names.
    naming: BTreeSet<(Root, NodeId)>,
    acceptances: BTreeMap<EntryId, BTreeSet<EntryId>>,
    removals: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The receipts that name a head for a chain.
    receipts: BTreeMap<ChainId, BTreeSet<EntryId>>,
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

    /// Tries `kept` for admission, and returns the answer with every
    /// question it asked.
    fn try_admit(&self, kept: &Kept) -> (Result<(), Verdict>, Vec<Asked>) {
        self.asked.borrow_mut().clear();
        self.tracing.set(true);
        let outcome = admit(self, kept);
        self.tracing.set(false);
        (outcome, std::mem::take(&mut *self.asked.borrow_mut()))
    }

    /// Takes a newly admitted entry into the indexes. Returns the
    /// questions whose answer changed.
    fn add(&mut self, id: EntryId) -> Vec<Asked> {
        let Some(kept) = self.kept.get(&id) else {
            return Vec::new();
        };
        self.admitted.insert(id);
        let at = self
            .lines
            .entry(kept.chain)
            .or_default()
            .entry(kept.number)
            .or_default();
        at.insert(id);
        if at.len() > 1 {
            let number = kept.number;
            self.forks
                .entry(kept.chain)
                .and_modify(|fork| *fork = number.min(*fork))
                .or_insert(number);
            self.frozen.insert(kept.key);
        }
        self.read(id)
    }

    /// Takes the content of an admitted entry into the indexes. Returns the
    /// questions whose answer changed.
    fn read(&mut self, id: EntryId) -> Vec<Asked> {
        let Some(kept) = self.kept.get(&id) else {
            return Vec::new();
        };
        let mut changed = vec![Asked::Entry(id)];
        if let Some(root) = kept.founds {
            self.roots.insert(root, id);
            changed.push(Asked::Founding(root));
        }
        let root = kept.root;
        match &kept.body {
            Body::Read(Content::FoundPrincipal(FoundPrincipal { nodes, .. })) => {
                if let Some(Root::Principal(principal)) = kept.founds {
                    for member in nodes.members() {
                        self.lists.entry(member.node).or_default().insert(principal);
                        changed.push(Asked::Lists(member.node));
                    }
                }
            }
            Body::Read(Content::Receipt(receipt)) => {
                for head in receipt.heads() {
                    self.receipts.entry(head.chain).or_default().insert(id);
                    self.signed
                        .entry((kept.chain, head.chain))
                        .or_default()
                        .entry(kept.number)
                        .or_default()
                        .insert(id);
                }
            }
            Body::Read(Content::Statement(statement)) => match &**statement {
                Statement::Grant(Grant {
                    holder: Holder::Principal(holder),
                    ..
                }) => {
                    self.grants.entry((root, *holder)).or_default().insert(id);
                    changed.push(Asked::Grants(root, *holder));
                }
                Statement::Grant(Grant {
                    holder: Holder::Node(node),
                    ..
                }) => {
                    self.naming.insert((root, *node));
                    changed.push(Asked::Naming(root, *node));
                }
                Statement::ActsFor(acts) => {
                    self.naming.insert((root, acts.node));
                    changed.push(Asked::Naming(root, acts.node));
                }
                Statement::Lending(lending) => {
                    self.naming.insert((root, lending.node));
                    changed.push(Asked::Naming(root, lending.node));
                }
                Statement::LendingAccepted(accepted) => {
                    self.acceptances
                        .entry(accepted.lending)
                        .or_default()
                        .insert(id);
                    changed.push(Asked::Acceptances(accepted.lending));
                }
                Statement::Removal(removal) => {
                    let Removed::Statement(removed) = removal.removes;
                    self.removals.entry(removed).or_default().insert(id);
                }
                Statement::NodeKey(_) => {}
            },
            _ => {}
        }
        changed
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

    fn is_admitted(&self, id: &EntryId) -> bool {
        self.ask(Asked::Entry(*id));
        self.admitted.contains(id)
    }

    fn founding(&self, root: &Root) -> Option<&Kept> {
        self.ask(Asked::Founding(*root));
        self.kept.get(self.roots.get(root)?)
    }

    fn grants_to(&self, root: &Root, holder: &PrincipalId) -> Vec<EntryId> {
        self.ask(Asked::Grants(*root, *holder));
        Self::listed(self.grants.get(&(*root, *holder)))
    }

    fn acceptances_of(&self, lending: &EntryId) -> Vec<EntryId> {
        self.ask(Asked::Acceptances(*lending));
        Self::listed(self.acceptances.get(lending))
    }

    fn removals_of(&self, statement: &EntryId) -> Vec<EntryId> {
        Self::listed(self.removals.get(statement))
    }

    fn names(&self, root: &Root, node: &NodeId) -> bool {
        self.ask(Asked::Naming(*root, *node));
        self.ask(Asked::Lists(*node));
        self.naming.contains(&(*root, *node))
            || self.lists.get(node).into_iter().flatten().any(|principal| {
                self.ask(Asked::Grants(*root, *principal));
                self.grants
                    .get(&(*root, *principal))
                    .is_some_and(|grants| !grants.is_empty())
            })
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

    fn receipts_naming(&self, chain: &ChainId) -> Vec<EntryId> {
        Self::listed(self.receipts.get(chain))
    }
}

/// Which entries to judge again when the standing of one may have changed.
#[derive(Default)]
struct Dependents {
    /// The changes that name a statement.
    users: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The changes a principal's designated nodes made under another
    /// principal's root. They rest on the grants that principal holds.
    writers: BTreeMap<(Root, PrincipalId), BTreeSet<EntryId>>,
    /// The receipts and removals that name an entry as a head.
    naming: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The entries of a chain whose judgment read the receipts naming it.
    timed: BTreeMap<ChainId, BTreeSet<EntryId>>,
    /// The entries whose judgment read the clock, by the moment at which
    /// their answer can change.
    wakes: BTreeMap<u64, BTreeSet<EntryId>>,
}

pub struct Engine {
    facts: Facts,
    openings: BTreeMap<ChainId, (PublicKey, Root)>,
    judged: BTreeMap<EntryId, Judged>,
    now: WallTime,
    /// The entries that are not admitted, by a question they asked.
    waits: BTreeMap<Asked, BTreeSet<EntryId>>,
    waiting: BTreeMap<EntryId, Vec<Asked>>,
    dependents: Dependents,
    /// The entries held as a header alone whose admission another entry's
    /// admission read.
    leaned: BTreeSet<EntryId>,
    judgments: u64,
}

/// The shelf of each entry that an arrival or the clock put on a new one.
pub type Moves = Vec<(EntryId, Shelf)>;

/// The shelf each touched entry lay on before, `None` for a new one.
type Before = BTreeMap<EntryId, Option<Shelf>>;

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
            leaned: BTreeSet::new(),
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

    pub(crate) fn standing(&self, id: &EntryId) -> Option<&Standing> {
        self.judged.get(id).map(|judged| &judged.standing)
    }

    /// How many times an entry was tried for admission or judged, since the
    /// engine was made. Tests measure the cost of an arrival by it.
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

    /// Whether the founding of `root` is admitted.
    pub(crate) fn holds_founding(&self, root: &Root) -> bool {
        self.facts.roots.contains_key(root)
    }

    pub(crate) fn is_frozen(&self, key: &PublicKey) -> bool {
        self.facts.frozen.contains(key)
    }

    /// The admitted entry with the highest number in a chain with no fork.
    pub(crate) fn tip(&self, chain: &ChainId) -> Option<ChainHead> {
        let (_, at) = self.facts.lines.get(chain)?.iter().next_back()?;
        match (at.first(), at.len()) {
            (Some(id), 1) => self.facts.kept.get(id).map(Kept::head),
            _ => None,
        }
    }

    /// The chains under `root` that hold an admitted entry.
    pub(crate) fn chains_under(&self, root: &Root) -> Vec<ChainId> {
        self.facts
            .lines
            .keys()
            .filter(|chain| matches!(self.openings.get(chain), Some((_, under)) if under == root))
            .copied()
            .collect()
    }

    pub(crate) fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        self.facts.counted_head(signer, chain)
    }

    /// How `kept` would stand if it arrived now. Nothing changes.
    pub(crate) fn would(&self, kept: &Kept) -> Standing {
        match admit(&self.facts, kept) {
            Ok(()) => judge_admitted(&self.facts, kept, self.now).standing,
            Err(verdict) => Standing {
                verdict,
                provisional: false,
            },
        }
    }

    /// Takes one entry into the kept set, or its content when the node held
    /// its header alone.
    pub(crate) fn arrive(&mut self, kept: Kept) -> Moves {
        let id = kept.id;
        let was_admitted = self.facts.admitted.contains(&id);
        if was_admitted && (self.leaned.contains(&id) || admit(&self.facts, &kept).is_err()) {
            // NOTE(ts): the header was admitted alone. Its content is not,
            // or an entry was admitted by reading the header's admission.
            // Such an entry may be what the content needs, as when a write
            // under a lending is followed in its chain by what the only
            // acceptance rests on. Then each would admit the other, and
            // the standing function admits neither. Admission shrinks only
            // here, so the whole answer is made again from the set.
            self.facts.kept.insert(id, kept);
            return self.rebuild();
        }
        self.openings
            .entry(kept.chain)
            .or_insert((kept.key, kept.root));
        self.facts.kept.insert(id, kept);
        if was_admitted {
            let changed = self.facts.read(id);
            let queue = self.woken(&changed);
            self.settle(queue, vec![id])
        } else {
            let mut queue = self.woken(&[Asked::Entry(id)]);
            queue.push(id);
            self.settle(queue, Vec::new())
        }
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

    /// Makes the whole answer again from the kept set.
    fn rebuild(&mut self) -> Moves {
        let before: Before = self
            .judged
            .iter()
            .map(|(id, judged)| (*id, Some(judged.standing.shelf())))
            .collect();
        let kept = std::mem::take(&mut self.facts.kept);
        let judgments = self.judgments;
        *self = Self::new(self.now);
        self.judgments = judgments;
        for kept in kept.into_values() {
            self.arrive(kept);
        }
        self.moves(before)
    }

    fn moves(&self, before: Before) -> Moves {
        before
            .into_iter()
            .filter_map(|(id, before)| {
                let now = self.judged.get(&id)?.standing.shelf();
                (before != Some(now)).then_some((id, now))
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

    /// Tries `queue` for admission until nothing more is admitted, then
    /// judges again what the newly admitted entries, and `fresh`, can
    /// change. `fresh` are admitted entries whose content is new.
    fn settle(&mut self, mut queue: Vec<EntryId>, mut fresh: Vec<EntryId>) -> Moves {
        let mut before = Before::new();
        while let Some(id) = queue.pop() {
            if self.facts.admitted.contains(&id) {
                continue;
            }
            let Some(kept) = self.facts.kept.get(&id) else {
                continue;
            };
            self.judgments = self.judgments.saturating_add(1);
            let (outcome, asked) = self.facts.try_admit(kept);
            self.stop_waiting(&id);
            match outcome {
                Ok(()) => {
                    self.lean(&asked);
                    let changed = self.facts.add(id);
                    queue.extend(self.woken(&changed));
                    fresh.push(id);
                }
                Err(verdict) => {
                    for asked in &asked {
                        self.waits.entry(*asked).or_default().insert(id);
                    }
                    self.waiting.insert(id, asked);
                    self.set(id, Judged::of(verdict), &mut before);
                }
            }
        }
        let mut dirty = BTreeSet::new();
        for id in &fresh {
            self.register(id);
        }
        for id in &fresh {
            self.mark_fresh(id, &mut dirty);
        }
        for id in dirty {
            self.rejudge(id, &mut before);
        }
        self.moves(before)
    }

    /// Notes each header held alone that an admission read as admitted.
    fn lean(&mut self, asked: &[Asked]) {
        for asked in asked {
            let on = match asked {
                Asked::Entry(id) => Some(id),
                Asked::Founding(root) => self.facts.roots.get(root),
                _ => None,
            };
            if let Some(on) = on.filter(|on| self.facts.admitted.contains(on))
                && self.facts.kept.get(on).is_some_and(|kept| !kept.is_full())
            {
                self.leaned.insert(*on);
            }
        }
    }

    fn stop_waiting(&mut self, id: &EntryId) {
        for asked in self.waiting.remove(id).into_iter().flatten() {
            if let Some(waiting) = self.waits.get_mut(&asked) {
                waiting.remove(id);
                if waiting.is_empty() {
                    self.waits.remove(&asked);
                }
            }
        }
    }

    /// Lists a newly admitted entry under what its standing rests on, and
    /// under the heads it names.
    fn register(&mut self, id: &EntryId) {
        let Some(kept) = self.facts.kept.get(id) else {
            return;
        };
        match &kept.body {
            Body::Read(Content::Change(change)) => match &change.by {
                ActsBy::Statement(named) => {
                    self.dependents.users.entry(*named).or_default().insert(*id);
                }
                ActsBy::Designation(_) => {
                    let theirs = owner(&self.facts, &kept.root)
                        .is_ok_and(|owner| owner.id == change.made_for);
                    if !theirs {
                        self.dependents
                            .writers
                            .entry((kept.root, change.made_for))
                            .or_default()
                            .insert(*id);
                    }
                }
            },
            Body::Read(Content::Receipt(receipt)) => {
                for head in receipt.heads() {
                    self.dependents
                        .naming
                        .entry(head.entry)
                        .or_default()
                        .insert(*id);
                }
            }
            Body::Read(Content::Statement(statement)) => {
                if let Statement::Removal(removal) = &**statement {
                    for head in removal.last() {
                        self.dependents
                            .naming
                            .entry(head.entry)
                            .or_default()
                            .insert(*id);
                    }
                }
            }
            _ => {}
        }
    }

    /// Marks what a newly admitted entry, or new content, can change.
    fn mark_fresh(&self, id: &EntryId, dirty: &mut BTreeSet<EntryId>) {
        self.mark(*id, dirty);
        let Some(kept) = self.facts.kept.get(id) else {
            return;
        };
        // NOTE(ts): an entry that shares its number forks the chain, or
        // adds a branch to a fork. Every entry from that number up may now
        // need cover, and a receipt among them stops counting toward any.
        if self.facts.has_twin(kept)
            && let Some(line) = self.facts.lines.get(&kept.chain)
        {
            for other in line.range(kept.number..).flat_map(|(_, at)| at) {
                self.mark(*other, dirty);
            }
        }
        // NOTE(ts): a receipt or a removal that named this entry before it
        // was admitted reaches it only now.
        for naming in self.dependents.naming.get(id).into_iter().flatten() {
            for dependent in self.resting_on(naming) {
                self.mark(dependent, dirty);
            }
        }
    }

    /// Marks an entry and everything whose standing rests on it, and on
    /// that in turn.
    fn mark(&self, id: EntryId, dirty: &mut BTreeSet<EntryId>) {
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if dirty.insert(id) {
                stack.extend(self.resting_on(&id));
            }
        }
    }

    /// The entries whose force reads whether `id` is in force, or what it
    /// says.
    fn resting_on(&self, id: &EntryId) -> Vec<EntryId> {
        let Some(kept) = self.facts.kept.get(id) else {
            return Vec::new();
        };
        match &kept.body {
            Body::Read(Content::Receipt(receipt)) => {
                let mut resting = Vec::new();
                for head in receipt.heads() {
                    // The entries past the fork of a chain it names, which
                    // it may cover, and those whose time it may settle.
                    if let (Some(fork), Some(line)) = (
                        self.facts.forks.get(&head.chain),
                        self.facts.lines.get(&head.chain),
                    ) {
                        resting.extend(line.range(*fork..).flat_map(|(_, at)| at).copied());
                    }
                    resting.extend(Facts::listed(self.dependents.timed.get(&head.chain)));
                }
                resting
            }
            Body::Read(Content::Statement(statement)) => {
                self.resting_on_statement(id, statement, &kept.root)
            }
            _ => Vec::new(),
        }
    }

    fn resting_on_statement(
        &self,
        id: &EntryId,
        statement: &Statement,
        root: &Root,
    ) -> Vec<EntryId> {
        let users = |id: &EntryId| Facts::listed(self.dependents.users.get(id));
        match statement {
            Statement::Grant(Grant {
                holder: Holder::Principal(holder),
                ..
            }) => Facts::listed(self.dependents.writers.get(&(*root, *holder))),
            Statement::Grant(_) | Statement::ActsFor(_) | Statement::Lending(_) => users(id),
            Statement::LendingAccepted(accepted) => users(&accepted.lending),
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                match self.facts.kept.get(&removed).and_then(Kept::statement) {
                    Some(Statement::Removal(_)) | None => Vec::new(),
                    Some(statement) => self.resting_on_statement(&removed, statement, root),
                }
            }
            Statement::NodeKey(_) => Vec::new(),
        }
    }

    fn rejudge(&mut self, id: EntryId, before: &mut Before) {
        let Some(kept) = self.facts.kept.get(&id) else {
            return;
        };
        self.judgments = self.judgments.saturating_add(1);
        let judged = judge(&self.facts, kept, self.now);
        self.set(id, judged, before);
    }

    /// Stores a judgment, and lists the entry under what the judgment read.
    fn set(&mut self, id: EntryId, judged: Judged, before: &mut Before) {
        let Some(chain) = self.facts.kept.get(&id).map(|kept| kept.chain) else {
            return;
        };
        let old = self.judged.get(&id);
        before
            .entry(id)
            .or_insert_with(|| old.map(|old| old.standing.shelf()));
        if let Some(old) = old {
            for wake in &old.reads.wakes {
                if let Some(waking) = self.dependents.wakes.get_mut(wake) {
                    waking.remove(&id);
                    if waking.is_empty() {
                        self.dependents.wakes.remove(wake);
                    }
                }
            }
        }
        for wake in &judged.reads.wakes {
            self.dependents.wakes.entry(*wake).or_default().insert(id);
        }
        // NOTE(ts): an entry is never taken off this list. Listing one
        // that no longer reads receipts costs a judgment that changes
        // nothing.
        if judged.reads.receipts {
            self.dependents.timed.entry(chain).or_default().insert(id);
        }
        self.judged.insert(id, judged);
    }
}
