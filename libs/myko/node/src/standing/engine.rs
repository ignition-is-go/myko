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
    Access, Act, ActsBy, Beside, ChainHead, ChainId, Content, DecisionId, EntryId, Grant, Holder,
    NodeId, NodeList, PrincipalId, PublicKey, RecordId, RecordVersion, Removed, Root, Sequence,
    Statement, Subject, TypeName, WallTime,
};
use myko_journal::Shelf;

use super::{
    Admission, Awaiting, Body, Dating, DecisionPlace, Footing, Judged, Kept, Lapse, Owner, Reads,
    Rests, Said, Standing, Verdict, View, admit, answer, footing, is_judged, is_removed, judge,
    judge_force,
    lines::{Lines, Shows},
    link, obstacle, owner, principal, rests_on, speaks_for, uncut, under, words_end,
};
use crate::{
    node::TwoLists,
    verdict::{ChainStop, Fork, StoppedBy},
};

/// A question linking and permission ask whose answer can change. An entry
/// that is not permitted is tried again when the answer to one it asked
/// changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Asked {
    /// Whether an entry is kept, linked and permitted.
    Entry(EntryId),
    Founding(Root),
    /// Which node lists of a principal are known.
    Lists(PrincipalId),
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

/// The number of each receipt, with the head that it names.
type Words = Vec<(Sequence, ChainHead)>;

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
    /// The changes of a list that are held, by name, each with an entry that
    /// carries it.
    lists: BTreeMap<DecisionId, EntryId>,
    /// The decisions that entries show, and the line of lists.
    placed: Lines,
    /// The entries that carry each decision.
    carrying: BTreeMap<DecisionId, BTreeSet<EntryId>>,
    /// The entries that carry the removal of a key.
    removing: BTreeMap<PublicKey, BTreeSet<EntryId>>,
    /// The things of each principal.
    things: BTreeMap<PrincipalId, BTreeSet<Root>>,
    /// The things whose founding has no effect, or none yet.
    unsound: BTreeMap<Root, Footing>,
    /// What an arrival did to the lines, until it is judged.
    turned: Turned,
    /// The roots where a principal owns the thing or holds a grant, so that
    /// each node on its lists is named.
    granting: BTreeMap<PrincipalId, BTreeSet<Root>>,
    /// The roots where a principal lent a node and the owner accepted, so that
    /// each voter on its lists is named.
    lending: BTreeMap<PrincipalId, BTreeSet<Root>>,
    /// The grants a principal holds under a root.
    grants: BTreeMap<(Root, PrincipalId), BTreeSet<EntryId>>,
    acceptances: BTreeMap<EntryId, BTreeSet<EntryId>>,
    removals: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The receipts that name a head for a chain, by the head's number.
    receipts: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The receipts in a signer's chain that name a further head for a chain
    /// than every earlier one for the same list: the number of the receipt, and
    /// the head. Both numbers rise along each. The key is the signer's chain
    /// and the chain it speaks of, and then the list.
    words: BTreeMap<(ChainId, ChainId), BTreeMap<DecisionId, Words>>,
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
    /// An entry for each part of a change of a list, by root and by decision.
    beside: BTreeMap<(Root, DecisionId), EntryId>,
    /// The entries that carry each decided version of each strict record,
    /// the lowest number first.
    decided: BTreeMap<RecordId, BTreeMap<RecordVersion, BTreeSet<(Sequence, EntryId)>>>,
    /// The questions asked since tracing began, while it is on.
    asked: RefCell<Vec<Asked>>,
    tracing: Cell<bool>,
}

/// What an arrival did to the lines of lists.
#[derive(Default)]
struct Turned {
    /// The decisions whose place changed.
    decisions: BTreeSet<DecisionId>,
    /// The principals whose list ended, or that have another one.
    lists: BTreeSet<PrincipalId>,
    /// The things whose founding may have an effect now, or none any more.
    things: BTreeSet<Root>,
}

impl Facts {
    /// Takes note of the decision that the entry `id` carries under `root`.
    fn show(&mut self, id: EntryId, root: Root, owner: PrincipalId) {
        let Some(kept) = self.kept.get(&id) else {
            return;
        };
        let (Some(decision), Some(backing)) = (kept.decision(owner), kept.backing()) else {
            return;
        };
        let (last_in_root, changes_the_list) = match &kept.body {
            Body::Read(Content::Decided(decided)) => (
                decided.leaf.last_in_root,
                matches!(decided.leaf.act, Act::List(_) | Act::Beside(_)),
            ),
            Body::Read(Content::Change(change)) => match change.authority.decision() {
                Some(strict) => (strict.last_in_root, false),
                None => return,
            },
            _ => return,
        };
        let list = backing.proof.list;
        let had = self.placed.next(&list);
        let moved = self.placed.take(&Shows {
            decision,
            owner,
            list,
            below: backing.below,
            root,
            last_in_root,
            changes_the_list,
        });
        self.turned.decisions.extend(moved);
        if had.is_none() && self.placed.next(&list).is_some() {
            self.turned.lists.insert(owner);
        }
        if self.unsound.contains_key(&root) {
            self.turned.things.insert(root);
        }
        self.carrying.entry(decision).or_default().insert(id);
    }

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
    fn say(&mut self, signer: ChainId, list: DecisionId, number: Sequence, head: ChainHead) {
        let words = self.words.entry((signer, head.chain)).or_default();
        let words = words.entry(list).or_default();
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

    /// Those of `words` whose receipts have a number below `end`.
    fn counted(words: &[(Sequence, ChainHead)], end: Option<Sequence>) -> &[(Sequence, ChainHead)] {
        let below = end.map_or(words.len(), |end| {
            words.partition_point(|(signed, _)| *signed < end)
        });
        words.get(..below).unwrap_or_default()
    }

    /// The furthest head of `chain` that `signer` named for any list in a
    /// receipt that counts, with the number of that receipt. Of two that go as
    /// far it is the earlier one.
    fn furthest(&self, signer: &ChainId, chain: &ChainId) -> Option<(Sequence, ChainHead)> {
        let end = self
            .tops
            .get(signer)
            .and_then(|top| self.kept.get(&top.entry))
            .and_then(|kept| words_end(self, &kept.key, &kept.root));
        self.words
            .get(&(*signer, *chain))
            .into_iter()
            .flat_map(BTreeMap::values)
            .filter_map(|words| Self::counted(words, end).last())
            .max_by_key(|(signed, head)| (head.number, Reverse(*signed)))
            .copied()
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
        let Ok(principal) = principal(self, id) else {
            return;
        };
        let keys: Vec<PublicKey> = principal
            .members()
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
        if kept.backing().is_some()
            && let Ok(owner) = owner(self, &root).map(|owner| owner.id)
        {
            self.show(id, root, owner);
        }
        let Some(Body::Read(content)) = self.kept.get(&id).map(|kept| &kept.body) else {
            return changed;
        };
        match content {
            Content::FoundPrincipal(_) => {
                if let Some(Root::Principal(principal)) = founds {
                    self.granting.entry(principal).or_default().insert(root);
                    self.know_list(principal, &mut changed);
                }
            }
            Content::FoundThing(founding) => {
                let owner = founding.owner;
                self.granting.entry(owner).or_default().insert(root);
                self.things.entry(owner).or_default().insert(root);
                self.turned.things.insert(root);
                self.name_list(root, &owner, false, &mut changed);
            }
            Content::Decided(decided) => {
                let decision = kept_decision(self.kept.get(&id), decided.owner);
                match (&decided.leaf.act, decision) {
                    (Act::List(_), Some(name)) => {
                        let owner = decided.owner;
                        let before = decided.backing.proof.list;
                        self.lists.entry(name).or_insert(id);
                        if self.placed.next(&before) == Some(name) {
                            self.turned.lists.insert(owner);
                            self.know_list(owner, &mut changed);
                        }
                    }
                    (Act::Removal(removal), _) => {
                        self.removing.entry(removal.key).or_default().insert(id);
                    }
                    (Act::Beside(_), Some(name)) => {
                        self.beside.entry((root, name)).or_insert(id);
                    }
                    _ => {}
                }
            }
            Content::Receipt(receipt) => {
                for head in receipt.heads() {
                    self.receipts
                        .entry(head.chain)
                        .or_default()
                        .insert((head.number, id));
                }
                let list = receipt.list;
                let (heads, removals) = (receipt.heads().to_vec(), receipt.removals().to_vec());
                for head in heads {
                    self.say(chain, list, number, head);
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
                        .entry(decision.version)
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
            Content::FinishedTransactions(_) => {}
        }
        changed
    }

    /// Names the nodes of a principal wherever it is named, once one more of
    /// its lists is known.
    fn know_list(&mut self, id: PrincipalId, changed: &mut Vec<Asked>) {
        changed.push(Asked::Lists(id));
        for root in Self::listed(self.granting.get(&id)) {
            self.name_list(root, &id, false, changed);
        }
        for root in Self::listed(self.lending.get(&id)) {
            self.name_list(root, &id, true, changed);
        }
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
                    self.lending.entry(lender).or_default().insert(root);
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

    fn listed_keys<K: Copy, V>(map: &BTreeMap<K, V>) -> Vec<K> {
        map.keys().copied().collect()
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

    fn lists(&self, owner: &PrincipalId) -> Vec<(DecisionId, &NodeList)> {
        self.ask(Asked::Lists(*owner));
        let founding = self
            .roots
            .get(&Root::Principal(*owner))
            .and_then(|id| self.kept.get(id))
            .and_then(|kept| match &kept.body {
                Body::Read(Content::FoundPrincipal(founding)) => {
                    Some((DecisionId::founding(owner), &founding.nodes))
                }
                _ => None,
            });
        // NOTE(ts): the line ends where the content of the next list is not
        // held.
        let mut at = DecisionId::founding(owner);
        let later = std::iter::from_fn(|| {
            at = self.placed.next(&at)?;
            Some((at, self.kept.get(self.lists.get(&at)?)?.list()?))
        });
        match founding {
            Some(first) => std::iter::once(first).chain(later).collect(),
            None => Vec::new(),
        }
    }

    fn next_list(&self, list: &DecisionId) -> Option<DecisionId> {
        self.placed.next(list)
    }

    fn lies(&self, decision: &DecisionId) -> DecisionPlace {
        self.placed.place(decision)
    }

    fn is_known_under(&self, list: &DecisionId, root: &Root) -> bool {
        self.placed.is_known_under(list, root)
    }

    fn beside(&self, root: &Root, decision: &DecisionId) -> Option<&Beside> {
        let kept = self.kept.get(self.beside.get(&(*root, *decision))?)?;
        match &kept.body {
            Body::Read(Content::Decided(decided)) => match &decided.leaf.act {
                Act::Beside(beside) => Some(beside),
                _ => None,
            },
            _ => None,
        }
    }

    fn key_removals(&self, key: &PublicKey) -> Vec<EntryId> {
        Self::listed(self.removing.get(key))
    }

    fn footing(&self, root: &Root) -> Footing {
        self.unsound.get(root).copied().unwrap_or(Footing::Sound)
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

    fn words(&self, said: &Said, end: Option<Sequence>) -> Vec<ChainHead> {
        let words = self
            .words
            .get(&(said.signer, said.chain))
            .and_then(|lists| lists.get(&said.list))
            .map_or(&[][..], |words| Self::counted(words, end));
        let first = words.partition_point(|(_, head)| head.number < said.from);
        let last = words.partition_point(|(_, head)| head.number < said.to);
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
        self.decided
            .get(record)?
            .iter()
            .rev()
            .find(|(_, carriers)| {
                carriers
                    .iter()
                    .filter_map(|(_, id)| self.kept.get(id))
                    .any(|kept| super::place_of(self, kept) == DecisionPlace::InForce)
            })
            .map(|(version, _)| *version)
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

fn kept_decision(kept: Option<&Kept>, owner: PrincipalId) -> Option<DecisionId> {
    kept?.decision(owner)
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
        Self::holding(now, BTreeMap::new())
    }

    /// An engine that holds to these changes as what follows each list.
    pub(crate) fn holding(now: WallTime, next: BTreeMap<DecisionId, DecisionId>) -> Self {
        let mut engine = Self::empty(now);
        engine.facts.placed = Lines::holding(next);
        engine
    }

    fn empty(now: WallTime) -> Self {
        Self {
            facts: Facts::default(),
            openings: BTreeMap::new(),
            judged: BTreeMap::new(),
            now,
            waits: BTreeMap::new(),
            waiting: BTreeMap::new(),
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

    /// The newest list of `principal` that this node holds, and its name.
    pub(crate) fn newest_list(&self, id: &PrincipalId) -> Option<(DecisionId, &NodeList)> {
        self.facts.lists(id).pop()
    }

    /// The change of the list that this node holds to follow `list`.
    pub(crate) fn next_list(&self, list: &DecisionId) -> Option<DecisionId> {
        self.facts.placed.next(list)
    }

    /// Holds to `next`, a finished decision of `owner`, as the change that
    /// follows `list`, unless this node holds to another one already.
    pub(crate) fn follow_list(
        &mut self,
        owner: PrincipalId,
        list: DecisionId,
        next: DecisionId,
    ) -> Moves {
        if self.facts.placed.next(&list) == Some(next) {
            return Moves::new();
        }
        let moved = self.facts.placed.choose(owner, list, next);
        self.facts.turned.decisions.extend(moved);
        self.facts.turned.lists.insert(owner);
        // NOTE(ts): an entry may have brought it before, as the other one.
        let mut changed = Vec::new();
        if self.facts.lists.contains_key(&next) {
            self.facts.know_list(owner, &mut changed);
        }
        let queue = self.woken(&changed);
        self.settle(queue)
    }

    /// Each list that two changes follow, with the one that this node holds to
    /// and the other.
    pub(crate) fn other_lists(&self) -> Vec<TwoLists> {
        self.facts.placed.others().collect()
    }

    /// Notes a second change of `list`, which this node does not follow.
    pub(crate) fn know_another(&mut self, owner: PrincipalId, list: DecisionId, other: DecisionId) {
        self.facts.placed.know_another(owner, list, other);
    }

    /// Whether `decision` is below the change that ended `list`. `None` while
    /// this node cannot tell.
    pub(crate) fn is_below_the_end(
        &self,
        list: &DecisionId,
        decision: &DecisionId,
    ) -> Option<bool> {
        self.facts.placed.is_below_the_end(list, decision)
    }

    /// The lowest decision known to be below the change that ended `list`,
    /// with everything between held.
    pub(crate) fn lowest_below_the_end(&self, list: &DecisionId) -> Option<DecisionId> {
        self.facts.placed.lowest(list)
    }

    /// Which change follows each list, for those that no journal has yet.
    pub(crate) fn unstored_lists(&mut self) -> Vec<(DecisionId, DecisionId)> {
        self.facts.placed.take_unstored()
    }

    /// Which change follows each list.
    pub(crate) const fn list_choices(&self) -> &BTreeMap<DecisionId, DecisionId> {
        self.facts.placed.choices()
    }

    /// The things of `owner` whose founder `nodes` does not name, and that this
    /// node takes for founded.
    pub(crate) fn founded_by_others(&self, owner: &PrincipalId, nodes: &NodeList) -> Vec<Root> {
        self.facts
            .things
            .get(owner)
            .into_iter()
            .flatten()
            .filter(|root| !self.facts.unsound.contains_key(root))
            .filter(|root| {
                self.facts.founding(root).is_some_and(|founding| {
                    nodes
                        .members()
                        .iter()
                        .all(|member| member.key != founding.key)
                })
            })
            .copied()
            .collect()
    }

    /// The list that the founding of `principal` names.
    pub(crate) fn founding_list(&self, principal: &PrincipalId) -> Option<&NodeList> {
        self.facts
            .lists(principal)
            .into_iter()
            .next()
            .map(|(_, nodes)| nodes)
    }

    /// The roots of `owner` under which this node holds a chain of `key`.
    pub(crate) fn roots_of_the_owner(&self, owner: &PrincipalId, key: &PublicKey) -> Vec<Root> {
        self.roots_of(key)
            .into_iter()
            .filter(|root| self.owner(root).is_ok_and(|of| of.id == *owner))
            .collect()
    }

    /// The roots under which this node holds a chain of `key`.
    pub(crate) fn roots_of(&self, key: &PublicKey) -> Vec<Root> {
        self.openings
            .values()
            .filter(|(of, _)| of == key)
            .map(|(_, root)| *root)
            .collect()
    }

    /// Whether a decision that this node holds removes the key of `chain`.
    pub(crate) fn is_removed(&self, chain: &ChainId) -> bool {
        self.opening(chain)
            .is_some_and(|(key, root)| is_removed(&self.facts, &key, &root))
    }

    /// Whether the entry `ancestor` is `head` or one that it links back to.
    /// `None` when this node has not linked the entry that `head` names.
    pub(crate) fn leads_to(&self, head: &ChainHead, ancestor: &ChainHead) -> Option<bool> {
        if head.chain != ancestor.chain || head.number < ancestor.number {
            return Some(false);
        }
        let mut at = *head;
        while at.number > ancestor.number {
            let kept = self.linked_at(&at)?;
            at = self.facts.kept.get(&kept.before?)?.head();
        }
        Some(at.entry == ancestor.entry)
    }

    /// The entry that `head` names, when this node has linked it.
    pub(crate) fn linked_at(&self, head: &ChainHead) -> Option<&Kept> {
        self.facts
            .kept
            .get(&head.entry)
            .filter(|kept| self.facts.linked.contains(&kept.id) && kept.head() == *head)
    }

    /// The last receipt in `chain`, and every head that its receipts name and
    /// that no other of them goes on from, as far as this node can tell.
    pub(crate) fn receipts_of(&self, own: &ChainId) -> (Option<EntryId>, Vec<ChainHead>) {
        let mut newest = None;
        let mut heads: BTreeMap<ChainId, BTreeSet<ChainHead>> = BTreeMap::new();
        for id in self
            .facts
            .lines
            .get(own)
            .into_iter()
            .flat_map(BTreeMap::values)
            .flatten()
            .filter(|id| self.facts.permitted.contains(id))
        {
            let Some(receipt) = self.facts.kept.get(id).and_then(Kept::receipt) else {
                continue;
            };
            newest = Some(*id);
            for head in receipt.heads() {
                self.go_on_to(heads.entry(head.chain).or_default(), *head);
            }
        }
        (newest, heads.into_values().flatten().collect())
    }

    /// Adds `head` to the heads of one chain, in the place of those that it
    /// goes on from. A head that one of them goes on from adds nothing.
    pub(crate) fn go_on_to(&self, heads: &mut BTreeSet<ChainHead>, head: ChainHead) {
        if heads
            .iter()
            .any(|other| self.leads_to(other, &head) == Some(true))
        {
            return;
        }
        heads.retain(|other| self.leads_to(&head, other) != Some(true));
        heads.insert(head);
    }

    pub(crate) fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        self.facts.fork_point(chain)
    }

    /// The entry that carries `version` of `record` first in its chain.
    pub(crate) fn carrier(&self, record: &RecordId, version: RecordVersion) -> Option<EntryId> {
        let (_, id) = self.facts.decided.get(record)?.get(&version)?.first()?;
        Some(*id)
    }

    /// Whether an entry under `root` carries what `decision` says beside its
    /// changes of records: the list, the part of a list, or a removal.
    pub(crate) fn carries(&self, root: &Root, decision: &DecisionId, act: &Act) -> bool {
        match act {
            Act::Removal(removal) => self
                .facts
                .carrying
                .get(decision)
                .into_iter()
                .flatten()
                .filter_map(|id| self.facts.kept.get(id))
                .any(|kept| {
                    kept.root == *root && kept.key_removal().is_some_and(|it| it.key == removal.key)
                }),
            Act::Beside(_) => self.facts.beside.contains_key(&(*root, *decision)),
            _ => self.facts.lists.contains_key(decision),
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

    /// The furthest head of `chain` that `signer` named in a receipt that
    /// counts.
    pub(crate) fn furthest_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        self.facts.furthest(signer, chain).map(|(_, head)| head)
    }

    /// The head of `chain` that the next receipt in the chain `own` names: the
    /// last entry before a fork and before the first entry whose right this
    /// node cannot judge. A receipt says that its signer knew of no removal but
    /// those it names. Of an entry that the signer cannot judge it does not
    /// know whose removals to name, so it covers none.
    ///
    /// A signer names one entry at one number, so for a forked chain it repeats
    /// what it named before when that goes further.
    ///
    /// `bound` are the heads that changes of the list name in the chain. They
    /// bind the signer as its own do, so it names only what lies on one line
    /// with each of them, and nothing where it lacks one of them.
    ///
    /// No receipt for a removed key follows its removal.
    pub(crate) fn head_to_name(
        &mut self,
        own: &ChainId,
        chain: &ChainId,
        bound: &[ChainHead],
    ) -> Option<ChainHead> {
        if self.is_removed(chain) {
            return None;
        }
        let judged = self.judged_head(chain);
        let mut heads: Vec<ChainHead> = if self.fork_point(chain).is_none() {
            judged.into_iter().collect()
        } else {
            judged
                .into_iter()
                .chain(self.furthest_head(own, chain))
                .collect()
        };
        heads.sort_unstable_by_key(|head| Reverse(head.number));
        heads.into_iter().find(|head| {
            bound.iter().all(|bound| {
                self.leads_to(head, bound) == Some(true) || self.leads_to(bound, head) == Some(true)
            })
        })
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
        let (number, head) = self.facts.furthest(own, chain)?;
        let signed = self.facts.lines.get(own)?.get(&number)?.first()?;
        Some((head, self.facts.kept.get(signed)?.receipt()?.time))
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
            .filter_map(|id| principal(&self.facts, id).ok())
            .flat_map(|principal| {
                principal
                    .voters()
                    .map(|member| member.key)
                    .collect::<Vec<_>>()
            })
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
                        decision: std::cell::OnceCell::new(),
                        proven: std::cell::OnceCell::new(),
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
    pub(crate) fn arrive(&mut self, kept: Kept) -> Moves {
        let id = kept.id;
        self.openings
            .entry(kept.chain)
            .or_insert((kept.key, kept.root));
        self.facts.uncover(&id);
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
        self.mark_turned(&mut dirty);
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
        if let Content::Decided(decided) = content
            && let Act::Beside(beside) = &decided.leaf.act
        {
            for receipt in beside.receipts() {
                let naming = self.dependents.naming.entry(receipt).or_default();
                naming.insert(*id);
            }
            return;
        }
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
            Content::Decided(decided) => match &decided.leaf.act {
                Act::Removal(removal) => removal.last(),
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

    /// Marks what a change of the lines can change.
    fn mark_turned(&mut self, dirty: &mut BTreeSet<EntryId>) {
        let turned = std::mem::take(&mut self.facts.turned);
        let mut things = turned.things;
        for decision in &turned.decisions {
            for id in Facts::listed(self.facts.carrying.get(decision)) {
                self.mark(id, dirty);
                self.mark_copies(&id, dirty);
                if let Some(kept) = self.facts.kept.get(&id) {
                    things.extend(self.resting_things(kept));
                    things.insert(kept.root);
                }
            }
        }
        for owner in &turned.lists {
            things.extend(self.facts.things.get(owner).into_iter().flatten());
            // NOTE(ts): receipts for a list that ended may cover less.
            for chain in Facts::listed_keys(&self.facts.forks) {
                let is_theirs = self
                    .opening(&chain)
                    .and_then(|(_, root)| self.owner(&root).ok())
                    .is_some_and(|of| of.id == *owner);
                if is_theirs {
                    for past in self.past_fork(&chain) {
                        self.mark(past, dirty);
                    }
                }
            }
        }
        for root in things {
            let was = self.facts.footing(&root);
            let now = footing(&self.facts, &root);
            if now == Footing::Sound {
                self.facts.unsound.remove(&root);
            } else {
                self.facts.unsound.insert(root, now);
            }
            if was != now {
                for id in self.all_under(&root) {
                    self.mark(id, dirty);
                }
            }
        }
    }

    /// The things that rest on whether the entry `kept` removes a key: those
    /// that the key founded.
    fn resting_things(&self, kept: &Kept) -> Vec<Root> {
        let Some(removal) = kept.key_removal() else {
            return Vec::new();
        };
        self.roots_of(&removal.key)
            .into_iter()
            .filter(|root| matches!(root, Root::Thing(_)))
            .collect()
    }

    fn all_under(&self, root: &Root) -> Vec<EntryId> {
        self.openings
            .iter()
            .filter(|(_, (_, under))| under == root)
            .flat_map(|(chain, _)| self.whole_chain(chain))
            .collect()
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
        if let Some(kept) = self.facts.kept.get(id) {
            let things = self.resting_things(kept);
            self.facts.turned.things.extend(things);
        }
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
            .flat_map(|versions| versions.range(..=decision.version).rev().take(2))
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

    fn whole_chain(&self, chain: &ChainId) -> Vec<EntryId> {
        self.facts
            .lines
            .get(chain)
            .into_iter()
            .flat_map(BTreeMap::values)
            .flatten()
            .copied()
            .collect()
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
            Some(Body::Read(Content::Decided(decided))) => match &decided.leaf.act {
                // NOTE(ts): it removes the key under every root of its owner.
                Act::Removal(removal) => self
                    .roots_of(&removal.key)
                    .iter()
                    .flat_map(|root| self.whole_chain(&ChainId::of(&removal.key, root)))
                    .collect(),
                Act::Beside(_) => self
                    .facts
                    .forks
                    .keys()
                    .filter(|chain| {
                        self.opening(chain)
                            .is_some_and(|(_, root)| root == decided.leaf.root)
                    })
                    .flat_map(|chain| self.past_fork(chain))
                    .collect(),
                _ => Vec::new(),
            },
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
        self.judged.insert(id, judged);
    }
}
