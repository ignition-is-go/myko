//! How each entry of a set stands, worked out as plainly as the rules read.
//!
//! It shares no code with the node: neither its rules, nor its indexes, nor
//! its own slow reference. It takes the whole set each time and asks every
//! question of every entry. A test compares the two at the end of each
//! history.
//!
//! It answers less than the node does. It gives no reason, only which of
//! eight things an entry is.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Access, Act, ActsBy, CONTROL, ChainHead, ChainId, Change, Content, Control, Decided,
    DecisionId, Delivery, Durable, EntityRef, EntryId, Following, FoundPrincipal, Holder,
    KeyRemoval, Member, Motion, NodeId, NodeList, Opened, Place, PrincipalId, PublicKey, Receipt,
    Removal, Removed, Root, RuleSet, Sequence, Statement, Subject, TypeName, WallTime,
};
use myko_node::{Standing, Verdict};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Plain {
    /// It has no place in its chain yet, or nothing names its signer.
    Waiting,
    /// It has its place, and its signer may not say what it says, or this
    /// node cannot tell.
    Refused,
    /// It has its place, and the node does not hold what it says.
    Header,
    /// It is permitted, or a header, and does not stand.
    Held,
    /// It does not stand, and what an entry held as a header says could be
    /// what it needs.
    Unproven,
    ForNow,
    /// It stands and a voter's receipt covers it. An entry held as a header
    /// may still say that it was withdrawn.
    Covered,
    Final,
}

impl Plain {
    /// The node's own answer, without its reasons.
    #[must_use]
    pub const fn of(standing: &Standing) -> Self {
        match &standing.verdict {
            _ if !standing.in_chain => Self::Waiting,
            Verdict::Accepted if standing.provisional => Self::ForNow,
            Verdict::Accepted if standing.lacks.is_some() => Self::Covered,
            Verdict::Withheld => Self::Header,
            _ if standing.lacks.is_some() => Self::Unproven,
            Verdict::Accepted => Self::Final,
            Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_) => Self::Held,
            _ => Self::Refused,
        }
    }

    #[must_use]
    pub const fn is_shown(self) -> bool {
        matches!(self, Self::ForNow | Self::Covered | Self::Final)
    }
}

/// One entry of the set.
struct One {
    id: EntryId,
    chain: ChainId,
    key: PublicKey,
    root: Root,
    number: u64,
    before: Option<EntryId>,
    founds: Option<Root>,
    current_rules: bool,
    /// `None` when the node cannot tell what the entry says.
    says: Option<Content>,
    is_header: bool,
    malformed: bool,
}

/// What an entry shows of a decision.
#[derive(Clone, Copy)]
struct Shown {
    decision: DecisionId,
    owner: PrincipalId,
    /// The list that voted for it.
    list: DecisionId,
    below: DecisionId,
    root: Root,
    /// The decision before it under that root.
    before: DecisionId,
    changes_the_list: bool,
}

/// Where a decision lies on the line of lists that the node holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lies {
    /// Its list was in force there.
    Counts,
    /// Its list ended, and the node cannot tell whether before it or after.
    Unknown,
    Out,
}

/// What the founding of a thing comes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Founded {
    Yes,
    Unknown,
    Cut,
}

struct Set {
    /// The change that ended each list. Of two it is the one that the node held
    /// first, and that no set tells.
    next: BTreeMap<DecisionId, DecisionId>,
    shown: BTreeMap<EntryId, Shown>,
    now: WallTime,
    all: BTreeMap<EntryId, One>,
    linked: BTreeSet<EntryId>,
    in_chain: BTreeSet<EntryId>,
    permitted: BTreeSet<EntryId>,
}

/// How each entry of `kept` stands by a clock that reads `now`. An entry of
/// a chain whose first entry is not in the set is left out.
#[must_use]
pub fn plain<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
) -> BTreeMap<EntryId, Plain> {
    plain_on(kept, &BTreeMap::new(), now)
}

/// As [`plain`], on a node that held the changes `next` first.
#[must_use]
pub fn plain_on<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    next: &BTreeMap<DecisionId, DecisionId>,
    now: WallTime,
) -> BTreeMap<EntryId, Plain> {
    let set = Set::of(kept, next, now);
    set.all
        .values()
        .map(|one| (one.id, set.stands(one)))
        .collect()
}

/// What the next receipt of a signer says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Said {
    /// The last entry it covers of each chain.
    pub heads: BTreeSet<ChainHead>,
    pub removals: BTreeSet<EntryId>,
    /// The chains under the root whose key is named, though it covers nothing
    /// of them or not all. Each with the first entry that it leaves out.
    pub left_out: BTreeMap<ChainId, BTreeSet<EntryId>>,
    /// The furthest head of each of those chains that the receipts of the
    /// signer in the set name, and the date of the first that did. It can be
    /// further than the next receipt says, when the signer went back to an
    /// older disk and was handed its own later receipts.
    pub reached: BTreeMap<ChainId, (ChainHead, WallTime)>,
}

/// What the next receipt of `signer` under `root` says when it holds `kept`.
#[must_use]
pub fn next_receipt<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    signer: PublicKey,
    root: Root,
) -> Said {
    // No clock is read.
    Set::of(kept, &BTreeMap::new(), WallTime(0)).next_receipt(signer, root)
}

/// What a set says of whether a signer may say what it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Right {
    Yes,
    /// Whatever arrives, and whatever later list is made.
    Never,
    /// An entry that is lacking decides, or a rule that is not built.
    Unknown,
}

/// Where an entry lies against the decided removals of its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    No,
    /// An entry that is not linked here decides.
    Unknown,
    /// Whether the removal counts, or what it leaves here, is not known.
    Waits,
    Yes,
}

/// One decision that removes a key.
struct KeyRemoved<'a> {
    lies: Lies,
    /// What it says of the root that is asked for.
    here: Option<&'a KeyRemoval>,
}

impl Set {
    fn of<'a>(
        kept: impl IntoIterator<Item = &'a Durable>,
        next: &BTreeMap<DecisionId, DecisionId>,
        now: WallTime,
    ) -> Self {
        let kept: Vec<&Durable> = kept.into_iter().collect();
        let openings: BTreeMap<ChainId, (PublicKey, Root)> = kept
            .iter()
            .filter_map(|entry| Some((entry.header().chain(), entry.header().opening()?)))
            .collect();
        let all = kept
            .iter()
            .filter_map(|entry| {
                let header = entry.header();
                let (key, root) = *openings.get(&header.chain())?;
                let (says, malformed) = match entry.delivery() {
                    Delivery::Withheld(_) => (None, false),
                    Delivery::Full(whole) => match whole.open() {
                        Ok(Opened::Content(content)) => (Some(content), false),
                        Ok(_) => (None, false),
                        Err(_) => (None, true),
                    },
                };
                let one = One {
                    id: header.id(),
                    chain: header.chain(),
                    key,
                    root,
                    number: header.number()?.get(),
                    before: match &header.fields().place {
                        Place::Next(link) => Some(link.previous()),
                        _ => None,
                    },
                    founds: header.founds(),
                    current_rules: header.fields().rules == RuleSet::CURRENT,
                    says,
                    is_header: matches!(entry.delivery(), Delivery::Withheld(_)),
                    malformed,
                };
                Some((one.id, one))
            })
            .collect();
        let mut set = Self {
            next: next.clone(),
            shown: BTreeMap::new(),
            now,
            all,
            linked: BTreeSet::new(),
            in_chain: BTreeSet::new(),
            permitted: BTreeSet::new(),
        };
        set.settle();
        set
    }

    // What a signer says.

    fn next_receipt(&self, signer: PublicKey, root: Root) -> Said {
        let mut said = Said::default();
        let Some(owner) = self.owner(root) else {
            return said;
        };
        let own = ChainId::of(&signer, &root);
        let chains: BTreeSet<ChainId> = self
            .all
            .values()
            .filter(|one| one.root == root && self.in_chain.contains(&one.id) && self.names(one))
            .filter(|one| self.key_removals(one.key, root).is_empty())
            .map(|one| one.chain)
            .collect();
        for chain in chains {
            let (mut number, mut last) = (1, None);
            loop {
                let here: Vec<&One> = self
                    .all
                    .values()
                    .filter(|one| one.chain == chain && one.number == number)
                    .filter(|one| self.linked.contains(&one.id))
                    .collect();
                match here[..] {
                    [] => break,
                    [one] if self.right(one) != Right::Unknown => last = Some(one),
                    _ => {
                        let first = here.iter().map(|one| one.id).collect();
                        said.left_out.insert(chain, first);
                        break;
                    }
                }
                number = number.saturating_add(1);
            }
            let judged = last.and_then(|one| {
                Some(ChainHead {
                    chain,
                    number: Sequence::new(one.number)?,
                    entry: one.id,
                })
            });
            // Of a chain that forked it says again what it said before, when
            // that is more.
            let before = self
                .receipts(root)
                .filter(|(signed, _)| signed.chain == own && self.speaks(signed))
                .filter_map(|(_, receipt)| Self::head_of(receipt, chain).copied())
                .filter(|_| self.is_split_at(chain, u64::MAX));
            said.heads
                .extend(judged.into_iter().chain(before).max_by_key(|it| it.number));
        }
        for chain in said.left_out.keys() {
            let furthest = self
                .receipts(root)
                .filter(|(signed, _)| signed.chain == own && self.speaks(signed))
                .filter_map(|(signed, receipt)| {
                    Some((signed.number, Self::head_of(receipt, *chain)?, receipt.time))
                })
                .max_by_key(|(signed, head, _)| (head.number, std::cmp::Reverse(*signed)));
            if let Some((_, head, time)) = furthest {
                said.reached.insert(*chain, (*head, time));
            }
        }
        // Whoever may withdraw what a change it holds rests on.
        let mut speakers = BTreeSet::from([owner]);
        for (one, content) in self.said() {
            if let Content::Change(change) = content
                && one.root == root
                && let ActsBy::Statement(on) | ActsBy::Grant { grant: on, .. } = change.by
                && let Some(Statement::Lending(lending)) = self.statement(root, on)
            {
                speakers.insert(lending.lender);
            }
        }
        let named: BTreeSet<EntryId> = self
            .receipts(root)
            .filter(|(signed, _)| signed.chain == own)
            .flat_map(|(_, receipt)| receipt.removals().iter().copied())
            .collect();
        said.removals = self
            .all
            .values()
            .filter(|one| one.root == root && !named.contains(&one.id))
            .filter(|one| match &one.says {
                Some(Content::Statement(statement)) => matches!(**statement, Statement::Removal(_)),
                Some(_) => false,
                None => !one.malformed,
            })
            .filter(|one| speakers.iter().any(|who| self.votes(*who, one.key)))
            .map(|one| one.id)
            .collect();
        said
    }

    /// Whether the signer may say what the entry says, for all that is held.
    fn right(&self, one: &One) -> Right {
        if self.may_say(one) {
            return Right::Yes;
        }
        let Some(says) = &one.says else {
            return if one.malformed {
                Right::Never
            } else {
                Right::Unknown
            };
        };
        if matches!(says, Content::Change(change)
            if !change.is_at_one_level() || Control::of(change).is_err())
        {
            return Right::Never;
        }
        // A founding names no list, so a later one may name its signer.
        if matches!(says, Content::FoundThing(_)) {
            return Right::Unknown;
        }
        let Some(owner) = self.owner(one.root) else {
            return Right::Unknown;
        };
        match says {
            Content::Receipt(receipt)
                if receipt.owner != owner || self.list(owner, receipt.list).is_some() =>
            {
                Right::Never
            }
            Content::Decided(decided) => {
                let is_misplaced = decided.owner != owner
                    || decided.leaf.root != one.root
                    || matches!(decided.leaf.act, Act::List(_))
                        && one.root != Root::Principal(owner);
                let can_tell = !matches!(decided.leaf.act, Act::Unknown(_))
                    && self.list(owner, decided.backing.under).is_some();
                if is_misplaced || can_tell {
                    Right::Never
                } else {
                    Right::Unknown
                }
            }
            // Who signs a statement is asked of every list, so a later one may
            // still allow it.
            Content::Statement(statement) => match &**statement {
                Statement::ActsFor(acts) if acts.principal != owner => Right::Never,
                Statement::Lending(lending) if lending.borrower != owner => Right::Never,
                Statement::LendingAccepted(accepted) if self.votes(owner, one.key) => {
                    self.never_a_statement(one, accepted.lending)
                }
                Statement::Removal(removal) => {
                    let Removed::Statement(removed) = removal.removes;
                    match self.statement(one.root, removed) {
                        Some(Statement::Removal(_)) => Right::Never,
                        Some(_) => Right::Unknown,
                        None => self.never_a_statement(one, removed),
                    }
                }
                _ => Right::Unknown,
            },
            Content::Change(change) => self.right_to_change(one, change, owner),
            _ => Right::Unknown,
        }
    }

    /// The right of an entry that may not say what it says and that names the
    /// entry `on`: unknown while `on` may still turn out to be a statement in
    /// force here.
    fn never_a_statement(&self, one: &One, on: EntryId) -> Right {
        let Some(named) = self.all.get(&on) else {
            return Right::Unknown;
        };
        if named.root != one.root || self.permitted.contains(&on) {
            return Right::Never;
        }
        match self.right(named) {
            Right::Never => Right::Never,
            Right::Yes | Right::Unknown => Right::Unknown,
        }
    }

    fn right_to_change(&self, one: &One, change: &Change, owner: PrincipalId) -> Right {
        let its_first_key = NodeId::of_first_key(&one.key) == change.writer;
        let listed = |principal| self.lists_key(principal, one.key, |it| it.node == change.writer);
        if self.may_change(one, change, owner) {
            // The votes are lacking, or are of a list that is not held.
            let can_tell = change
                .authority
                .decision()
                .is_none_or(|strict| self.list(owner, strict.backing.under).is_some());
            return if can_tell {
                Right::Never
            } else {
                Right::Unknown
            };
        }
        match change.by {
            ActsBy::Designation(_) if change.made_for != owner => Right::Never,
            ActsBy::Designation(list) if self.list(owner, list).is_none() => Right::Unknown,
            ActsBy::Designation(_) => Right::Never,
            ActsBy::Grant { grant, list } => {
                if self.list(change.made_for, list).is_none() {
                    Right::Unknown
                } else if self.on_list(change.made_for, list, one.key, change.writer) {
                    self.never_a_statement(one, grant)
                } else {
                    Right::Never
                }
            }
            ActsBy::Statement(on) => {
                if !its_first_key && !listed(owner) || self.lacks_an_acceptance(one, owner) {
                    Right::Unknown
                } else {
                    self.never_a_statement(one, on)
                }
            }
        }
    }

    /// Links, places and permits until nothing more changes.
    fn settle(&mut self) {
        loop {
            let linked = self.which(Self::links);
            let permitted = self.which(|set, one| set.linked.contains(&one.id) && set.may_say(one));
            let in_chain = self.which(|set, one| {
                set.linked.contains(&one.id) && (set.names(one) || set.permitted.contains(&one.id))
            });
            let permitted: BTreeSet<EntryId> = permitted
                .into_iter()
                .filter(|id| {
                    self.all
                        .get(id)
                        .is_some_and(|one| self.names(one) || self.names_itself(one))
                })
                .collect();
            if (&linked, &in_chain, &permitted) == (&self.linked, &self.in_chain, &self.permitted) {
                return;
            }
            (self.linked, self.in_chain, self.permitted) = (linked, in_chain, permitted);
            self.show();
        }
    }

    /// Notes what the permitted entries show of decisions, and what ended each
    /// list.
    fn show(&mut self) {
        let new: Vec<(EntryId, Shown)> = self
            .said()
            .filter(|(one, _)| !self.shown.contains_key(&one.id))
            .filter_map(|(one, content)| {
                let owner = self.owner(one.root)?;
                let (leaf, backing) = match content {
                    Content::Decided(decided) => (decided.leaf.clone(), &decided.backing),
                    Content::Change(change) => {
                        let strict = change.authority.decision()?;
                        (strict.leaf(one.root, Motion::of(change)), &strict.backing)
                    }
                    _ => return None,
                };
                let shown = Shown {
                    decision: backing.decision(owner, &leaf),
                    owner,
                    list: backing.under,
                    below: backing.below,
                    root: one.root,
                    before: leaf.last_in_root,
                    changes_the_list: matches!(leaf.act, Act::List(_) | Act::Beside(_)),
                };
                Some((one.id, shown))
            })
            .collect();
        for (id, shown) in new {
            if shown.changes_the_list {
                self.next.entry(shown.list).or_insert(shown.decision);
            }
            self.shown.insert(id, shown);
        }
    }

    fn which(&self, holds: impl Fn(&Self, &One) -> bool) -> BTreeSet<EntryId> {
        self.all
            .values()
            .filter(|one| holds(self, one))
            .map(|one| one.id)
            .collect()
    }

    // Shape.

    fn links(&self, one: &One) -> bool {
        one.current_rules
            && one.before.map_or(one.number == 1, |before| {
                self.linked.contains(&before)
                    && self.all.get(&before).is_some_and(|it| {
                        it.chain == one.chain && it.number.checked_add(1) == Some(one.number)
                    })
            })
    }

    /// Whether two linked entries of the chain share this entry's number or
    /// a lower one.
    fn past_a_fork(&self, one: &One) -> bool {
        self.is_split_at(one.chain, one.number)
    }

    fn is_split_at(&self, chain: ChainId, number: u64) -> bool {
        let line: Vec<&One> = self
            .linked
            .iter()
            .filter_map(|id| self.all.get(id))
            .filter(|it| it.chain == chain && it.number <= number)
            .collect();
        line.iter()
            .any(|a| line.iter().any(|b| a.id != b.id && a.number == b.number))
    }

    /// Whether `head` names `one` or a later entry that links back to it.
    /// `None` when the node has not linked the entry it names.
    fn reaches(&self, head: &ChainHead, one: &One) -> Option<bool> {
        if head.chain != one.chain || head.number.get() < one.number {
            return Some(false);
        }
        if head.number.get() == one.number {
            return Some(head.entry == one.id);
        }
        let mut at = self
            .all
            .get(&head.entry)
            .filter(|tip| self.linked.contains(&tip.id))?;
        if at.chain != head.chain || at.number != head.number.get() {
            return Some(false);
        }
        while let Some(before) = at.before.and_then(|before| self.all.get(&before)) {
            if before.id == one.id {
                return Some(true);
            }
            at = before;
        }
        Some(false)
    }

    // Permission.

    fn said(&self) -> impl Iterator<Item = (&One, &Content)> {
        self.permitted
            .iter()
            .filter_map(|id| self.all.get(id))
            .filter_map(|one| Some((one, one.says.as_ref()?)))
    }

    /// The permitted statements under `root`.
    fn stated(&self, root: Root) -> impl Iterator<Item = (&One, &Statement)> {
        self.said().filter_map(move |(one, content)| match content {
            Content::Statement(statement) if one.root == root => Some((one, &**statement)),
            _ => None,
        })
    }

    fn statement(&self, root: Root, id: EntryId) -> Option<&Statement> {
        self.stated(root)
            .find(|(one, _)| one.id == id)
            .map(|(_, statement)| statement)
    }

    fn principal(&self, id: PrincipalId) -> Option<&FoundPrincipal> {
        self.said().find_map(|(one, content)| match content {
            Content::FoundPrincipal(founding) if one.founds == Some(Root::Principal(id)) => {
                Some(founding)
            }
            _ => None,
        })
    }

    fn owner(&self, root: Root) -> Option<PrincipalId> {
        match root {
            Root::Principal(id) => self.principal(id).map(|_| id),
            Root::Thing(_) => self.said().find_map(|(one, content)| match content {
                Content::FoundThing(founding) if one.founds == Some(root) => Some(founding.owner),
                _ => None,
            }),
        }
    }

    /// The lists of `principal` in the order of the line that the node holds,
    /// as far as it holds what each says.
    fn line(&self, principal: PrincipalId) -> Vec<(DecisionId, &NodeList)> {
        let Some(founding) = self.principal(principal) else {
            return Vec::new();
        };
        let mut line = vec![(DecisionId::founding(&principal), &founding.nodes)];
        while let Some((last, _)) = line.last()
            && let Some(next) = self.next.get(last)
            && let Some(nodes) = self.said().find_map(|(one, content)| match content {
                Content::Decided(decided)
                    if self
                        .shown
                        .get(&one.id)
                        .is_some_and(|it| it.decision == *next) =>
                {
                    match &decided.leaf.act {
                        Act::List(change) => Some(&change.nodes),
                        _ => None,
                    }
                }
                _ => None,
            })
        {
            line.push((*next, nodes));
        }
        line
    }

    fn lists(&self, principal: PrincipalId) -> BTreeMap<DecisionId, &NodeList> {
        self.line(principal).into_iter().collect()
    }

    /// Where a decision lies. From the change that ended its list the node goes
    /// down, through all decisions that it holds and through those of a root.
    fn lies(&self, decision: DecisionId) -> Lies {
        let of = |asked: DecisionId| {
            self.shown
                .values()
                .filter(move |shown| shown.decision == asked)
        };
        let Some(first) = of(decision).next() else {
            return Lies::Counts;
        };
        let Some(end) = self.next.get(&first.list).copied() else {
            return Lies::Counts;
        };
        let mut found = BTreeSet::from([end]);
        let mut to_do = vec![end];
        while let Some(at) = to_do.pop() {
            for shown in of(at).filter(|shown| shown.list == first.list) {
                for down in [shown.below, shown.before] {
                    if down != first.list && found.insert(down) {
                        to_do.push(down);
                    }
                }
            }
        }
        if found.contains(&decision) {
            return Lies::Counts;
        }
        let bottom = DecisionId::founding(&first.owner);
        // The one below `at` in all, or the one before it under a root. When
        // `at` is of another list or names two, nothing tells.
        let one_down = |at: DecisionId, root: Option<Root>| {
            let named: BTreeSet<DecisionId> = of(at)
                .filter(|shown| shown.list == first.list)
                .filter(|shown| root.is_none_or(|it| it == shown.root))
                .map(|shown| root.map_or(shown.below, |_| shown.before))
                .collect();
            named.first().copied().filter(|_| named.len() == 1)
        };
        let shows_all = |root: Option<Root>| {
            std::iter::successors(Some(end), |at| one_down(*at, root))
                .any(|at| at == first.list || at == bottom)
        };
        if shows_all(None) || of(decision).any(|shown| shows_all(Some(shown.root))) {
            Lies::Out
        } else {
            Lies::Unknown
        }
    }

    /// Whether the thing at `root` was founded by a node that the owner's list
    /// named then.
    fn founded(&self, root: Root) -> Founded {
        let founding = self.said().find_map(|(one, content)| match content {
            Content::FoundThing(thing) if one.founds == Some(root) => Some((one, thing.owner)),
            _ => None,
        });
        let Some((founding, owner)) = founding else {
            return Founded::Yes;
        };
        match self.cut(founding) {
            Cut::Yes => return Founded::Cut,
            Cut::Waits => return Founded::Unknown,
            Cut::No | Cut::Unknown => {}
        }
        let line = self.line(owner);
        let names = |nodes: &NodeList| nodes.members().iter().any(|it| it.key == founding.key);
        let Some(last) = line.iter().rposition(|(_, nodes)| names(nodes)) else {
            return Founded::Yes;
        };
        let was_there = || {
            line.iter().take(last.saturating_add(1)).any(|(list, _)| {
                self.shown.values().any(|shown| {
                    shown.list == *list
                        && shown.root == root
                        && self.lies(shown.decision) == Lies::Counts
                })
            })
        };
        if line.len() == last.saturating_add(1) || was_there() {
            Founded::Yes
        } else {
            Founded::Unknown
        }
    }

    fn list(&self, principal: PrincipalId, name: DecisionId) -> Option<&NodeList> {
        self.lists(principal).get(&name).copied()
    }

    /// Whether this list names `key` as the key of `node`.
    fn on_list(&self, of: PrincipalId, name: DecisionId, key: PublicKey, node: NodeId) -> bool {
        self.list(of, name).is_some_and(|nodes| {
            nodes
                .members()
                .iter()
                .any(|member| member.key == key && member.node == node)
        })
    }

    /// Whether any list of `principal` names `key` as such a member.
    fn lists_key(&self, of: PrincipalId, key: PublicKey, which: impl Fn(&Member) -> bool) -> bool {
        self.lists(of)
            .values()
            .flat_map(|nodes| nodes.members())
            .any(|member| member.key == key && which(member))
    }

    fn votes(&self, principal: PrincipalId, key: PublicKey) -> bool {
        self.lists_key(principal, key, |member| member.roles.votes())
    }

    /// Whether a voter of the list that the receipt names signed it.
    fn is_a_voters(&self, signed: &One, receipt: &Receipt) -> bool {
        self.list(receipt.owner, receipt.list).is_some_and(|nodes| {
            nodes
                .members()
                .iter()
                .any(|member| member.key == signed.key && member.roles.votes())
        })
    }

    /// Whether something permitted under the entry's root names its signer.
    fn names(&self, one: &One) -> bool {
        let node = NodeId::of_first_key(&one.key);
        self.owner(one.root)
            .is_some_and(|owner| self.lists_key(owner, one.key, |_| true))
            || self.stated(one.root).any(|(_, statement)| match statement {
                Statement::ActsFor(acts) => acts.node == node,
                Statement::Grant(grant) => match grant.holder {
                    Holder::Node(holder) => holder == node,
                    Holder::Principal(holder) => self.lists_key(holder, one.key, |_| true),
                },
                Statement::LendingAccepted(accepted) => {
                    match self.statement(one.root, accepted.lending) {
                        Some(Statement::Lending(lending)) => {
                            lending.node == node || self.votes(lending.lender, one.key)
                        }
                        _ => false,
                    }
                }
                _ => false,
            })
    }

    /// Whether a permitted entry names its own signer: a founding, or what a
    /// lender says of its lending.
    fn names_itself(&self, one: &One) -> bool {
        match &one.says {
            Some(Content::FoundPrincipal(_) | Content::FoundThing(_)) => true,
            Some(Content::Decided(decided)) => matches!(decided.leaf.act, Act::List(_)),
            Some(Content::Statement(statement)) => match &**statement {
                Statement::Lending(_) => true,
                Statement::Removal(removal) => {
                    let Removed::Statement(removed) = removal.removes;
                    matches!(
                        self.statement(one.root, removed),
                        Some(Statement::Lending(_))
                    )
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn may_say(&self, one: &One) -> bool {
        let Some(says) = &one.says else {
            return false;
        };
        match says {
            Content::FoundPrincipal(_) => return true,
            Content::FoundThing(founding) => {
                return self.lists_key(founding.owner, one.key, |_| true);
            }
            _ => {}
        }
        let Some(owner) = self.owner(one.root) else {
            return false;
        };
        match says {
            Content::Receipt(receipt) => {
                receipt.owner == owner
                    && self.on_list(owner, receipt.list, one.key, receipt.signer)
                    && self
                        .list(owner, receipt.list)
                        .and_then(|nodes| nodes.member(&receipt.signer))
                        .is_some_and(|member| member.roles.signs_receipts())
            }
            Content::Decided(decided) => self.may_carry(one, decided, owner),
            Content::Statement(statement) => self.may_state(one, statement, owner),
            Content::FinishedTransactions(finished) => {
                self.lists_key(owner, one.key, |member| member.node == finished.writer)
            }
            Content::Change(change) => {
                change.is_at_one_level()
                    && Control::of(change).is_ok()
                    && self.may_change(one, change, owner)
                    && self.is_decided(one, change, owner)
            }
            _ => false,
        }
    }

    fn may_state(&self, one: &One, statement: &Statement, owner: PrincipalId) -> bool {
        match statement {
            Statement::NodeKey(stated) => {
                stated.key == one.key && stated.node == NodeId::of_first_key(&one.key)
            }
            Statement::ActsFor(acts) => acts.principal == owner && self.votes(owner, one.key),
            Statement::Grant(_) => self.votes(owner, one.key),
            Statement::Lending(lending) => {
                lending.borrower == owner
                    && self.votes(lending.lender, one.key)
                    && self
                        .lists(lending.lender)
                        .values()
                        .any(|nodes| nodes.member(&lending.node).is_some())
            }
            Statement::LendingAccepted(accepted) => {
                self.votes(owner, one.key)
                    && matches!(
                        self.statement(one.root, accepted.lending),
                        Some(Statement::Lending(_))
                    )
            }
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                match self.statement(one.root, removed) {
                    None | Some(Statement::Removal(_) | Statement::NodeKey(_)) => false,
                    Some(Statement::Lending(lending)) => self.votes(lending.lender, one.key),
                    Some(_) => self.votes(owner, one.key),
                }
            }
        }
    }

    /// Whether the votes of a majority stand behind what a decision says of
    /// this root, whoever signed the entry.
    fn may_carry(&self, one: &One, decided: &Decided, owner: PrincipalId) -> bool {
        let is_in_place = match &decided.leaf.act {
            Act::Unknown(_) => false,
            Act::List(_) => one.root == Root::Principal(owner),
            _ => true,
        };
        is_in_place
            && decided.owner == owner
            && decided.leaf.root == one.root
            && self
                .list(owner, decided.backing.under)
                .is_some_and(|nodes| decided.backing.verify(owner, &decided.leaf, nodes).is_ok())
    }

    fn may_change(&self, one: &One, change: &Change, owner: PrincipalId) -> bool {
        let listed = |principal| self.lists_key(principal, one.key, |it| it.node == change.writer);
        let on = |principal, list| self.on_list(principal, list, one.key, change.writer);
        match change.by {
            ActsBy::Designation(list) => change.made_for == owner && on(owner, list),
            ActsBy::Grant { grant, list } => {
                on(change.made_for, list)
                    && matches!(self.statement(one.root, grant), Some(Statement::Grant(grant))
                        if grant.holder == Holder::Principal(change.made_for)
                            && grant.allows(Access::Write, &change.ty, &change.subject))
            }
            ActsBy::Statement(id) => {
                (NodeId::of_first_key(&one.key) == change.writer || listed(owner))
                    && change.made_for == owner
                    && match self.statement(one.root, id) {
                        Some(Statement::ActsFor(acts)) => acts.node == change.writer,
                        Some(Statement::Grant(grant)) => {
                            grant.holder == Holder::Node(change.writer)
                                && grant.allows(Access::Write, &change.ty, &change.subject)
                        }
                        Some(Statement::Lending(lending)) => {
                            lending.node == change.writer
                                && !self.acceptances(one.root, id).is_empty()
                        }
                        _ => false,
                    }
            }
        }
    }

    /// Whether a strict change carries the votes of a majority of the
    /// owner's voters.
    fn is_decided(&self, one: &One, change: &Change, owner: PrincipalId) -> bool {
        let Some(decision) = change.authority.decision() else {
            return true;
        };
        let leaf = decision.leaf(one.root, Motion::of(change));
        self.list(owner, decision.backing.under)
            .is_some_and(|nodes| {
                decision.backing.verify(owner, &leaf, nodes).is_ok()
                    && says_who_reads(change, owner, one.root, nodes)
            })
    }

    /// Whether an entry says again what the voters decided and later replaced,
    /// after another entry said it first.
    fn is_old_news(&self, one: &One, says: &Content) -> bool {
        let Content::Change(change) = says else {
            return false;
        };
        let Some(decision) = change.authority.decision() else {
            return false;
        };
        let others: Vec<_> = self
            .said()
            .filter(|(other, _)| other.root == one.root && self.is_in_place(other))
            .filter_map(|(other, content)| match content {
                Content::Change(other_change) => match other_change.authority.decision() {
                    Some(decision) if same_record(change, other_change) => {
                        Some((other, other_change, decision.version))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        others
            .iter()
            .any(|(_, _, version)| *version > decision.version)
            && others.iter().any(|(other, other_change, version)| {
                *version == decision.version
                    && (other.number, other.id) < (one.number, one.id)
                    && other_change.ty == change.ty
                    && other_change.subject == change.subject
                    && other_change.edit == change.edit
            })
    }

    fn acceptances(&self, root: Root, id: EntryId) -> Vec<&One> {
        self.stated(root)
            .filter(|(_, statement)| {
                matches!(statement, Statement::LendingAccepted(accepted) if accepted.lending == id)
            })
            .map(|(one, _)| one)
            .collect()
    }

    // Force.

    fn receipts(&self, root: Root) -> impl Iterator<Item = (&One, &Receipt)> {
        self.said().filter_map(move |(one, content)| match content {
            Content::Receipt(receipt) if one.root == root => Some((one, receipt)),
            _ => None,
        })
    }

    fn head_of(receipt: &Receipt, chain: ChainId) -> Option<&ChainHead> {
        receipt.heads().iter().find(|head| head.chain == chain)
    }

    /// Whether the decision that the entry shows, if it shows one, counts.
    fn is_in_place(&self, one: &One) -> bool {
        self.shown
            .get(&one.id)
            .is_none_or(|shown| self.lies(shown.decision) == Lies::Counts)
    }

    /// The decisions that remove `key` for the owner of `root`, but for those
    /// that do not count.
    fn key_removals(&self, key: PublicKey, root: Root) -> Vec<KeyRemoved<'_>> {
        let owner = self.owner(root);
        let mut found: BTreeMap<DecisionId, Option<&KeyRemoval>> = BTreeMap::new();
        for (one, content) in self.said() {
            if let Content::Decided(decided) = content
                && Some(decided.owner) == owner
                && let Act::Removal(removal) = &decided.leaf.act
                && removal.key == key
                && let Some(shown) = self.shown.get(&one.id)
            {
                let here = found.entry(shown.decision).or_default();
                if one.root == root {
                    *here = Some(removal);
                }
            }
        }
        found
            .into_iter()
            .map(|(decision, here)| KeyRemoved {
                lies: self.lies(decision),
                here,
            })
            .filter(|removed| removed.lies != Lies::Out)
            .collect()
    }

    /// Whether a decided removal of its key leaves the entry out. One leaves
    /// everything up to any of the last entries it names, and of several each
    /// has to leave it.
    fn cut(&self, one: &One) -> Cut {
        let each: Vec<Cut> = self
            .key_removals(one.key, one.root)
            .iter()
            .map(|removed| {
                let Some(removal) = removed.here else {
                    return Cut::Waits;
                };
                let leaves: Vec<_> = removal
                    .last()
                    .iter()
                    .map(|last| self.reaches(last, one))
                    .collect();
                if leaves.contains(&Some(true)) {
                    Cut::No
                } else if leaves.contains(&None) {
                    Cut::Unknown
                } else if removed.lies == Lies::Counts {
                    Cut::Yes
                } else {
                    Cut::Waits
                }
            })
            .collect();
        [Cut::Yes, Cut::Waits, Cut::Unknown]
            .into_iter()
            .find(|cut| each.contains(cut))
            .unwrap_or(Cut::No)
    }

    /// Whether a receipt counts toward a majority: it is below the fork of its
    /// chain, and each removal of its key names a linked entry that is as far.
    fn speaks(&self, signed: &One) -> bool {
        !self.past_a_fork(signed)
            && self
                .key_removals(signed.key, signed.root)
                .iter()
                .all(|removed| {
                    removed.here.is_some_and(|removal| {
                        removal.last().iter().any(|last| {
                            last.number.get() >= signed.number && self.linked.contains(&last.entry)
                        })
                    })
                })
    }

    /// Whether the receipt was signed before its list ended. A majority of the
    /// voters of the list stated their last receipts for the change that ended
    /// it, and what one of these signed after that is against its word. The
    /// others are too few to make a majority.
    fn is_before_the_end(&self, signed: &One, receipt: &Receipt) -> bool {
        let Some(end) = self.next.get(&receipt.list) else {
            return true;
        };
        let part = self.said().find_map(|(one, content)| match content {
            Content::Decided(decided)
                if one.root == signed.root
                    && self
                        .shown
                        .get(&one.id)
                        .is_some_and(|it| it.decision == *end) =>
            {
                match &decided.leaf.act {
                    Act::Beside(beside) => Some(beside),
                    _ => None,
                }
            }
            _ => None,
        });
        let Some(part) = part else {
            return false;
        };
        part.stated_by(&receipt.signer).is_none_or(|stated| {
            stated
                .receipt
                .filter(|last| self.linked.contains(last))
                .and_then(|last| self.all.get(&last))
                .is_some_and(|last| signed.number <= last.number)
        })
    }

    /// Left by every removal of its key, and below the fork of its chain or
    /// covered by a majority of the voters of one list, each of which speaks
    /// for the first branch it named there.
    fn counts(&self, one: &One) -> bool {
        matches!(self.cut(one), Cut::No | Cut::Unknown)
            && (!self.past_a_fork(one)
                || self
                    .speaking_for(one)
                    .iter()
                    .any(|(speaking, voters)| speaking > &(voters / 2)))
    }

    /// Whether what a receipt says of the time counts. The word of a signer
    /// with no vote counts past a fork as soon as one voter spoke for it.
    fn dates(&self, signed: &One, receipt: &Receipt) -> bool {
        self.counts(signed)
            || !self.is_a_voters(signed, receipt)
                && self
                    .speaking_for(signed)
                    .iter()
                    .any(|(speaking, _)| *speaking > 0)
    }

    /// For each list of the owner, how many of its voters speak for the branch
    /// of the entry, past the fork of its chain, and name it or a later one
    /// there, and how many voters the list has.
    fn speaking_for(&self, one: &One) -> Vec<(usize, usize)> {
        let Some(owner) = self.owner(one.root) else {
            return Vec::new();
        };
        let line: Vec<EntryId> = self.back_from(one).iter().map(|before| before.id).collect();
        self.lists(owner)
            .iter()
            .map(|(list, nodes)| {
                let voters = nodes.members().iter().filter(|member| member.roles.votes());
                let speaking = voters
                    .filter(|voter| self.speaks_for(one, voter.key, *list, &line))
                    .count();
                (speaking, nodes.voters())
            })
            .collect()
    }

    fn speaks_for(&self, one: &One, voter: PublicKey, list: DecisionId, line: &[EntryId]) -> bool {
        let mut named: Vec<(u64, &ChainHead)> = self
            .receipts(one.root)
            .filter(|(signed, receipt)| {
                signed.key == voter
                    && receipt.list == list
                    && self.speaks(signed)
                    && self.is_before_the_end(signed, receipt)
            })
            .filter_map(|(signed, receipt)| {
                Some((signed.number, Self::head_of(receipt, one.chain)?))
            })
            .collect();
        named.sort_by_key(|(number, _)| *number);
        let mut furthest = 0;
        for (_, head) in named {
            let number = head.number.get();
            if number <= furthest {
                continue;
            }
            furthest = number;
            if number >= one.number {
                return self.reaches(head, one) == Some(true);
            }
            // What it named before lies past the fork, on another branch than
            // this entry.
            if self.is_split_at(one.chain, number) && !line.contains(&head.entry) {
                return false;
            }
        }
        false
    }

    /// The receipts that cover the entry, with the entry each is, whether or
    /// not they count.
    fn covering(&self, one: &One) -> Vec<(&One, &Receipt)> {
        self.receipts(one.root)
            .filter(|(signed, _)| self.cut(signed) != Cut::Yes)
            .filter(|(_, receipt)| {
                Self::head_of(receipt, one.chain)
                    .is_some_and(|head| self.reaches(head, one) == Some(true))
            })
            .collect()
    }

    /// Whether the node holds an entry in the chain of one of these members,
    /// under this root, that it cannot read.
    fn hides(&self, root: Root, principal: PrincipalId, which: fn(&Member) -> bool) -> bool {
        self.all.values().any(|other| {
            other.says.is_none()
                && !other.malformed
                && other.root == root
                && self.in_chain.contains(&other.id)
                && self.lists_key(principal, other.key, which)
        })
    }

    fn stands(&self, one: &One) -> Plain {
        if !self.in_chain.contains(&one.id) {
            return Plain::Waiting;
        }
        let Some(owner) = self.owner(one.root) else {
            return Plain::Waiting;
        };
        let votes = |member: &Member| member.roles.votes();
        let signs = |member: &Member| member.roles.signs_receipts();
        let voters_hide = self.hides(one.root, owner, votes);
        let down = |hidden: bool| {
            if hidden { Plain::Unproven } else { Plain::Held }
        };
        if one.malformed || one.says.is_some() && !self.permitted.contains(&one.id) {
            return if voters_hide && self.lacks_an_acceptance(one, owner) {
                Plain::Unproven
            } else {
                Plain::Refused
            };
        }
        if !self.is_in_place(one) {
            return Plain::Refused;
        }
        match self.founded(one.root) {
            _ if matches!(&one.says, Some(Content::Decided(_))) => {}
            Founded::Yes => {}
            Founded::Unknown => return Plain::Refused,
            Founded::Cut => return Plain::Held,
        }
        let forked = self.past_a_fork(one);
        let cut = match &one.says {
            Some(Content::Decided(_)) => Cut::No,
            _ => self.cut(one),
        };
        if cut == Cut::Waits && !matches!(&one.says, Some(says) if self.is_old_news(one, says)) {
            return Plain::Refused;
        }
        let Some(says) = &one.says else {
            if one.is_header && cut == Cut::Yes {
                return Plain::Held;
            }
            return match (one.is_header, self.counts(one)) {
                (false, _) => Plain::Refused,
                (true, true) => Plain::Header,
                (true, false) => down(voters_hide),
            };
        };
        if self.is_old_news(one, says) {
            return Plain::Refused;
        }
        // No arrival gives back what the removal of its key took.
        if cut == Cut::Yes {
            return Plain::Held;
        }
        if !self.counts(one) {
            return down(voters_hide);
        }
        let mut unread = forked && (voters_hide || self.a_header_waits(one.root, owner));
        let mut for_now = cut == Cut::Unknown;
        if let Content::Change(change) = says
            && let ActsBy::Statement(under) | ActsBy::Grant { grant: under, .. } = change.by
        {
            unread |= voters_hide || self.a_removal_waits(one, under, owner);
            let signers_hide = self.hides(one.root, owner, signs);
            let lending = match self.statement(one.root, under) {
                Some(Statement::Lending(lending)) => Some(lending),
                _ => None,
            };
            let halves = lending.map_or_else(Vec::new, |_| self.acceptances(one.root, under));
            let removed: Vec<_> = std::iter::once(under)
                .chain(halves.iter().map(|half| half.id))
                .collect();
            let (cuts, waits) = self.cut_by_a_removal(one, &removed, voters_hide);
            for_now |= waits;
            if !cuts.is_empty() {
                return down(cuts.iter().all(|undone| *undone));
            }
            if !self.all.get(&under).is_some_and(|under| self.counts(under)) {
                return down(voters_hide);
            }
            // Without an acceptance that counts no date helps, so that is asked
            // before the time.
            if let Some(lending) = lending {
                if !halves.iter().any(|half| self.counts(half)) {
                    return down(voters_hide);
                }
                unread |= self.hides(one.root, lending.lender, votes);
            }
            match self.in_time(one, under) {
                Some(true) => {}
                Some(false) => return down(signers_hide),
                None => for_now = true,
            }
        }
        let a_voter_covers = || {
            self.covering(one)
                .iter()
                .any(|(signed, receipt)| self.is_a_voters(signed, receipt) && self.counts(signed))
        };
        match (for_now, unread) {
            (false, false) => Plain::Final,
            (false, true) if a_voter_covers() => Plain::Covered,
            _ => Plain::ForNow,
        }
    }

    /// Which removals of these statements cut the entry, each with whether a
    /// receipt could still show that it was finished before. And whether it is
    /// not known yet of one that names its chain.
    fn cut_by_a_removal(
        &self,
        one: &One,
        removed: &[EntryId],
        voters_hide: bool,
    ) -> (Vec<bool>, bool) {
        let (mut cuts, mut waits) = (Vec::new(), false);
        for removed in removed {
            for (signed, removal) in self.removals(one.root, *removed) {
                let named = removal.last().iter().find(|head| head.chain == one.chain);
                match named.map(|head| self.reaches(head, one)) {
                    None if self.was_finished(one, signed) => {}
                    None => cuts.push(voters_hide),
                    Some(Some(true)) => {}
                    Some(Some(false)) => cuts.push(false),
                    Some(None) => waits = true,
                }
            }
        }
        (cuts, waits)
    }

    /// Whether the entry is a write under a lending that is refused for want
    /// of the borrower's half and for nothing before it.
    fn lacks_an_acceptance(&self, one: &One, owner: PrincipalId) -> bool {
        let Some(Content::Change(change)) = &one.says else {
            return false;
        };
        let ActsBy::Statement(id) = change.by else {
            return false;
        };
        let its_key = NodeId::of_first_key(&one.key) == change.writer
            || self.lists_key(owner, one.key, |member| member.node == change.writer);
        change.is_at_one_level()
            && Control::of(change).is_ok()
            && its_key
            && change.made_for == owner
            && matches!(self.statement(one.root, id), Some(Statement::Lending(lending))
                if lending.node == change.writer)
            && self.acceptances(one.root, id).is_empty()
    }

    fn removals(&self, root: Root, statement: EntryId) -> Vec<(&One, &Removal)> {
        self.stated(root)
            .filter(|(one, _)| self.cut(one) != Cut::Yes)
            .filter_map(|(one, stated)| match stated {
                Statement::Removal(removal) if removal.removes == Removed::Statement(statement) => {
                    Some((one, removal))
                }
                _ => None,
            })
            .collect()
    }

    /// The entry and every one before it in its chain.
    fn back_from<'a>(&'a self, one: &'a One) -> Vec<&'a One> {
        let mut line = vec![one];
        let mut at = one;
        while let Some(before) = at.before.and_then(|before| self.all.get(&before)) {
            line.push(before);
            at = before;
        }
        line
    }

    /// Whether a voter's receipt covers the entry, and neither that receipt
    /// nor one before it names the removal.
    fn was_finished(&self, one: &One, removal: &One) -> bool {
        self.covering(one).iter().any(|(signed, receipt)| {
            self.is_a_voters(signed, receipt)
                && !self.back_from(signed).iter().any(|earlier| {
                    self.permitted.contains(&earlier.id)
                        && matches!(&earlier.says, Some(Content::Receipt(receipt))
                            if receipt.removals().contains(&removal.id))
                })
        })
    }

    /// Whether an entry of a voter that the node cannot read waits for one that
    /// it does not hold.
    fn a_header_waits(&self, root: Root, owner: PrincipalId) -> bool {
        self.all.values().any(|other| {
            other.says.is_none()
                && !other.malformed
                && other.root == root
                && self.votes(owner, other.key)
                && !self.linked.contains(&other.id)
                && self.may_yet_link(other)
        })
    }

    /// Whether the node holds a removal that would withdraw the statement
    /// `under`, or an acceptance of it, once entries arrive that it does not
    /// hold. What it cannot read may be one.
    fn a_removal_waits(&self, one: &One, under: EntryId, owner: PrincipalId) -> bool {
        let lender = match self.statement(one.root, under) {
            Some(Statement::Lending(lending)) => Some(lending.lender),
            _ => None,
        };
        self.all.values().any(|removal| {
            if removal.says.is_none() && !removal.malformed {
                return removal.root == one.root
                    && !self.linked.contains(&removal.id)
                    && self.may_yet_link(removal)
                    && (self.votes(owner, removal.key)
                        || lender.is_some_and(|lender| self.votes(lender, removal.key)));
            }
            let Some(Content::Statement(says)) = &removal.says else {
                return false;
            };
            let Statement::Removal(what) = &**says else {
                return false;
            };
            let Removed::Statement(removed) = what.removes;
            if removal.root != one.root
                || self.permitted.contains(&removal.id)
                || !self.may_yet_link(removal)
            {
                return false;
            }
            if removed == under {
                return self.votes(lender.unwrap_or(owner), removal.key)
                    && !self.linked.contains(&removal.id);
            }
            if lender.is_none() || !self.votes(owner, removal.key) {
                return false;
            }
            let Some(half) = self.all.get(&removed) else {
                return true;
            };
            let may_accept = match &half.says {
                Some(Content::Statement(says)) => matches!(&**says,
                    Statement::LendingAccepted(accepted) if accepted.lending == under),
                Some(_) => false,
                None => !half.malformed,
            };
            half.root == one.root
                && self.votes(owner, half.key)
                && may_accept
                && self.may_yet_link(half)
                && !(self.linked.contains(&removal.id) && self.linked.contains(&half.id))
        })
    }

    /// Whether the entry is linked, or some arrival could link it.
    fn may_yet_link(&self, one: &One) -> bool {
        self.linked.contains(&one.id)
            || !one.current_rules
            || one.before.is_some_and(|before| {
                self.all.get(&before).is_none_or(|it| {
                    it.chain == one.chain
                        && it.number.checked_add(1) == Some(one.number)
                        && self.may_yet_link(it)
                })
            })
    }

    /// Whether the entry was written in the time of `statement`. `None` when
    /// the clock alone says so.
    fn in_time(&self, one: &One, statement: EntryId) -> Option<bool> {
        let (start, end) = match self.statement(one.root, statement)? {
            Statement::ActsFor(acts) => (acts.not_before, acts.not_after),
            Statement::Grant(grant) => (grant.not_before, grant.not_after),
            Statement::Lending(lending) => (lending.not_before, lending.not_after),
            _ => (None, None),
        };
        if start.is_none() && end.is_none() {
            return Some(true);
        }
        let early = |time: WallTime| start.is_some_and(|start| time < start);
        let late = |time: WallTime| end.is_some_and(|end| time > end);
        let times: Vec<WallTime> = self
            .covering(one)
            .iter()
            .filter(|(signed, receipt)| self.dates(signed, receipt))
            .map(|(_, receipt)| receipt.time)
            .collect();
        if times.iter().any(|time| !early(*time) && !late(*time)) {
            Some(true)
        } else if times.iter().any(|time| late(*time)) || early(self.now) || late(self.now) {
            Some(false)
        } else {
            None
        }
    }
}

/// Whether two strict changes are of one record: the same subject, whatever
/// major each names a type at. The forms of a control type are types apart.
fn same_record(one: &Change, other: &Change) -> bool {
    let same_type = |one: &TypeName, other: &TypeName| {
        one.package == other.package
            && one.name == other.name
            && (&*one.package != CONTROL || one.major == other.major)
    };
    let same_end =
        |one: &EntityRef, other: &EntityRef| one.id == other.id && same_type(&one.ty, &other.ty);
    same_type(&one.ty, &other.ty)
        && match (&one.subject, &other.subject) {
            (Subject::Entity(one), Subject::Entity(other)) => one == other,
            (Subject::Edge { from, to }, Subject::Edge { from: f, to: t }) => {
                same_end(from, f) && same_end(to, t)
            }
            _ => false,
        }
}

/// Whether more than half of the voters signed, for the version of `root`'s
/// level that this change is, that they read what it names. Any other change
/// needs none.
fn says_who_reads(change: &Change, owner: PrincipalId, root: Root, nodes: &NodeList) -> bool {
    let Ok(Some(Control::Levels(levels))) = Control::of(change) else {
        return change.authority.ready().is_empty();
    };
    let Some(strict) = change.authority.decision() else {
        return false;
    };
    let following = Following {
        owner,
        root,
        last: strict.last,
    };
    let mut readers = BTreeSet::new();
    for stated in change.authority.ready() {
        let names: Vec<_> = stated.reads.get().keys().collect();
        let reads_all = names == levels.get().keys().collect::<Vec<_>>()
            && levels
                .get()
                .iter()
                .all(|(package, level)| stated.reads.get()[package] >= *level);
        if !reads_all || !stated.is_signed(&following, nodes) || !readers.insert(stated.voter) {
            return false;
        }
    }
    readers.len() > nodes.voters() / 2
}
