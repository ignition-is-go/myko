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
    Access, ActsBy, Authority, ChainHead, ChainId, Change, Content, Control, Delivery, Durable,
    EntryId, FoundPrincipal, Holder, ListVersion, Member, NodeId, Opened, Place, PrincipalId,
    PublicKey, Receipt, Removal, Removed, Root, RuleSet, SignIn, SignInPage, SignsInFor, Statement,
    Through, WallTime,
};
use myko_node::{Standing, Verdict};

use crate::provider::{Provider, Said};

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

/// What an entry states, by whoever's word.
fn states(content: &Content) -> Option<&Statement> {
    match content {
        Content::Statement(statement) => Some(statement),
        Content::Through(through) => Some(&through.statement),
        _ => None,
    }
}

struct Set<'p> {
    now: WallTime,
    providers: &'p [Provider],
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
    plain_with(kept, now, &[])
}

/// As [`plain`], where people sign in with `providers`. A token is genuine
/// when its provider remembers it. No signature of one is checked here.
#[must_use]
pub fn plain_with<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
) -> BTreeMap<EntryId, Plain> {
    let set = settled(kept, now, providers);
    set.all
        .values()
        .map(|one| (one.id, set.stands(one)))
        .collect()
}

/// Whether what the key of the session `id` writes next would stand.
#[must_use]
pub fn session_holds<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
    id: EntryId,
) -> bool {
    settled(kept, now, providers).session_holds(id)
}

/// Whether a voter that holds this set and reads this clock accepts the proof
/// in the entry `id`.
#[must_use]
pub fn voter_accepts<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
    id: EntryId,
) -> bool {
    settled(kept, now, providers).voter_accepts(id)
}

/// The entries that a voter accepted on a sign-in or in a session, with what
/// of either was withdrawn since.
#[must_use]
pub fn accepted_on_withdrawn<'a>(
    set: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
) -> BTreeMap<EntryId, BTreeSet<EntryId>> {
    let rules = settled(set, now, providers);
    rules
        .permitted
        .iter()
        .filter_map(|id| rules.all.get(id))
        .filter(|one| Set::needs_a_voter(one))
        .map(|one| (one.id, rules.withdrawn_since(one)))
        .filter(|(_, on)| !on.is_empty())
        .collect()
}

fn settled<'a, 'p>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &'p [Provider],
) -> Set<'p> {
    let kept: Vec<&Durable> = kept.into_iter().collect();
    let mut openings: BTreeMap<ChainId, (PublicKey, Root)> = kept
        .iter()
        .filter_map(|entry| Some((entry.header().chain(), entry.header().opening()?)))
        .collect();
    // A session says which key signs under which roots, so it opens those
    // chains as their first entry does.
    for entry in &kept {
        if let Delivery::Full(whole) = entry.delivery()
            && let Some((_, under)) = openings.get(&entry.header().chain()).copied()
            && let Ok(Opened::Content(content)) = whole.open()
            && !says_too_much(&content, providers)
            && let Some(Statement::Session(session)) = states(&content)
        {
            let key = session.terms.key;
            openings.insert(ChainId::of(&key, &under), (key, under));
            for right in session.terms.rights() {
                openings.insert(ChainId::of(&key, &right.root), (key, right.root));
            }
        }
    }
    let all = kept
        .iter()
        .filter_map(|entry| {
            let header = entry.header();
            let (key, root) = *openings.get(&header.chain())?;
            let (says, malformed, is_header) = match entry.delivery() {
                Delivery::Withheld(_) => (None, false, true),
                Delivery::Full(whole) => match whole.open() {
                    Ok(Opened::Content(content)) if says_too_much(&content, providers) => {
                        (None, false, true)
                    }
                    Ok(Opened::Content(content)) => (Some(content), false, false),
                    Ok(_) => (None, false, false),
                    Err(_) => (None, true, false),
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
                is_header,
                malformed,
            };
            Some((one.id, one))
        })
        .collect();
    let mut set = Set {
        now,
        providers,
        all,
        linked: BTreeSet::new(),
        in_chain: BTreeSet::new(),
        permitted: BTreeSet::new(),
    };
    set.settle();
    set
}

/// Whether the provider of a token in the entry says more in it than a
/// sign-in needs. A node keeps the header alone of such an entry.
fn says_too_much(content: &Content, providers: &[Provider]) -> bool {
    let stated = states(content).and_then(|statement| match statement {
        Statement::Session(session) => Some(&session.token),
        _ => None,
    });
    let proof = match content {
        Content::Through(through) => through.proof.as_deref(),
        Content::Change(change) => match &change.by {
            ActsBy::Session { proof, .. } => proof.as_deref(),
            _ => None,
        },
        _ => None,
    };
    stated
        .into_iter()
        .chain(proof.map(|proof| &proof.token))
        .filter_map(|token| {
            providers
                .iter()
                .find_map(|provider| provider.issued.get(token))
        })
        .any(|(_, said)| said.mail.is_some())
}

/// What does not allow an entry.
#[derive(Default)]
struct Cuts {
    /// For each reason, whether a hidden entry could undo it. The answer
    /// changes when all of them do.
    lapses: Vec<bool>,
    /// The clock, or an entry that is not held, may still cut it.
    for_now: bool,
    /// A hidden entry may still cut it.
    unread: bool,
}

impl Set<'_> {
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
        self.said()
            .filter(move |(one, _)| one.root == root)
            .filter_map(|(one, content)| Some((one, states(content)?)))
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
                Statement::Login(login) => self.member(login.principal, one.key).is_some(),
                Statement::SignInPage(page) => page.node == node,
                _ => false,
            })
            || self.owner(one.root).is_some_and(|owner| {
                let home = Root::Principal(owner);
                self.stated(home).any(|(_, statement)| {
                    matches!(statement, Statement::Session(session)
                        if session.terms.key == one.key
                            && (one.root == home
                                || session.terms.rights().iter().any(|right| right.root == one.root)))
                })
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
            Content::Statement(statement) => self.may_state(one, statement, owner, None),
            Content::Through(through) => {
                self.may_say_through(one, says, through, owner) && self.is_accepted(one)
            }
            Content::Change(change) => {
                change.is_at_one_level()
                    && Control::of(change).is_ok()
                    && self.may_change(one, change, owner)
                    && self.is_decided(one, change, owner)
                    && self.is_accepted(one)
            }
            _ => false,
        }
    }

    fn may_say_through(
        &self,
        one: &One,
        says: &Content,
        through: &Through,
        owner: PrincipalId,
    ) -> bool {
        self.is_in_reach(one, through.session, owner)
            && self
                .person(one, through.session, owner)
                .is_some_and(|person| {
                    self.is_proven(one, says, through.proof.as_deref(), through.session, owner)
                        && self.may_state(one, &through.statement, owner, Some(person))
                })
    }

    // Sessions.

    /// Whether the session lists the root of the entry at all. The owner's
    /// own root needs no listing.
    fn is_in_reach(&self, one: &One, session: EntryId, owner: PrincipalId) -> bool {
        let home = Root::Principal(owner);
        matches!(self.statement(home, session), Some(Statement::Session(session))
            if one.root == home
                || session.terms.rights().iter().any(|right| right.root == one.root))
    }

    /// Whether only a person's proof carries the entry: a statement through a
    /// session, or a control change in one.
    fn needs_a_voter(one: &One) -> bool {
        match &one.says {
            Some(Content::Through(_)) => true,
            Some(Content::Change(change)) => {
                matches!(change.by, ActsBy::Session { .. })
                    && !matches!(Control::of(change), Ok(None))
            }
            _ => false,
        }
    }

    /// The statements under the same root that a voter accepts the proof.
    fn proof_acceptances(&self, one: &One) -> Vec<&One> {
        self.stated(one.root)
            .filter(|(_, statement)| {
                matches!(statement, Statement::ProofAccepted(accepted) if accepted.entry == one.id)
            })
            .map(|(by, _)| by)
            .collect()
    }

    fn is_accepted(&self, one: &One) -> bool {
        !Self::needs_a_voter(one) || !self.proof_acceptances(one).is_empty()
    }

    /// Whether everything but the word of a voter allows the entry.
    fn lacks_a_voter(&self, one: &One, owner: PrincipalId) -> bool {
        Self::needs_a_voter(one)
            && !self.is_accepted(one)
            && match &one.says {
                Some(says @ Content::Through(through)) => {
                    self.may_say_through(one, says, through, owner)
                }
                Some(Content::Change(change)) => {
                    change.is_at_one_level()
                        && Control::of(change).is_ok()
                        && self.may_change(one, change, owner)
                        && self.is_decided(one, change, owner)
                }
                _ => false,
            }
    }

    /// What was withdrawn of what this entry's proof and session rest on, once
    /// a voter accepted it. The key of a session signs out after each visit,
    /// and that is no reason to look.
    fn withdrawn_since(&self, one: &One) -> BTreeSet<EntryId> {
        let (session, proof) = match &one.says {
            Some(Content::Through(through)) => (through.session, through.proof.as_deref()),
            Some(Content::Change(change)) => match &change.by {
                ActsBy::Session { session, proof, .. } => (*session, proof.as_deref()),
                _ => return BTreeSet::new(),
            },
            _ => return BTreeSet::new(),
        };
        let mut on = Vec::new();
        if let Some(proof) = proof {
            on.extend([proof.page, proof.login, proof.keys]);
        }
        let mut found: BTreeSet<EntryId> = BTreeSet::new();
        if let Some(began) = self.all.get(&session)
            && let Some(Statement::Session(begun)) = began.says.as_ref().and_then(states)
        {
            on.extend([begun.terms.page, begun.terms.login, begun.keys]);
            if self
                .withdrawals(session, one)
                .iter()
                .any(|by| by.key != begun.terms.key)
            {
                found.insert(session);
            }
        }
        found.extend(on.into_iter().filter(|on| self.is_withdrawn(*on, one)));
        found
    }

    /// Whether some entry in the set, wherever it lies, withdraws this
    /// statement, or would once a voter accepts its proof. One that needs a
    /// voter does not stand in the way of another withdrawal.
    fn is_withdrawn(&self, id: EntryId, judged: &One) -> bool {
        !self.withdrawals(id, judged).is_empty()
    }

    fn withdrawals(&self, id: EntryId, judged: &One) -> Vec<&One> {
        let withdraws = |one: &One| match one.says.as_ref().and_then(states) {
            Some(Statement::Removal(removal)) => Some(removal.removes),
            _ => None,
        };
        let counts = |one: &&One| {
            let waits = || {
                self.owner(one.root)
                    .is_some_and(|owner| self.lacks_a_voter(one, owner))
            };
            withdraws(one) == Some(Removed::Statement(id))
                && one.id != judged.id
                && (self.may_say(one) || withdraws(judged).is_none() && waits())
        };
        self.all.values().filter(counts).collect()
    }

    fn voter_accepts(&self, id: EntryId) -> bool {
        let Some(one) = self.all.get(&id).filter(|_| self.linked.contains(&id)) else {
            return false;
        };
        let Some(owner) = self.owner(one.root) else {
            return false;
        };
        let home = Root::Principal(owner);
        let (session, proof) = match &one.says {
            Some(Content::Through(through)) => (through.session, through.proof.as_deref()),
            Some(Content::Change(change)) => match &change.by {
                ActsBy::Session { session, proof, .. } => (*session, proof.as_deref()),
                _ => return false,
            },
            _ => return false,
        };
        let Some(proof) = proof.filter(|_| Self::needs_a_voter(one)) else {
            return false;
        };
        let is_good = |id: EntryId| {
            self.all.get(&id).is_some_and(|on| self.in_force(on))
                && self.statement(home, id).is_some()
                && self.removals(home, id).is_empty()
        };
        let ended = self
            .ended_with(home, session)
            .iter()
            .any(|(on, _)| self.is_withdrawn(*on, one));
        let Some((page, said)) = self.signed_in(home, proof) else {
            return false;
        };
        let SignsInFor::Proofs { within } = page.signs_in_for else {
            return false;
        };
        let alone = self
            .principal(owner)
            .is_some_and(|founding| founding.nodes.members().len() == 1);
        let serves_sessions = self.stated(home).any(|(by, statement)| {
            matches!(statement, Statement::SignInPage(other)
                if other.node == page.node
                    && matches!(other.signs_in_for, SignsInFor::Sessions { .. }))
                && is_good(by.id)
        });
        // A token gives whole seconds.
        let seen = said
            .person_seen
            .map(|seen| seen.0.saturating_sub(seen.0 % 1000));
        (self.permitted.contains(&id) || self.lacks_a_voter(one, owner))
            && self.session_holds(session)
            && !ended
            && [proof.page, proof.login, proof.keys]
                .iter()
                .all(|on| !self.is_withdrawn(*on, one))
            && [proof.page, proof.login, proof.keys]
                .into_iter()
                .all(is_good)
            && (alone || !serves_sessions)
            && seen.is_some_and(|seen| seen.abs_diff(self.now.0) <= within.0)
    }

    /// Whether the entry counts as evidence: its place counts, and where it
    /// needs the word of a voter, so does the place of one such word.
    fn in_force(&self, one: &One) -> bool {
        self.counts(one)
            && (!Self::needs_a_voter(one)
                || self.proof_acceptances(one).iter().any(|by| self.counts(by)))
    }

    /// Every statement whose removal ends the session `id`: those of the same
    /// terms, and what each of them names. Keys that only another statement
    /// of the terms names come with that statement.
    fn ended_with(&self, home: Root, id: EntryId) -> Vec<(EntryId, Option<&One>)> {
        let Some(Statement::Session(session)) = self.statement(home, id) else {
            return Vec::new();
        };
        let mut with = vec![
            (session.keys, None),
            (session.terms.page, None),
            (session.terms.login, None),
        ];
        for (by, statement) in self.stated(home) {
            if let Statement::Session(same) = statement
                && same.terms == session.terms
            {
                with.push((by.id, None));
                if same.keys != session.keys {
                    with.push((same.keys, Some(by)));
                }
            }
        }
        with
    }

    fn is_ended(&self, home: Root, id: EntryId) -> bool {
        self.ended_with(home, id)
            .iter()
            .any(|(with, _)| !self.removals(home, *with).is_empty())
    }

    /// Whether the key signed two linked entries with one number anywhere.
    fn is_copied(&self, key: PublicKey) -> bool {
        let signed: Vec<&One> = self
            .linked
            .iter()
            .filter_map(|id| self.all.get(id))
            .filter(|one| one.key == key)
            .collect();
        signed.iter().any(|a| {
            signed
                .iter()
                .any(|b| a.id != b.id && a.chain == b.chain && a.number == b.number)
        })
    }

    /// What the session leaves of the entry.
    fn session_leaves(
        &self,
        one: &One,
        (home, id): (Root, EntryId),
        session: &myko_entry::Session,
        hidden: (bool, bool),
        ends_hide: bool,
    ) -> Cuts {
        let mut cuts = Cuts::default();
        for (with, since) in self.ended_with(home, id) {
            self.cut_by(one, with, since, hidden, &mut cuts);
        }
        let a_voter_covers = || {
            self.owner(one.root).is_some_and(|owner| {
                self.covering(one)
                    .iter()
                    .any(|(by, _)| self.votes(owner, by.key))
            })
        };
        if self.is_copied(session.terms.key) && !a_voter_covers() {
            cuts.lapses.push(hidden.0);
        }
        for on in [id, session.terms.page, session.terms.login, session.keys] {
            if !self.all.get(&on).is_some_and(|on| self.in_force(on)) {
                cuts.lapses.push(ends_hide);
            }
        }
        self.time_cuts(one, home, id, hidden.1, &mut cuts);
        cuts
    }

    /// Whose account a login names.
    fn login(&self, home: Root, login: EntryId) -> Option<(PrincipalId, &str, &str)> {
        match self.statement(home, login)? {
            Statement::Login(login) => Some((login.principal, &login.issuer, &login.subject)),
            _ => None,
        }
    }

    /// The person of the session, when the entry is signed with its key.
    fn person(&self, one: &One, session: EntryId, owner: PrincipalId) -> Option<PrincipalId> {
        let home = Root::Principal(owner);
        match self.statement(home, session)? {
            Statement::Session(session) if session.terms.key == one.key => {
                Some(self.login(home, session.terms.login)?.0)
            }
            _ => None,
        }
    }

    /// The page of a sign-in and what the provider said, when the provider
    /// issued the token to that page for the account of the login, with a key
    /// the owner states for that time.
    fn signed_in(&self, home: Root, sign_in: &SignIn) -> Option<(&SignInPage, &Said)> {
        let Statement::SignInPage(page) = self.statement(home, sign_in.page)? else {
            return None;
        };
        let Statement::IssuerKeys(keys) = self.statement(home, sign_in.keys)? else {
            return None;
        };
        let (_, issuer, subject) = self.login(home, sign_in.login)?;
        let provider = self
            .providers
            .iter()
            .find(|provider| provider.issued.contains_key(&sign_in.token))?;
        let (which, said) = provider.issued.get(&sign_in.token)?;
        let key = Provider::key(*which).ok()?;
        ([issuer, &*page.issuer, &*keys.issuer] == [&*provider.issuer; 3]
            && said.client == page.client
            && *said.subject == *subject
            && keys.keys().contains(&key)
            && said.issued <= keys.not_after)
            .then_some((page, said))
    }

    fn is_proven(
        &self,
        one: &One,
        says: &Content,
        proof: Option<&SignIn>,
        session: EntryId,
        owner: PrincipalId,
    ) -> bool {
        let home = Root::Principal(owner);
        let Some(proof) = proof else {
            return false;
        };
        let (Some((page, said)), Some(Statement::Session(session))) =
            (self.signed_in(home, proof), self.statement(home, session))
        else {
            return false;
        };
        let SignsInFor::Proofs { within } = page.signs_in_for else {
            return false;
        };
        let person = |login| self.login(home, login).map(|(person, ..)| person);
        said.nonce
            == says
                .proof_nonce((&proof.page, &proof.login), &one.chain, one.before.as_ref())
                .to_string()
            && person(proof.login) == person(session.terms.login)
            && said.issued <= session.terms.not_after
            && said.person_seen.is_some_and(|seen| {
                seen <= said.issued && said.issued.0 <= seen.0.saturating_add(within.0)
            })
            && self.principal(owner).is_some_and(|founding| {
                founding
                    .nodes
                    .members()
                    .iter()
                    .any(|member| member.node == page.node && member.roles.hosts_proof_page)
                    // Not where the session began, unless there is no other.
                    && (founding.nodes.members().len() == 1
                        || !matches!(self.statement(home, session.terms.page),
                            Some(Statement::SignInPage(began)) if began.node == page.node))
            })
    }

    /// Whether a session is what its person signed in for, on a page of the
    /// node that says so.
    fn may_begin(&self, one: &One, session: &myko_entry::Session) -> bool {
        self.signed_in(one.root, &session.sign_in())
            .is_some_and(|(page, said)| {
                said.nonce == session.terms.nonce().to_string()
                    && page.node == NodeId::of_first_key(&one.key)
                    && matches!(page.signs_in_for, SignsInFor::Sessions { longest }
                        if session.terms.not_after.0 <= said.issued.0.saturating_add(longest.0))
            })
    }

    /// The statements a change rests on, each with the root it sits under.
    fn rests_on(&self, one: &One, change: &Change) -> Option<Vec<(Root, EntryId)>> {
        Some(match &change.by {
            ActsBy::Designation(_) => Vec::new(),
            ActsBy::Statement(under) | ActsBy::Grant { grant: under, .. } => {
                vec![(one.root, *under)]
            }
            ActsBy::Session { session, grant, .. } => {
                let home = Root::Principal(self.owner(one.root)?);
                let mut on = vec![(home, *session)];
                on.extend(grant.map(|grant| (one.root, grant)));
                on
            }
        })
    }

    fn may_state(
        &self,
        one: &One,
        statement: &Statement,
        owner: PrincipalId,
        person: Option<PrincipalId>,
    ) -> bool {
        let speaks = |principal| {
            person.map_or_else(
                || self.votes(principal, one.key),
                |person| person == principal && principal == owner,
            )
        };
        let home = Root::Principal(owner);
        match statement {
            Statement::ProofAccepted(_) => person.is_none() && speaks(owner),
            Statement::Login(_) | Statement::SignInPage(_) | Statement::IssuerKeys(_) => {
                one.root == home && speaks(owner)
            }
            Statement::Session(session) => one.root == home && self.may_begin(one, session),
            Statement::NodeKey(stated) => {
                stated.key == one.key && stated.node == NodeId::of_first_key(&one.key)
            }
            Statement::ActsFor(acts) => acts.principal == owner && speaks(owner),
            Statement::Grant(_) => speaks(owner),
            Statement::Lending(lending) => {
                lending.borrower == owner
                    && speaks(lending.lender)
                    && self
                        .principal(lending.lender)
                        .is_some_and(|lender| lender.nodes.member(&lending.node).is_some())
            }
            Statement::LendingAccepted(accepted) => {
                speaks(owner)
                    && matches!(
                        self.statement(one.root, accepted.lending),
                        Some(Statement::Lending(_))
                    )
            }
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                match self.statement(one.root, removed) {
                    None
                    | Some(
                        Statement::Removal(_) | Statement::NodeKey(_) | Statement::ProofAccepted(_),
                    ) => false,
                    Some(Statement::Lending(lending)) => speaks(lending.lender),
                    Some(Statement::Session(session)) => {
                        let theirs = self.login(home, session.terms.login);
                        speaks(owner)
                            || theirs.is_some_and(|(theirs, ..)| {
                                person.map_or_else(
                                    || self.votes(theirs, one.key),
                                    |person| person == theirs,
                                )
                            })
                            || person.is_none()
                                && (session.terms.key == one.key
                                    || self.all.get(&removed).is_some_and(|by| by.key == one.key))
                    }
                    Some(_) => speaks(owner),
                }
            }
        }
    }

    fn may_change(&self, one: &One, change: &Change, owner: PrincipalId) -> bool {
        let listed = |principal| {
            self.member(principal, one.key)
                .is_some_and(|member| member.node == change.writer)
        };
        let granted = |grant: EntryId| {
            matches!(self.statement(one.root, grant), Some(Statement::Grant(grant))
                if grant.holder == Holder::Principal(change.made_for)
                    && grant.allows(Access::Write, &change.ty, &change.subject))
        };
        match change.by.clone() {
            ActsBy::Session {
                session,
                grant,
                proof,
            } => {
                let home = Root::Principal(owner);
                let says = Content::Change(Box::new(change.clone()));
                let allowed = if matches!(Control::of(change), Ok(None)) {
                    matches!(self.statement(home, session), Some(Statement::Session(session))
                    if session.terms.rights().iter().any(|right| {
                        right.root == one.root
                            && right.ty.package == change.ty.package
                            && right.ty.name == change.ty.name
                    }))
                } else {
                    self.is_in_reach(one, session, owner)
                        && self.is_proven(one, &says, proof.as_deref(), session, owner)
                };
                self.person(one, session, owner) == Some(change.made_for)
                    && change.writer == NodeId::of_first_key(&one.key)
                    && allowed
                    && grant.map_or(change.made_for == owner, granted)
            }
            ActsBy::Designation(list) => {
                list == ListVersion::FIRST && change.made_for == owner && listed(owner)
            }
            ActsBy::Grant { grant, list } => {
                list == ListVersion::FIRST && listed(change.made_for) && granted(grant)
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
                            .verify_majority(&ballot, decision.votes())
                            .is_ok()
                    })
            }
        }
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
        !self.past_a_fork(one) || self.is_covered(one)
    }

    /// Whether the last word of a majority of the owner's voters on the chain
    /// reaches the entry.
    fn is_covered(&self, one: &One) -> bool {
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
            return if voters_hide
                && (self.lacks_an_acceptance(one, owner) || self.lacks_a_voter(one, owner))
            {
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
        if !self.counts(one) {
            return down(voters_hide);
        }
        if !self.in_force(one) {
            return down(voters_hide);
        }
        let mut unread = forked && voters_hide
            || voters_hide
                && Self::needs_a_voter(one)
                && self
                    .proof_acceptances(one)
                    .iter()
                    .all(|by| self.past_a_fork(by));
        let mut for_now = false;
        let signers_hide = self.hides(one.root, owner, signs);
        // What does not allow the entry, and whether each could come undone.
        let mut lapses = Vec::new();
        let mut take = |cuts: Cuts| {
            for_now |= cuts.for_now;
            unread |= cuts.unread;
            lapses.extend(cuts.lapses);
        };
        let rests = match says {
            Content::Change(change) => self.rests_on(one, change).unwrap_or_default(),
            _ => Vec::new(),
        };
        let hidden = (voters_hide, signers_hide);
        for (home, under) in rests {
            if let Some(Statement::Session(session)) = self.statement(home, under) {
                let ends_hide = self.hides_an_end(home, owner, under);
                let mut cuts = self.session_leaves(one, (home, under), session, hidden, ends_hide);
                cuts.unread |= ends_hide || voters_hide && self.is_copied(session.terms.key);
                take(cuts);
                continue;
            }
            let mut cuts = self.leaves(one, home, under, hidden);
            cuts.unread |= voters_hide;
            take(cuts);
            let Some(Statement::Lending(lending)) = self.statement(home, under) else {
                continue;
            };
            let halves = self.acceptances(one.root, under);
            let mut cuts = Cuts::default();
            for half in &halves {
                self.cut_by(one, half.id, None, hidden, &mut cuts);
            }
            if !halves.iter().any(|half| self.in_force(half)) {
                cuts.lapses.push(voters_hide);
            }
            cuts.unread |= self.hides(one.root, lending.lender, votes);
            take(cuts);
        }
        if !lapses.is_empty() {
            return down(lapses.iter().all(|undone| *undone));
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

    /// Adds what the removals of the statement `removed` cut of the entry.
    ///
    /// `since` is the entry of somebody else that let the removals reach it.
    fn cut_by(
        &self,
        one: &One,
        removed: EntryId,
        since: Option<&One>,
        (voters_hide, signers_hide): (bool, bool),
        cuts: &mut Cuts,
    ) {
        let owner = self.owner(one.root);
        let is_voter = |key| owner.is_some_and(|owner| self.votes(owner, key));
        for (home, signed, removal) in self.removals_anywhere(removed) {
            let lent = matches!(self.statement(home, removed), Some(Statement::Lending(_)));
            let named = removal.last().iter().find(|head| head.chain == one.chain);
            match named.map_or(Some(false), |head| self.reaches(head, one)) {
                Some(true) => continue,
                None => {
                    cuts.for_now = true;
                    continue;
                }
                Some(false) => {}
            }
            let anybody = lent && named.is_none();
            if !anybody && since.is_none() && is_voter(signed.key) {
                cuts.lapses.push(false);
                continue;
            }
            let hides = if anybody { signers_hide } else { voters_hide };
            // A receipt that counts, of a signer with one branch, that had
            // not seen all it takes to make the cut.
            let finished = self.covering(one).iter().any(|(by, _)| {
                (anybody || is_voter(by.key))
                    && !self.past_a_fork(by)
                    && !(self.saw(by, signed) && since.is_none_or(|since| self.saw(by, since)))
            });
            if finished {
                cuts.unread |= hides;
            } else {
                cuts.lapses.push(hides);
            }
        }
    }

    /// What the statement leaves of the entry: whether it is in force, what
    /// its removals cut, and whether the entry is in its time.
    fn leaves(&self, one: &One, home: Root, under: EntryId, hidden: (bool, bool)) -> Cuts {
        let mut cuts = Cuts::default();
        self.cut_by(one, under, None, hidden, &mut cuts);
        if !self.all.get(&under).is_some_and(|it| self.in_force(it)) {
            cuts.lapses.push(hidden.0);
        }
        if cuts.lapses.is_empty() {
            self.time_cuts(one, home, under, hidden.1, &mut cuts);
        }
        cuts
    }

    fn time_cuts(
        &self,
        one: &One,
        home: Root,
        under: EntryId,
        signers_hide: bool,
        cuts: &mut Cuts,
    ) {
        match self.in_time(one, home, under) {
            Some(true) => {}
            Some(false) => cuts.lapses.push(signers_hide),
            None => cuts.for_now = true,
        }
    }

    /// Whether the node holds an entry under `home` that it cannot read, from
    /// somebody who may end this session or withdraw what it rests on.
    fn hides_an_end(&self, home: Root, owner: PrincipalId, under: EntryId) -> bool {
        let Some(Statement::Session(session)) = self.statement(home, under) else {
            return false;
        };
        let person = self
            .login(home, session.terms.login)
            .map(|(person, ..)| person);
        let edge = self.all.get(&under).map(|by| by.key);
        self.all.values().any(|other| {
            other.says.is_none()
                && !other.malformed
                && other.root == home
                && self.in_chain.contains(&other.id)
                && (Some(other.key) == edge
                    || other.key == session.terms.key
                    || self.speaks_for(owner, other)
                    || person.is_some_and(|person| self.speaks_for(person, other)))
        })
    }

    fn session_holds(&self, id: EntryId) -> bool {
        let Some(began) = self
            .all
            .get(&id)
            .filter(|one| self.permitted.contains(&one.id))
        else {
            return false;
        };
        let Some(Statement::Session(session)) = began.says.as_ref().and_then(states) else {
            return false;
        };
        let home = began.root;
        !self.is_ended(home, id)
            && !self.is_copied(session.terms.key)
            && self.now <= session.terms.not_after
            && [id, session.terms.page, session.terms.login, session.keys]
                .iter()
                .all(|on| self.all.get(on).is_some_and(|on| self.in_force(on)))
    }

    /// Whether an entry of this key could speak for `principal`: it is a
    /// voter's, or that of the principal's own session.
    fn speaks_for(&self, principal: PrincipalId, other: &One) -> bool {
        self.votes(principal, other.key)
            || self.owner(other.root).is_some_and(|owner| {
                let home = Root::Principal(owner);
                self.stated(home).any(|(_, statement)| {
                    matches!(statement, Statement::Session(session)
                        if session.terms.key == other.key
                            && self.login(home, session.terms.login).is_some_and(|(person, ..)| person == principal))
                })
            })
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

    /// The removals of a statement, under the root it sits in.
    fn removals_anywhere(&self, removed: EntryId) -> Vec<(Root, &One, &Removal)> {
        self.all.get(&removed).map_or_else(Vec::new, |one| {
            self.removals(one.root, removed)
                .into_iter()
                .map(|(signed, removal)| (one.root, signed, removal))
                .collect()
        })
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

    /// Whether the entry was written in the time of `statement`. `None` when
    /// the clock alone says so.
    fn in_time(&self, one: &One, home: Root, statement: EntryId) -> Option<bool> {
        let (start, end) = match self.statement(home, statement)? {
            Statement::Session(session) => (None, Some(session.terms.not_after)),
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
