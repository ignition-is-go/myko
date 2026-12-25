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
    Access, ActsBy, CONTROL, ChainHead, ChainId, Change, Content, Control, Delivery, Durable,
    EntityRef, EntryId, Following, FoundPrincipal, Grant, Holder, ListVersion, Member, NodeId,
    NodeList, Opened, Place, PrincipalId, PublicKey, Receipt, RecordVersion, Removal, Removed,
    Root, RuleSet, Statement, Subject, TypeName, WallTime,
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

struct Set {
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
    let mut set = Set {
        now,
        all,
        linked: BTreeSet::new(),
        in_chain: BTreeSet::new(),
        permitted: BTreeSet::new(),
    };
    set.settle();
    set.all
        .values()
        .map(|one| (one.id, set.stands(one)))
        .collect()
}

impl Set {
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
        let line: Vec<&One> = self
            .linked
            .iter()
            .filter_map(|id| self.all.get(id))
            .filter(|it| it.chain == one.chain && it.number <= one.number)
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

    fn member(&self, principal: PrincipalId, key: PublicKey) -> Option<&Member> {
        self.principal(principal)?
            .nodes
            .members()
            .iter()
            .find(|member| member.key == key)
    }

    fn votes(&self, principal: PrincipalId, key: PublicKey) -> bool {
        self.member(principal, key)
            .is_some_and(|member| member.roles.votes())
    }

    /// Whether something permitted under the entry's root names its signer.
    fn names(&self, one: &One) -> bool {
        let node = NodeId::of_first_key(&one.key);
        self.owner(one.root)
            .is_some_and(|owner| self.member(owner, one.key).is_some())
            || self.stated(one.root).any(|(_, statement)| match statement {
                Statement::ActsFor(acts) => acts.node == node,
                Statement::Grant(grant) => match grant.holder {
                    Holder::Node(holder) => holder == node,
                    Holder::Principal(holder) => self.member(holder, one.key).is_some(),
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
            Content::FoundThing(founding) => return self.member(founding.owner, one.key).is_some(),
            _ => {}
        }
        let Some(owner) = self.owner(one.root) else {
            return false;
        };
        match says {
            Content::Receipt(receipt) => {
                receipt.owner == owner
                    && receipt.list == ListVersion::FIRST
                    && self.member(owner, one.key).is_some_and(|member| {
                        member.node == receipt.signer && member.roles.signs_receipts()
                    })
            }
            Content::Statement(statement) => self.may_state(one, statement, owner),
            Content::FinishedTransactions(finished) => self
                .member(owner, one.key)
                .is_some_and(|member| member.node == finished.writer),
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
                        .principal(lending.lender)
                        .is_some_and(|lender| lender.nodes.member(&lending.node).is_some())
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

    fn may_change(&self, one: &One, change: &Change, owner: PrincipalId) -> bool {
        let listed = |principal| {
            self.member(principal, one.key)
                .is_some_and(|member| member.node == change.writer)
        };
        // Any grant lets its holder say what its own build reads.
        let covers = |grant: &Grant| {
            grant.allows(Access::Write, &change.ty, &change.subject)
                || Control::reads(&change.writer) == (change.ty.clone(), change.subject.clone())
        };
        match change.by {
            ActsBy::Designation(list) => {
                list == ListVersion::FIRST && change.made_for == owner && listed(owner)
            }
            ActsBy::Grant { grant, list } => {
                list == ListVersion::FIRST
                    && listed(change.made_for)
                    && matches!(self.statement(one.root, grant), Some(Statement::Grant(grant))
                        if grant.holder == Holder::Principal(change.made_for)
                            && covers(grant))
            }
            ActsBy::Statement(id) => {
                (NodeId::of_first_key(&one.key) == change.writer || listed(owner))
                    && change.made_for == owner
                    && match self.statement(one.root, id) {
                        Some(Statement::ActsFor(acts)) => acts.node == change.writer,
                        Some(Statement::Grant(grant)) => {
                            grant.holder == Holder::Node(change.writer) && covers(grant)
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
        let ballot = change.ballot(owner, one.root, decision.record, decision.list);
        decision.list == ListVersion::FIRST
            && self.principal(owner).is_some_and(|founding| {
                founding
                    .nodes
                    .verify_majority(&ballot, &decision.round, decision.votes())
                    .is_ok()
                    && says_who_reads(change, owner, one.root, &founding.nodes)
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
            .filter(|(other, _)| other.root == one.root)
            .filter_map(|(other, content)| match content {
                Content::Change(other_change) => match other_change.authority.decision() {
                    Some(decision) if same_record(change, other_change) => {
                        Some((other, other_change, decision.record))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        others
            .iter()
            .any(|(_, _, version)| *version > decision.record)
            && others.iter().any(|(other, other_change, version)| {
                *version == decision.record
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

    /// Below the fork of its chain, or covered by the last word on that
    /// chain of a majority of the owner's voters.
    fn counts(&self, one: &One) -> bool {
        if !self.past_a_fork(one) {
            return true;
        }
        let Some(owner) = self.owner(one.root).and_then(|owner| self.principal(owner)) else {
            return false;
        };
        let voters: Vec<&Member> = owner
            .nodes
            .members()
            .iter()
            .filter(|member| member.roles.votes())
            .collect();
        let agree = voters
            .iter()
            .filter(|voter| {
                self.receipts(one.root)
                    .filter(|(signed, _)| signed.key == voter.key && !self.past_a_fork(signed))
                    .filter_map(|(signed, receipt)| {
                        Some((signed.number, Self::head_of(receipt, one.chain)?))
                    })
                    .max_by_key(|(number, _)| *number)
                    .is_some_and(|(_, head)| self.reaches(head, one) == Some(true))
            })
            .count();
        agree > voters.len() / 2
    }

    /// The receipts that count and cover the entry, with the entry each is.
    fn covering(&self, one: &One) -> Vec<(&One, &Receipt)> {
        self.receipts(one.root)
            .filter(|(signed, receipt)| {
                Self::head_of(receipt, one.chain)
                    .is_some_and(|head| self.reaches(head, one) == Some(true))
                    && self.counts(signed)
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
                && self.member(principal, other.key).is_some_and(which)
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
        let forked = self.past_a_fork(one);
        let Some(says) = &one.says else {
            return match (one.is_header, self.counts(one)) {
                (false, _) => Plain::Refused,
                (true, true) => Plain::Header,
                (true, false) => down(voters_hide),
            };
        };
        if self.is_old_news(one, says) {
            return Plain::Refused;
        }
        if !self.counts(one) {
            return down(voters_hide);
        }
        let mut unread = forked && voters_hide;
        let mut for_now = false;
        if let Content::Change(change) = says
            && let ActsBy::Statement(under) | ActsBy::Grant { grant: under, .. } = change.by
        {
            unread |= voters_hide;
            let signers_hide = self.hides(one.root, owner, signs);
            if !self.all.get(&under).is_some_and(|under| self.counts(under)) {
                return down(voters_hide);
            }
            let mut removals = self.removals(one.root, under);
            removals.retain(|(signed, _)| self.counts(signed));
            let lending = match self.statement(one.root, under) {
                Some(Statement::Lending(lending)) => Some(lending),
                _ => None,
            };
            // Which removals cut it, and whether each could come undone.
            let mut cuts = Vec::new();
            for (signed, removal) in &removals {
                let named = removal.last().iter().find(|head| head.chain == one.chain);
                match named {
                    None if lending.is_some() => {
                        unread |= signers_hide;
                        if !self.was_finished(one, signed) {
                            cuts.push(signers_hide);
                        }
                    }
                    None => cuts.push(self.past_a_fork(signed) && voters_hide),
                    Some(head) => match self.reaches(head, one) {
                        Some(true) => {}
                        Some(false) => cuts.push(self.past_a_fork(signed) && voters_hide),
                        None => for_now = true,
                    },
                }
            }
            if !cuts.is_empty() {
                return down(cuts.iter().all(|undone| *undone));
            }
            match self.in_time(one, under) {
                Some(true) => {}
                Some(false) => return down(signers_hide),
                None => for_now = true,
            }
            if let Some(lending) = lending {
                match self.is_borrowed(one, under) {
                    Some(true) => {}
                    Some(false) => return down(voters_hide),
                    None => for_now = true,
                }
                unread |= self.hides(one.root, lending.lender, votes);
            }
        }
        let a_voter_covers = || {
            self.covering(one)
                .iter()
                .any(|(signed, _)| self.votes(owner, signed.key))
        };
        match (for_now, unread) {
            (false, false) => Plain::Final,
            (false, true) if a_voter_covers() => Plain::Covered,
            _ => Plain::ForNow,
        }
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
            || self
                .member(owner, one.key)
                .is_some_and(|member| member.node == change.writer);
        change.is_at_one_level()
            && Control::of(change).is_ok()
            && its_key
            && change.made_for == owner
            && matches!(self.statement(one.root, id), Some(Statement::Lending(lending))
                if lending.node == change.writer)
            && self.acceptances(one.root, id).is_empty()
    }

    /// Whether some acceptance of the lending that counts leaves the entry.
    /// `None` when only one that rests on a missing entry does.
    ///
    /// An acceptance is cut by its own removals, and by those of another that
    /// its signer had seen.
    fn is_borrowed(&self, one: &One, lending: EntryId) -> Option<bool> {
        let halves = self.acceptances(one.root, lending);
        let left: Vec<Option<bool>> = halves
            .iter()
            .filter(|half| self.counts(half))
            .map(|half| {
                let mut left = Some(true);
                for of in &halves {
                    for (signed, removal) in self.removals(one.root, of.id) {
                        if !self.counts(signed) || of.id != half.id && !self.saw(half, signed) {
                            continue;
                        }
                        let named = removal.last().iter().find(|head| head.chain == one.chain);
                        match named.map_or(Some(false), |head| self.reaches(head, one)) {
                            Some(true) => {}
                            Some(false) => return Some(false),
                            None => left = None,
                        }
                    }
                }
                left
            })
            .collect();
        if left.contains(&Some(true)) {
            Some(true)
        } else if left.contains(&None) {
            None
        } else {
            Some(false)
        }
    }

    fn removals(&self, root: Root, statement: EntryId) -> Vec<(&One, &Removal)> {
        self.stated(root)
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

    /// Whether the signer of `one` had seen `what`, for all this node can
    /// tell: it is earlier in the same chain, or a receipt at or before `one`
    /// names a head that reaches it, or may.
    fn saw(&self, one: &One, what: &One) -> bool {
        self.back_from(one).iter().any(|earlier| {
            earlier.id == what.id
                || self.permitted.contains(&earlier.id)
                    && matches!(&earlier.says, Some(Content::Receipt(receipt))
                        if Self::head_of(receipt, what.chain)
                            .is_some_and(|head| self.reaches(head, what) != Some(false)))
        })
    }

    /// Whether a receipt covers the entry whose signer had not seen the
    /// removal.
    fn was_finished(&self, one: &One, removal: &One) -> bool {
        self.covering(one)
            .iter()
            .any(|(signed, _)| !self.saw(signed, removal))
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
    let Some(before) = change
        .authority
        .decision()
        .and_then(|decision| decision.record.0.checked_sub(1))
    else {
        return false;
    };
    let following = Following {
        owner,
        root,
        version: RecordVersion(before),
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
