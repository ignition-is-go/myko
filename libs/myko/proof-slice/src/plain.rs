//! How each entry of a set stands, worked out as plainly as the rules read.
//!
//! It shares no code with the node: neither its rules, nor its indexes, nor
//! its own slow reference. It takes the whole set each time and asks every
//! question of every entry. A test compares the two at the end of each
//! history.
//!
//! It answers less than the node does. It gives no reason, only which of
//! six things an entry is.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Access, ActsBy, Authority, CONTROL, ChainHead, ChainId, Change, Content, Control, Delivery,
    Durable, EntityRef, EntryId, FoundPrincipal, Holder, ListVersion, Member, NodeId, Opened,
    Place, PrincipalId, PublicKey, Receipt, Removal, Removed, Root, RuleSet, Statement, Subject,
    TypeName, WallTime,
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
    ForNow,
    Final,
}

impl Plain {
    /// The node's own answer, without its reasons.
    #[must_use]
    pub const fn of(standing: &Standing) -> Self {
        match &standing.verdict {
            _ if !standing.in_chain => Self::Waiting,
            Verdict::Accepted if standing.provisional => Self::ForNow,
            Verdict::Accepted => Self::Final,
            Verdict::Withheld => Self::Header,
            Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_) => Self::Held,
            _ => Self::Refused,
        }
    }

    #[must_use]
    pub const fn is_shown(self) -> bool {
        matches!(self, Self::ForNow | Self::Final)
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
        match change.by {
            ActsBy::Designation(list) => {
                list == ListVersion::FIRST && change.made_for == owner && listed(owner)
            }
            ActsBy::Grant { grant, list } => {
                list == ListVersion::FIRST
                    && listed(change.made_for)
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
        match &change.authority {
            Authority::Relaxed => true,
            Authority::Strict(decision) => {
                let ballot = change.ballot(owner, one.root, decision.record, decision.list);
                decision.list == ListVersion::FIRST
                    && self.principal(owner).is_some_and(|founding| {
                        founding
                            .nodes
                            .verify_majority(&ballot, &decision.round, decision.votes())
                            .is_ok()
                    })
            }
        }
    }

    /// Whether an entry says again what the voters decided and later replaced,
    /// after another entry said it first.
    fn is_old_news(&self, one: &One, says: &Content) -> bool {
        let Content::Change(change) = says else {
            return false;
        };
        let Authority::Strict(decision) = &change.authority else {
            return false;
        };
        let others: Vec<_> = self
            .said()
            .filter(|(other, _)| other.root == one.root)
            .filter_map(|(other, content)| match content {
                Content::Change(other_change) => match &other_change.authority {
                    Authority::Strict(decision) if same_record(change, other_change) => {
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

    /// The receipts that count and cover the entry.
    fn covering(&self, one: &One) -> Vec<&Receipt> {
        self.receipts(one.root)
            .filter(|(signed, receipt)| {
                Self::head_of(receipt, one.chain)
                    .is_some_and(|head| self.reaches(head, one) == Some(true))
                    && self.counts(signed)
            })
            .map(|(_, receipt)| receipt)
            .collect()
    }

    fn stands(&self, one: &One) -> Plain {
        if !self.in_chain.contains(&one.id) {
            return Plain::Waiting;
        }
        if one.malformed || one.says.is_some() && !self.permitted.contains(&one.id) {
            return Plain::Refused;
        }
        let forked = self.past_a_fork(one);
        let Some(says) = &one.says else {
            return match (one.is_header, self.counts(one)) {
                (false, _) => Plain::Refused,
                (true, true) => Plain::Header,
                (true, false) => Plain::Held,
            };
        };
        if self.is_old_news(one, says) {
            return Plain::Refused;
        }
        if !self.counts(one) {
            return Plain::Held;
        }
        let Some(owner) = self.owner(one.root) else {
            return Plain::Waiting;
        };
        let mut could_withdraw = Vec::new();
        if forked {
            could_withdraw.push(owner);
        }
        let mut for_now = false;
        if let Content::Change(change) = says
            && let ActsBy::Statement(under) | ActsBy::Grant { grant: under, .. } = change.by
        {
            could_withdraw.push(owner);
            let mut needs = vec![under];
            if let Some(Statement::Lending(lending)) = self.statement(one.root, under) {
                could_withdraw.push(lending.lender);
                let acceptances = self.acceptances(one.root, under);
                if !acceptances.iter().any(|half| self.counts(half)) {
                    return Plain::Held;
                }
                needs.extend(acceptances.iter().map(|half| half.id));
            }
            if !self.all.get(&under).is_some_and(|under| self.counts(under)) {
                return Plain::Held;
            }
            for need in needs {
                match self.uncut(one, need) {
                    Some(true) => {}
                    Some(false) => return Plain::Held,
                    None => for_now = true,
                }
            }
            match self.in_time(one, under) {
                Some(true) => {}
                Some(false) => return Plain::Held,
                None => for_now = true,
            }
        }
        // What a voter wrote and this node cannot read may take it back.
        let hidden = self.all.values().any(|other| {
            other.says.is_none()
                && !other.malformed
                && other.root == one.root
                && self.in_chain.contains(&other.id)
                && could_withdraw
                    .iter()
                    .any(|principal| self.votes(*principal, other.key))
        });
        if for_now || hidden {
            Plain::ForNow
        } else {
            Plain::Final
        }
    }

    /// Whether every removal of `statement` that counts leaves the entry.
    /// `None` while the node lacks the entry a removal names.
    fn uncut(&self, one: &One, statement: EntryId) -> Option<bool> {
        let lent = matches!(
            self.statement(one.root, statement),
            Some(Statement::Lending(_))
        );
        let mut answer = Some(true);
        for (signed, removal) in self.removals(one.root, statement) {
            if !self.counts(signed) {
                continue;
            }
            let named = removal.last().iter().find(|head| head.chain == one.chain);
            let reached = named.map_or_else(
                || Some(lent && self.was_finished(one, signed)),
                |head| self.reaches(head, one),
            );
            match reached {
                Some(true) => {}
                Some(false) => return Some(false),
                None => answer = None,
            }
        }
        answer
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

    /// Whether a receipt covers the entry whose signer had not seen the
    /// removal.
    fn was_finished(&self, one: &One, removal: &One) -> bool {
        self.covering(one).iter().any(|receipt| {
            Self::head_of(receipt, removal.chain)
                .is_none_or(|head| self.reaches(head, removal) == Some(false))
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
            .map(|receipt| receipt.time)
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
