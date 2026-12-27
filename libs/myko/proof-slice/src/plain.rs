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
    Root, RuleSet, Sequence, SignIn, SignInPage, SignsInFor, Statement, Subject, Through, TypeName,
    WallTime,
};
use myko_node::{Standing, Verdict};

use crate::provider::{Provider, Said as Claimed};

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

/// The statement that an entry withdraws, or would.
fn withdraws(one: &One) -> Option<EntryId> {
    match one.says.as_ref().and_then(states)? {
        Statement::Removal(removal) => {
            let Removed::Statement(removed) = removal.removes;
            Some(removed)
        }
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
    let set = Set::of(kept, now, providers);
    set.all
        .values()
        .map(|one| (one.id, set.stands(one)))
        .collect()
}

/// An entry of a set, with how it stands and what it says.
pub struct Judged {
    pub id: EntryId,
    pub chain: ChainId,
    pub root: Root,
    pub number: u64,
    pub plain: Plain,
    pub says: Option<Content>,
}

/// As [`plain_with`], with what each entry says.
#[must_use]
pub fn judged<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
) -> Vec<Judged> {
    let set = Set::of(kept, now, providers);
    let judge = |one: &One| Judged {
        id: one.id,
        chain: one.chain,
        root: one.root,
        number: one.number,
        plain: set.stands(one),
        says: one.says.clone(),
    };
    set.all.values().map(judge).collect()
}

/// Whether what the key of the session `id` writes next would stand.
#[must_use]
pub fn session_holds<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
    id: EntryId,
) -> bool {
    Set::of(kept, now, providers).session_holds(id)
}

/// The entries past a fork that stand by the word of voters who are no majority,
/// since no other voter contradicts them.
#[must_use]
pub fn kept_by_one_voter<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
) -> Vec<EntryId> {
    let set = Set::of(kept, now, providers);
    let is_kept = |one: &&One| {
        let owner = set.owner(one.root).and_then(|owner| set.principal(owner));
        set.past_a_fork(one)
            && owner.is_some_and(|owner| set.speaking_for(one, owner) <= owner.nodes.voters() / 2)
            && matches!(
                set.stands(one),
                Plain::Final | Plain::Covered | Plain::ForNow
            )
    };
    set.all.values().filter(is_kept).map(|one| one.id).collect()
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
    Set::of(kept, now, providers).voter_accepts(id)
}

/// The entries that a voter accepted on a sign-in or in a session, with what
/// of either was withdrawn since.
#[must_use]
pub fn accepted_on_withdrawn<'a>(
    set: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
    providers: &[Provider],
) -> BTreeMap<EntryId, BTreeSet<EntryId>> {
    let rules = Set::of(set, now, providers);
    rules
        .permitted
        .iter()
        .filter_map(|id| rules.all.get(id))
        .filter(|one| Set::needs_a_voter(one))
        .map(|one| (one.id, rules.withdrawn_since(one)))
        .filter(|(_, on)| !on.is_empty())
        .collect()
}

/// What the next receipt of a signer says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Said {
    /// The last entry it covers of each chain.
    pub heads: BTreeSet<ChainHead>,
    pub removals: BTreeSet<EntryId>,
    /// The ends of the sessions that something under the root was signed in.
    pub ends: BTreeSet<EntryId>,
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
    next_receipt_with(kept, signer, root, &[])
}

/// As [`next_receipt`], where people sign in with `providers`.
#[must_use]
pub fn next_receipt_with<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    signer: PublicKey,
    root: Root,
    providers: &[Provider],
) -> Said {
    // No clock is read.
    Set::of(kept, WallTime(0), providers).next_receipt(signer, root)
}

/// Whether the provider of a token in the entry says more in it than a
/// sign-in needs. A node keeps the header alone of such an entry.
#[must_use]
pub fn says_too_much(content: &Content, providers: &[Provider]) -> bool {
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

/// Which list of a receipt says that its signer knew.
#[derive(Clone, Copy)]
enum Listed {
    Removal,
    End,
}

impl Listed {
    fn names(self, receipt: &Receipt, id: EntryId) -> bool {
        match self {
            Self::Removal => receipt.removals().contains(&id),
            Self::End => receipt.ends().contains(&id),
        }
    }
}

/// The session that the entry is signed in, where it lapses with it.
fn made_in(one: &One) -> Option<EntryId> {
    match one.says.as_ref()? {
        Content::FinishedInSession(finished) => Some(finished.session),
        Content::Change(change) => match change.by {
            ActsBy::Session { session, .. } => Some(session),
            _ => None,
        },
        _ => None,
    }
}

/// What does not allow an entry.
#[derive(Default)]
struct Cuts {
    /// For each reason, whether a hidden entry could undo it. The answer
    /// changes when all of them do.
    lapses: Vec<bool>,
    /// The clock, or an entry that is not held, may still cut it.
    for_now: bool,
    /// It stands by what the receipts of the voters say.
    by_voters: bool,
}

/// What a set says of whether a signer may say what it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Right {
    Yes,
    /// Whatever arrives.
    Never,
    /// Never, since what it rests on names something that is held under another
    /// root. A node without that root cannot say so, and waits.
    Elsewhere,
    /// An entry that is lacking decides, or a rule that is not built.
    Unknown,
}

/// Any grant lets its holder say what its own build reads.
fn covers(change: &Change, grant: &Grant) -> bool {
    grant.allows(Access::Write, &change.ty, &change.subject)
        || Control::reads(&change.writer) == (change.ty.clone(), change.subject.clone())
}

impl<'p> Set<'p> {
    fn of<'a>(
        kept: impl IntoIterator<Item = &'a Durable>,
        now: WallTime,
        providers: &'p [Provider],
    ) -> Self {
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
        let mut set = Self {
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

    // What a signer says.

    /// Whether the signer can judge the entry, so that a receipt goes on past
    /// it. One that waits only for a voter to accept its proof is judged.
    fn is_judged(&self, one: &One) -> bool {
        self.right(one) != Right::Unknown
            || self
                .owner(one.root)
                .is_some_and(|owner| self.lacks_a_voter(one, owner))
    }

    /// Whether the key signed something in a session and forked any chain.
    fn is_forked_session(&self, key: PublicKey) -> bool {
        self.is_copied(key)
            && self.all.values().any(|one| {
                let is_waiting = || {
                    self.linked.contains(&one.id)
                        && self
                            .owner(one.root)
                            .is_some_and(|owner| self.lacks_a_voter(one, owner))
                };
                one.key == key
                    && (self.permitted.contains(&one.id) || is_waiting())
                    && made_in(one).is_some()
            })
    }

    /// Every entry in the set that makes an end of the session: what withdraws
    /// something it rests on, and what states it with keys that are withdrawn.
    fn ends_of(&self, home: Root, id: EntryId) -> BTreeSet<EntryId> {
        let Some(Statement::Session(session)) = self.statement(home, id) else {
            return BTreeSet::new();
        };
        let same = self.stated(home).filter(|(_, statement)| {
            matches!(statement, Statement::Session(same) if same.terms == session.terms)
        });
        let mut found = BTreeSet::new();
        for (on, since) in same.flat_map(|(by, _)| self.ended_with(home, by.id)) {
            for (removal, _) in self.removals(home, on) {
                found.insert(removal.id);
                found.extend(since.map(|since| since.id));
            }
        }
        found
    }

    /// The furthest head of `chain` that the signer of the chain `own` named,
    /// and the date of the receipt. Of two heads at one number the first that
    /// it signed counts, as it does for a majority.
    fn furthest(&self, own: ChainId, root: Root, chain: ChainId) -> Option<(ChainHead, WallTime)> {
        self.receipts(root)
            .filter(|(signed, _)| signed.chain == own && !self.past_a_fork(signed))
            .filter_map(|(signed, receipt)| {
                Some((signed.number, *Self::head_of(receipt, chain)?, receipt.time))
            })
            .max_by_key(|(signed, head, _)| (head.number, std::cmp::Reverse(*signed)))
            .map(|(_, head, time)| (head, time))
    }

    fn linked_at(&self, chain: ChainId, number: u64) -> BTreeSet<EntryId> {
        self.linked
            .iter()
            .filter_map(|id| self.all.get(id))
            .filter(|one| one.chain == chain && one.number == number)
            .map(|one| one.id)
            .collect()
    }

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
            .map(|one| one.chain)
            .collect();
        for chain in chains {
            let before = || self.furthest(own, root, chain).map(|(head, _)| head);
            let key = self.all.values().find(|one| one.chain == chain);
            if key.is_some_and(|one| self.is_forked_session(one.key)) {
                let before = before();
                let next = before.map_or(1, |head| head.number.get().saturating_add(1));
                let here = self.linked_at(chain, next);
                if !here.is_empty() {
                    said.left_out.insert(chain, here);
                }
                said.heads.extend(before);
                continue;
            }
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
                    [one] if self.is_judged(one) => last = Some(one),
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
            let before = before().filter(|_| self.is_split_at(chain, u64::MAX));
            said.heads
                .extend(judged.into_iter().chain(before).max_by_key(|it| it.number));
        }
        for chain in said.left_out.keys() {
            if let Some(furthest) = self.furthest(own, root, *chain) {
                said.reached.insert(*chain, furthest);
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
        let is_named = |list: Listed, id: EntryId| {
            self.receipts(root)
                .any(|(signed, receipt)| signed.chain == own && list.names(receipt, id))
        };
        said.removals = self
            .all
            .values()
            .filter(|one| one.root == root && !is_named(Listed::Removal, one.id))
            .filter(|one| Self::is_hidden(one) || withdraws(one).is_some())
            .filter(|one| {
                self.speaks_for(owner, one) || speakers.iter().any(|who| self.votes(*who, one.key))
            })
            .map(|one| one.id)
            .collect();
        let home = Root::Principal(owner);
        for one in self.all.values().filter(|one| one.root == root) {
            if let Some(session) = made_in(one)
                && (self.permitted.contains(&one.id)
                    || self.linked.contains(&one.id) && self.lacks_a_voter(one, owner))
            {
                let ends = self.ends_of(home, session).into_iter();
                said.ends
                    .extend(ends.filter(|id| !is_named(Listed::End, *id)));
            }
        }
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
        let knows = |principal| self.principal(principal).is_some();
        if let Content::FoundThing(founding) = says {
            return if knows(founding.owner) {
                Right::Never
            } else {
                Right::Unknown
            };
        }
        let Some(owner) = self.owner(one.root) else {
            return Right::Unknown;
        };
        match says {
            Content::Receipt(receipt) if receipt.list == ListVersion::FIRST => Right::Never,
            Content::FinishedTransactions(_) | Content::Commands(_) => Right::Never,
            Content::Through(through) => self
                .right_in_session(one, through.session, None, owner)
                .and_then(|person| {
                    self.right_of_proof(one, says, through.proof.as_deref(), through.session, owner)
                        .map(|()| person)
                })
                .map_or_else(
                    |right| right,
                    |person| self.right_to_state(one, &through.statement, owner, Some(person)),
                ),
            Content::Statement(statement) => self.right_to_state(one, statement, owner, None),
            Content::FinishedInSession(finished) => {
                match self.right_in_session(one, finished.session, None, owner) {
                    Err(right) => right,
                    Ok(_) if self.lists_root(one, finished.session, owner) => Right::Unknown,
                    Ok(_) => Right::Never,
                }
            }
            Content::Change(change) => self.right_to_change(one, change, owner),
            _ => Right::Unknown,
        }
    }

    /// The right to a statement that the signer may not state now.
    fn right_to_state(
        &self,
        one: &One,
        statement: &Statement,
        owner: PrincipalId,
        person: Option<PrincipalId>,
    ) -> Right {
        if self.may_state(one, statement, owner, person) {
            // A voter has not accepted the proof.
            return Right::Unknown;
        }
        let knows = |principal| self.principal(principal).is_some();
        let home = Root::Principal(owner);
        match statement {
            Statement::NodeKey(_) => Right::Unknown,
            Statement::Session(session) if one.root == home => {
                let page = match self.known(one, home, session.terms.page) {
                    Ok(Statement::SignInPage(page)) => page,
                    Ok(_) => return Right::Never,
                    Err(right) => return right,
                };
                if !matches!(page.signs_in_for, SignsInFor::Sessions { .. })
                    || page.node != NodeId::of_first_key(&one.key)
                {
                    return Right::Never;
                }
                self.known(one, home, session.terms.login)
                    .and_then(|_| self.known(one, home, session.keys))
                    .map_or_else(|right| right, |_| Right::Never)
            }
            Statement::Lending(lending) if lending.borrower == owner && !knows(lending.lender) => {
                Right::Unknown
            }
            Statement::LendingAccepted(accepted)
                if person.map_or_else(|| self.votes(owner, one.key), |person| person == owner) =>
            {
                self.never_a_statement(one, accepted.lending)
            }
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                match self.statement(one.root, removed) {
                    Some(Statement::NodeKey(_)) => Right::Unknown,
                    Some(Statement::Session(session)) if person.is_none() => {
                        match self.login(one.root, session.terms.login) {
                            Some((theirs, ..)) if !knows(theirs) => Right::Unknown,
                            _ => Right::Never,
                        }
                    }
                    _ => self.never_a_statement(one, removed),
                }
            }
            _ => Right::Never,
        }
    }

    /// The statement `id` under `root`, that `one` rests on, or the right that
    /// its want leaves `one`.
    fn known(&self, one: &One, root: Root, id: EntryId) -> Result<&Statement, Right> {
        self.statement(root, id)
            .ok_or_else(|| self.never_stated(root, id, one))
    }

    /// The person whose session the signer of an entry holds the key of.
    fn right_in_session(
        &self,
        one: &One,
        session: EntryId,
        made: Option<&Change>,
        owner: PrincipalId,
    ) -> Result<PrincipalId, Right> {
        let home = Root::Principal(owner);
        let Statement::Session(stated) = self.known(one, home, session)? else {
            return Err(Right::Never);
        };
        if stated.terms.key != one.key {
            return Err(Right::Never);
        }
        let (person, ..) = self.login(home, stated.terms.login).ok_or(Right::Unknown)?;
        if made.is_some_and(|change| {
            change.migration(&one.root).is_some()
                || change.writer != NodeId::of_first_key(&one.key)
                || change.made_for != person
        }) {
            return Err(Right::Never);
        }
        let is_plain = made.is_some_and(|change| matches!(Control::of(change), Ok(None)));
        if !is_plain && !self.is_in_reach(one, session, owner) {
            return Err(Right::Never);
        }
        Ok(person)
    }

    /// Whether the proof is good. If not, whether it never will be.
    fn right_of_proof(
        &self,
        one: &One,
        says: &Content,
        proof: Option<&SignIn>,
        session: EntryId,
        owner: PrincipalId,
    ) -> Result<(), Right> {
        let home = Root::Principal(owner);
        if self.is_proven(one, says, proof, session, owner) {
            return Ok(());
        }
        let proof = proof.ok_or(Right::Never)?;
        let Statement::SignInPage(page) = self.known(one, home, proof.page)? else {
            return Err(Right::Never);
        };
        if !matches!(page.signs_in_for, SignsInFor::Proofs { .. }) {
            return Err(Right::Never);
        }
        self.known(one, home, proof.login)?;
        self.known(one, home, proof.keys)?;
        Err(Right::Never)
    }

    /// The right of an entry that may not say what it says and that names the
    /// entry `on`: unknown while `on` may still turn out to be a statement in
    /// force here.
    fn never_a_statement(&self, one: &One, on: EntryId) -> Right {
        self.never_stated(one.root, on, one)
    }

    /// As [`Self::never_a_statement`], of a statement that `one` needs under
    /// `root`.
    fn never_stated(&self, root: Root, on: EntryId, one: &One) -> Right {
        let Some(named) = self.all.get(&on).filter(|named| named.id != one.id) else {
            return Right::Unknown;
        };
        if named.root != root {
            return Right::Elsewhere;
        }
        if self.permitted.contains(&on) {
            return Right::Never;
        }
        match self.right(named) {
            settled @ (Right::Never | Right::Elsewhere) => settled,
            Right::Yes | Right::Unknown => Right::Unknown,
        }
    }

    fn right_to_change(&self, one: &One, change: &Change, owner: PrincipalId) -> Right {
        let its_first_key = NodeId::of_first_key(&one.key) == change.writer;
        let listed = |principal| {
            self.member(principal, one.key)
                .is_some_and(|member| member.node == change.writer)
        };
        let decided = change
            .authority
            .decision()
            .is_some_and(|decision| decision.list != ListVersion::FIRST);
        if self.may_change(one, change, owner) {
            // The votes are lacking, or are of a later list.
            return if decided {
                Right::Unknown
            } else {
                Right::Never
            };
        }
        match change.by.clone() {
            ActsBy::Session {
                session,
                grant,
                proof,
            } => {
                let says = Content::Change(Box::new(change.clone()));
                if let Err(right) = self.right_in_session(one, session, Some(change), owner) {
                    return right;
                }
                if matches!(Control::of(change), Ok(None)) {
                    let home = Root::Principal(owner);
                    let allows = matches!(self.statement(home, session),
                        Some(Statement::Session(session)) if session.terms.allows(&one.root, &change.ty));
                    if !allows {
                        return Right::Never;
                    }
                } else if let Err(right) =
                    self.right_of_proof(one, &says, proof.as_deref(), session, owner)
                {
                    return right;
                }
                grant.map_or(Right::Never, |grant| self.never_a_statement(one, grant))
            }
            ActsBy::Designation(_) if change.made_for != owner => Right::Never,
            ActsBy::Designation(list) if list != ListVersion::FIRST => Right::Unknown,
            ActsBy::Designation(_) => Right::Never,
            ActsBy::Grant { grant, list } => {
                // What the root says of the person comes before who that is.
                let is_theirs = matches!(self.statement(one.root, grant), Some(Statement::Grant(grant))
                    if grant.holder == Holder::Principal(change.made_for) && covers(change, grant));
                if list != ListVersion::FIRST
                    || is_theirs && self.principal(change.made_for).is_none()
                {
                    Right::Unknown
                } else {
                    self.never_a_statement(one, grant)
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

    /// The entry `id`, when it is held under `root`. An entry under a root
    /// can name any id, and how it stands tells nothing of what its holder
    /// keeps under another root. So an entry of another root counts as one
    /// that is not held.
    fn held(&self, id: EntryId, root: Root) -> Option<&One> {
        self.all.get(&id).filter(|it| it.root == root)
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
            .held(head.entry, one.root)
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
            Content::FinishedInSession(finished) => {
                self.person(one, finished.session, owner).is_some()
                    && self.lists_root(one, finished.session, owner)
            }
            Content::FinishedTransactions(finished) => self
                .member(owner, one.key)
                .is_some_and(|member| member.node == finished.writer),
            Content::Commands(commands) => self
                .member(owner, one.key)
                .is_some_and(|member| member.node == commands.writer),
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

    fn lists_root(&self, one: &One, session: EntryId, owner: PrincipalId) -> bool {
        matches!(self.statement(Root::Principal(owner), session),
            Some(Statement::Session(session))
                if session.terms.rights().iter().any(|right| right.root == one.root))
    }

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
        if let Some(owner) = self.owner(one.root)
            && let Some(began) = self.held(session, Root::Principal(owner))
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

    /// Whether some entry in the set, wherever it lies in its chain, withdraws
    /// this statement of how the signer of `judged` signed in, or would once a
    /// voter accepts its proof. One that needs a
    /// voter does not stand in the way of another withdrawal.
    fn is_withdrawn(&self, id: EntryId, judged: &One) -> bool {
        !self.withdrawals(id, judged).is_empty()
    }

    fn withdrawals(&self, id: EntryId, judged: &One) -> Vec<&One> {
        let home = self.owner(judged.root).map(Root::Principal);
        let counts = |one: &&One| {
            let waits = || {
                self.owner(one.root)
                    .is_some_and(|owner| self.lacks_a_voter(one, owner))
            };
            one.id != judged.id && (self.may_say(one) || withdraws(judged).is_none() && waits())
        };
        self.all
            .values()
            .filter(|one| Some(one.root) == home && withdraws(one) == Some(id))
            .filter(counts)
            .collect()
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
            self.held(id, home).is_some_and(|on| self.in_force(on))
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

    /// Whether the entry counts as evidence: its place counts. Where it needs
    /// the word of a voter, the place of one such word does instead. A session
    /// carries the sign-in of its person, and counts wherever it lies.
    fn in_force(&self, one: &One) -> bool {
        if Self::needs_a_voter(one) {
            return self.proof_acceptances(one).iter().any(|by| self.counts(by));
        }
        matches!(
            one.says.as_ref().and_then(states),
            Some(Statement::Session(_))
        ) || self.counts(one)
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
        (voters_hide, ends_hide): (bool, bool),
    ) -> Cuts {
        let mut cuts = Cuts {
            by_voters: self.is_ended(home, id),
            ..Cuts::default()
        };
        for (with, since) in self.ended_with(home, id) {
            let list = (since, Listed::End);
            self.cut_by(one, (home, with), list, voters_hide, &mut cuts);
        }
        if self.is_copied(session.terms.key) {
            if self.a_voter_named(one) {
                cuts.by_voters = true;
            } else {
                cuts.lapses.push(voters_hide);
            }
        }
        for on in [id, session.terms.page, session.terms.login, session.keys] {
            if !self.held(on, home).is_some_and(|on| self.in_force(on)) {
                cuts.lapses.push(ends_hide);
            }
        }
        cuts
    }

    /// Whether a receipt of a voter covers the entry, wherever its chain
    /// forks.
    fn a_voter_named(&self, one: &One) -> bool {
        self.owner(one.root).is_some_and(|owner| {
            self.covering(one)
                .iter()
                .any(|(by, _)| self.votes(owner, by.key))
        })
    }

    /// Adds what the removals of the statement `removed` under `home` cut of the
    /// entry.
    ///
    /// `since` is the entry of somebody else that let the removals reach it.
    fn cut_by(
        &self,
        one: &One,
        (home, removed): (Root, EntryId),
        (since, list): (Option<&One>, Listed),
        voters_hide: bool,
        cuts: &mut Cuts,
    ) {
        let Some(owner) = self.owner(one.root) else {
            return;
        };
        let lent = matches!(self.statement(home, removed), Some(Statement::Lending(_)));
        for (signed, removal) in self.removals(home, removed) {
            // Whose word cuts what lies past the entry it names, though a
            // receipt covers it.
            let by_a_node = matches!(signed.says, Some(Content::Statement(_)));
            let binds = since.is_none() && (self.votes(owner, signed.key) || lent && by_a_node);
            let named = removal.last().iter().find(|head| head.chain == one.chain);
            match named.map(|head| self.reaches(head, one)) {
                Some(Some(true)) => {}
                // Work that a voter confirmed does not wait to learn where the
                // named entry lies, unless the owner names it.
                Some(None) => {
                    cuts.for_now |= binds || !self.was_finished(one, (signed, since, list), owner);
                }
                Some(Some(false)) if binds => cuts.lapses.push(false),
                None | Some(Some(false)) => {
                    if !self.was_finished(one, (signed, since, list), owner) {
                        cuts.lapses.push(voters_hide);
                    }
                }
            }
        }
    }

    /// What the statement leaves of the entry: what its removals cut, whether
    /// it is in force, and whether the entry is in its time.
    fn leaves(
        &self,
        one: &One,
        home: Root,
        under: EntryId,
        (voters_hide, signers_hide): (bool, bool),
    ) -> Cuts {
        let mut cuts = Cuts {
            by_voters: true,
            ..Cuts::default()
        };
        let halves = match self.statement(home, under) {
            Some(Statement::Lending(_)) => Some(self.acceptances(home, under)),
            _ => None,
        };
        let removed = halves.iter().flatten().map(|half| half.id);
        for removed in std::iter::once(under).chain(removed) {
            self.cut_by(
                one,
                (home, removed),
                (None, Listed::Removal),
                voters_hide,
                &mut cuts,
            );
        }
        if !self.held(under, home).is_some_and(|it| self.in_force(it)) {
            cuts.lapses.push(voters_hide);
        }
        // Without an acceptance that counts no date helps, so that is asked
        // before the time.
        if halves.is_some_and(|halves| !halves.iter().any(|half| self.in_force(half))) {
            cuts.lapses.push(voters_hide);
        }
        // What is made in a session is dated once, against all it rests on.
        if cuts.lapses.is_empty() && made_in(one).is_none() {
            self.time_cuts(one, &[(home, under)], signers_hide, &mut cuts);
        }
        cuts
    }

    fn time_cuts(&self, one: &One, rests: &[(Root, EntryId)], signers_hide: bool, cuts: &mut Cuts) {
        match self.in_time(one, rests) {
            Some(true) => {}
            Some(false) => cuts.lapses.push(signers_hide),
            None => cuts.for_now = true,
        }
    }

    /// Whether the node holds an entry under `home` that it cannot read, from
    /// somebody who may end this session or withdraw what it rests on.
    fn hides_an_end(&self, one: &One, home: Root, owner: PrincipalId, under: EntryId) -> bool {
        self.hides(home, |other| {
            self.is_an_ender(home, under, owner, other)
                && self.is_heard_of(home, under, owner, other)
                && !self.is_spared(one, other, owner)
        })
    }

    /// Whether what this ender of the session says counts already. The key of
    /// another session of the person or of the owner needs a voter for it.
    fn is_heard_of(&self, home: Root, id: EntryId, owner: PrincipalId, other: &One) -> bool {
        let Some(Statement::Session(session)) = self.statement(home, id) else {
            return false;
        };
        other.key == session.terms.key
            || !self.proof_acceptances(other).is_empty()
            || self.votes(owner, other.key)
            || self
                .login(home, session.terms.login)
                .is_some_and(|(person, ..)| self.votes(person, other.key))
            || self.stated(home).any(|(by, statement)| {
                by.key == other.key
                    && matches!(statement, Statement::Session(same) if same.terms == session.terms)
            })
    }

    /// Whether a voter's receipt keeps the entry whatever `end` turns out to
    /// say. Its signer is no voter of the owner, that receipt did not name it,
    /// and neither did one before it that the node can read, which are all.
    fn is_spared(&self, one: &One, end: &One, owner: PrincipalId) -> bool {
        !self.votes(owner, end.key)
            && self.covering(one).iter().any(|(signed, _)| {
                self.votes(owner, signed.key)
                    && !self.back_from(signed).iter().any(|earlier| {
                        self.permitted.contains(&earlier.id)
                            && matches!(&earlier.says, Some(Content::Receipt(receipt))
                                if receipt.ends().contains(&end.id))
                    })
                    && !self.hides(one.root, |other| {
                        other.chain == signed.chain && other.number <= signed.number
                    })
            })
    }

    /// Whether an entry of this key speaks for `principal` as things are: a
    /// voter's does, and one of a session of theirs once a voter accepted it.
    fn is_heard_for(&self, principal: PrincipalId, other: &One) -> bool {
        self.votes(principal, other.key)
            || self.speaks_for(principal, other) && !self.proof_acceptances(other).is_empty()
    }

    /// Whether the entry is signed with a key whose word may end the session.
    fn is_an_ender(&self, home: Root, id: EntryId, owner: PrincipalId, other: &One) -> bool {
        let Some(Statement::Session(session)) = self.statement(home, id) else {
            return false;
        };
        self.speaks_for(owner, other)
            || self
                .login(home, session.terms.login)
                .is_some_and(|(person, ..)| self.speaks_for(person, other))
            || self.stated(home).any(|(by, statement)| {
                by.key == other.key
                    && matches!(statement, Statement::Session(same) if same.terms == session.terms)
            })
    }

    /// Whether the entry states the session again, or may.
    fn may_state_it(&self, home: Root, on: EntryId, session: &myko_entry::Session) -> bool {
        self.held(on, home).is_none_or(|on| {
            Self::is_hidden(on)
                || matches!(on.says.as_ref().and_then(states),
                    Some(Statement::Session(other)) if other.terms == session.terms)
        })
    }

    /// Whether the node holds an entry that would end the session, or may,
    /// once entries arrive that it does not hold.
    fn an_end_waits(&self, one: &One, home: Root, id: EntryId, owner: PrincipalId) -> bool {
        let Some(Statement::Session(session)) = self.statement(home, id) else {
            return false;
        };
        let ends: BTreeSet<EntryId> = self
            .ended_with(home, id)
            .into_iter()
            .map(|(on, _)| on)
            .collect();
        let waiting = || {
            self.all.values().filter(|end| {
                end.root == home && !self.permitted.contains(&end.id) && self.may_yet_link(end)
            })
        };
        waiting()
            .filter(|end| self.is_an_ender(home, id, owner, end))
            .filter(|end| self.is_heard_of(home, id, owner, end))
            .filter(|end| !self.is_spared(one, end, owner))
            .any(|end| {
                if Self::is_hidden(end) {
                    return !self.linked.contains(&end.id);
                }
                // What it names under another root counts as not held.
                let waits = !self.linked.contains(&end.id)
                    || !self.is_judged(end)
                    || self.right(end) == Right::Elsewhere;
                let Some(on) = withdraws(end) else {
                    return false;
                };
                if ends.contains(&on) {
                    return waits;
                }
                self.may_state_it(home, on, session)
                    && self.held(on, home).is_none_or(|on| {
                        self.may_yet_link(on) && (waits || !self.linked.contains(&on.id))
                    })
            })
    }

    /// Whether the node cannot read what the entry says.
    const fn is_hidden(one: &One) -> bool {
        one.says.is_none() && !one.malformed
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
                .all(|on| self.held(*on, home).is_some_and(|on| self.in_force(on)))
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
    fn signed_in(&self, home: Root, sign_in: &SignIn) -> Option<(&SignInPage, &Claimed)> {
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
                                    || self
                                        .held(removed, one.root)
                                        .is_some_and(|by| by.key == one.key))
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
                    && covers(change, grant))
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
                change.migration(&one.root).is_none()
                    && self.person(one, session, owner) == Some(change.made_for)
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
                            grant.holder == Holder::Node(change.writer) && covers(change, grant)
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

    /// Below the fork of its chain, or covered by a majority of the owner's
    /// voters, each of which speaks for the first branch it named there. What a
    /// session made is also kept by one voter that no other contradicts.
    fn counts(&self, one: &One) -> bool {
        if !self.past_a_fork(one) {
            return true;
        }
        let Some(owner) = self.owner(one.root).and_then(|owner| self.principal(owner)) else {
            return false;
        };
        self.speaking_for(one, owner) > owner.nodes.voters() / 2 || self.is_uncontested(one)
    }

    /// Whether the chain is a browser's, a voter named the entry or a later one of
    /// its branch, and no voter named an entry of a branch beside it.
    fn is_uncontested(&self, one: &One) -> bool {
        let through = |one: &One| matches!(&one.says, Some(Content::Through(_)));
        let is_browsers = self
            .permitted
            .iter()
            .filter_map(|id| self.all.get(id))
            .any(|it| it.chain == one.chain && (through(it) || made_in(it).is_some()));
        let owner = self.owner(one.root);
        let is_voters = owner.is_some_and(|owner| self.votes(owner, one.key));
        if !is_browsers || is_voters || !self.a_voter_named(one) {
            return false;
        }
        let line: Vec<EntryId> = self.back_from(one).iter().map(|before| before.id).collect();
        !self
            .receipts(one.root)
            .filter(|(signed, _)| owner.is_some_and(|owner| self.votes(owner, signed.key)))
            .filter_map(|(_, receipt)| Self::head_of(receipt, one.chain))
            .any(|head| {
                if head.number.get() < one.number {
                    self.is_split_at(one.chain, head.number.get()) && !line.contains(&head.entry)
                } else {
                    self.reaches(head, one) == Some(false)
                }
            })
    }

    /// Whether what a receipt says of the time counts. The word of a signer
    /// with no vote counts past a fork as soon as one voter spoke for it.
    fn dates(&self, signed: &One) -> bool {
        self.counts(signed)
            || self.owner(signed.root).is_some_and(|id| {
                !self.votes(id, signed.key)
                    && self
                        .principal(id)
                        .is_some_and(|owner| self.speaking_for(signed, owner) > 0)
            })
    }

    /// How many voters speak for the branch of the entry, past the fork of its
    /// chain, and name it or a later one there.
    fn speaking_for(&self, one: &One, owner: &FoundPrincipal) -> usize {
        let voters: Vec<&Member> = owner
            .nodes
            .members()
            .iter()
            .filter(|member| member.roles.votes())
            .collect();
        let line: Vec<EntryId> = self.back_from(one).iter().map(|before| before.id).collect();
        voters
            .iter()
            .filter(|voter| {
                let mut named: Vec<(u64, &ChainHead)> = self
                    .receipts(one.root)
                    .filter(|(signed, _)| signed.key == voter.key && !self.past_a_fork(signed))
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
                    // What it named before lies past the fork, on another
                    // branch than this entry.
                    if self.is_split_at(one.chain, number) && !line.contains(&head.entry) {
                        return false;
                    }
                }
                false
            })
            .count()
    }

    /// The receipts that cover the entry, with the entry each is, whether or
    /// not they count.
    fn covering(&self, one: &One) -> Vec<(&One, &Receipt)> {
        self.receipts(one.root)
            .filter(|(_, receipt)| {
                Self::head_of(receipt, one.chain)
                    .is_some_and(|head| self.reaches(head, one) == Some(true))
            })
            .collect()
    }

    /// Whether the node holds an entry in the chain of one of these signers,
    /// under this root, that it cannot read.
    fn hides(&self, root: Root, whose: impl Fn(&One) -> bool) -> bool {
        self.all.values().any(|other| {
            Self::is_hidden(other)
                && other.root == root
                && self.in_chain.contains(&other.id)
                && whose(other)
        })
    }

    fn stands(&self, one: &One) -> Plain {
        if !self.in_chain.contains(&one.id) {
            return Plain::Waiting;
        }
        let Some(owner) = self.owner(one.root) else {
            return Plain::Waiting;
        };
        // The owner speaks through a session too, once a voter accepted it.
        let voters_hide = self.hides(one.root, |other| self.is_heard_for(owner, other));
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
        if self.is_old_news(one, says) {
            return Plain::Refused;
        }
        if !self.counts(one) {
            return down(voters_hide);
        }
        if !self.in_force(one) {
            return down(voters_hide);
        }
        let mut by_voters = forked
            || Self::needs_a_voter(one)
                && self
                    .proof_acceptances(one)
                    .iter()
                    .all(|by| self.past_a_fork(by));
        let mut unread = false;
        let mut for_now = false;
        let signers_hide = self.hides(one.root, |other| {
            self.member(owner, other.key)
                .is_some_and(|member| member.roles.signs_receipts())
        });
        // What does not allow the entry, and whether each could come undone.
        let mut lapses = Vec::new();
        let rests = match says {
            Content::Change(change) => self.rests_on(one, change).unwrap_or_default(),
            Content::FinishedInSession(finished) => {
                vec![(Root::Principal(owner), finished.session)]
            }
            _ => Vec::new(),
        };
        if made_in(one).is_some() {
            let mut cuts = Cuts::default();
            self.time_cuts(one, &rests, voters_hide, &mut cuts);
            for_now |= cuts.for_now;
            lapses.extend(cuts.lapses);
        }
        for (home, under) in rests {
            let cuts = match self.statement(home, under) {
                Some(Statement::Session(session)) => {
                    let ends_hide = self.hides_an_end(one, home, owner, under);
                    unread |= ends_hide || self.an_end_waits(one, home, under, owner);
                    let hidden = (voters_hide, ends_hide);
                    self.session_leaves(one, (home, under), session, hidden)
                }
                stated => {
                    if let Some(Statement::Lending(lending)) = stated {
                        unread |=
                            self.hides(one.root, |other| self.votes(lending.lender, other.key));
                    }
                    unread |= self.a_removal_waits(one, under, owner);
                    self.leaves(one, home, under, (voters_hide, signers_hide))
                }
            };
            for_now |= cuts.for_now;
            by_voters |= cuts.by_voters;
            lapses.extend(cuts.lapses);
        }
        if !lapses.is_empty() {
            return down(lapses.iter().all(|undone| *undone));
        }
        unread |= by_voters && (voters_hide || self.a_header_waits(one.root, owner));
        let a_voter_covers = || {
            self.covering(one)
                .iter()
                .any(|(signed, _)| self.votes(owner, signed.key) && self.counts(signed))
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

    /// Whether a voter's receipt covers the entry, and its signer had not named
    /// all it takes to make the cut, there or in a receipt before it.
    fn was_finished(
        &self,
        one: &One,
        (removal, since, list): (&One, Option<&One>, Listed),
        owner: PrincipalId,
    ) -> bool {
        self.covering(one).iter().any(|(signed, _)| {
            let named = |what: &One| {
                self.back_from(signed).iter().any(|earlier| {
                    self.permitted.contains(&earlier.id)
                        && matches!(&earlier.says, Some(Content::Receipt(receipt))
                            if list.names(receipt, what.id))
                })
            };
            self.votes(owner, signed.key) && !(named(removal) && since.is_none_or(named))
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
                    && (self.is_heard_for(owner, removal)
                        || lender.is_some_and(|lender| self.votes(lender, removal.key)));
            }
            let Some(removed) = withdraws(removal) else {
                return false;
            };
            if removal.root != one.root
                || self.permitted.contains(&removal.id)
                || !self.may_yet_link(removal)
            {
                return false;
            }
            if removed == under {
                return !self.linked.contains(&removal.id)
                    && lender.map_or_else(
                        || self.is_heard_for(owner, removal),
                        |lender| self.votes(lender, removal.key),
                    );
            }
            if lender.is_none() || !self.is_heard_for(owner, removal) {
                return false;
            }
            let Some(half) = self.held(removed, one.root) else {
                return true;
            };
            let may_accept = Self::is_hidden(half)
                || matches!(half.says.as_ref().and_then(states),
                    Some(Statement::LendingAccepted(accepted)) if accepted.lending == under);
            self.speaks_for(owner, half)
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
                self.held(before, one.root).is_none_or(|it| {
                    it.chain == one.chain
                        && it.number.checked_add(1) == Some(one.number)
                        && self.may_yet_link(it)
                })
            })
    }

    /// Whether one moment lies in the time of every statement in `rests`, and
    /// a receipt says that the entry was there at it. `None` when the clock
    /// alone says so.
    fn in_time(&self, one: &One, rests: &[(Root, EntryId)]) -> Option<bool> {
        let mut times = Vec::new();
        for (home, statement) in rests {
            times.push(match self.statement(*home, *statement)? {
                Statement::Session(session) => (None, Some(session.terms.not_after)),
                Statement::ActsFor(acts) => (acts.not_before, acts.not_after),
                Statement::Grant(grant) => (grant.not_before, grant.not_after),
                Statement::Lending(lending) => (lending.not_before, lending.not_after),
                _ => (None, None),
            });
        }
        if times.iter().all(|time| *time == (None, None)) {
            return Some(true);
        }
        let in_a_session = made_in(one).is_some();
        let may_date = |signed: &One| {
            !in_a_session
                || self
                    .owner(signed.root)
                    .is_some_and(|owner| self.votes(owner, signed.key))
        };
        let early = |at: WallTime| {
            let starts = times.iter().filter_map(|(start, _)| *start);
            starts.into_iter().any(|start| at < start)
        };
        let late = |at: WallTime| {
            let ends = times.iter().filter_map(|(_, end)| *end);
            ends.into_iter().any(|end| at > end)
        };
        let dated: Vec<WallTime> = self
            .covering(one)
            .iter()
            .filter(|(signed, _)| self.dates(signed) && may_date(signed))
            .map(|(_, receipt)| receipt.time)
            .collect();
        if dated.iter().any(|time| !early(*time) && !late(*time)) {
            Some(true)
        } else if dated.iter().any(|time| late(*time)) || early(self.now) || late(self.now) {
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
