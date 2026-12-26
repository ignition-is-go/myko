//! A removal is final: what the rules say of a set that grows.
//!
//! The other checks compare answers about one set. This one hands the
//! standing function a set that grows by one entry. It fails when an entry
//! that a removal had cut is shown again, and when a settled answer changes
//! for no reason that the rules give.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, ChainId, Content, Delivery, Durable, EntryId, Opened, Place, PublicKey, Removed, Root,
    Statement, WallTime,
};
use myko_node::{Lapse, Refusal, Standing, Verdict, standing};
use myko_sign_in::token::unexpected_claim;

type Set<'a> = BTreeMap<EntryId, &'a Durable>;

fn content(entry: &Durable) -> Option<Content> {
    let Delivery::Full(entry) = entry.delivery() else {
        return None;
    };
    match entry.open() {
        Ok(Opened::Content(content)) => Some(content),
        _ => None,
    }
}

fn statement(set: &Set<'_>, id: &EntryId) -> Option<Statement> {
    match content(set.get(id)?)? {
        Content::Statement(statement) => Some(*statement),
        Content::Through(through) => Some(through.statement),
        _ => None,
    }
}

/// The chains of the voters of whoever owns `root`.
fn voters(set: &Set<'_>, root: Root) -> BTreeSet<ChainId> {
    let founding = |of: Root| {
        set.values()
            .filter(|entry| entry.header().founds() == Some(of))
            .find_map(|entry| content(entry))
    };
    let owner = match root {
        Root::Principal(owner) => Some(owner),
        Root::Thing(_) => match founding(root) {
            Some(Content::FoundThing(founding)) => Some(founding.owner),
            _ => None,
        },
    };
    match owner.and_then(|owner| founding(Root::Principal(owner))) {
        Some(Content::FoundPrincipal(founding)) => founding
            .nodes
            .members()
            .iter()
            .filter(|member| member.roles.votes())
            .map(|member| ChainId::of(&member.key, &root))
            .collect(),
        _ => BTreeSet::new(),
    }
}

/// Whether a receipt may still show that `cut` was finished before `removal`.
///
/// It may when the removal names no entry of the chain of `cut`. It may
/// whatever the removal names, unless a voter of the owner signed it, or a
/// node that withdraws what it lent.
///
/// A voter that withdrew a provider's keys did not make the cut when the
/// session names other keys. Whoever stated the session again did.
fn may_be_finished(set: &Set<'_>, removal: &EntryId, cut: &EntryId) -> bool {
    let (Some(Statement::Removal(removed)), Some(removing), Some(entry)) =
        (statement(set, removal), set.get(removal), set.get(cut))
    else {
        return false;
    };
    let names = removed.last_in(&entry.header().chain()).is_some();
    let Removed::Statement(removed) = removed.removes;
    let by_a_voter = || {
        set.values()
            .filter_map(|entry| entry.header().opening())
            .any(|(_, root)| voters(set, root).contains(&removing.header().chain()))
    };
    let withdrawn = statement(set, &removed);
    let by_a_lender = matches!(withdrawn, Some(Statement::Lending(_)))
        && matches!(content(removing), Some(Content::Statement(_)));
    let other_keys = || match content(entry) {
        Some(Content::Change(change)) => match change.by {
            ActsBy::Session { session, .. } => matches!(
                statement(set, &session),
                Some(Statement::Session(session)) if session.keys != removed
            ),
            _ => false,
        },
        _ => false,
    };
    !names
        || !by_a_lender && !by_a_voter()
        || matches!(withdrawn, Some(Statement::IssuerKeys(_))) && other_keys()
}

/// Whether a receipt comes after `entry` in its chain, or names it or an entry
/// that links back to it. The receipt then says more once `entry` is held.
fn a_receipt_waited_for(set: &Set<'_>, entry: &EntryId) -> bool {
    let links_back = |head: EntryId| {
        std::iter::successors(Some(head), |at| {
            match &set.get(at)?.header().fields().place {
                Place::Next(link) => Some(link.previous()),
                Place::First { .. } | Place::Transient { .. } => None,
            }
        })
        .any(|at| at == *entry)
    };
    set.values().any(|kept| match content(kept) {
        Some(Content::Receipt(receipt)) => {
            links_back(kept.header().id())
                || receipt.heads().iter().any(|head| links_back(head.entry))
        }
        _ => false,
    })
}

/// The chains whose fork can hold `entry` back: its own, that of the
/// statement it is written under, and those of the acceptances of that one.
///
/// A change or a finish made in a session rests on every chain of the session's key, on
/// what the session rests on, and on whoever accepted the proof of any of it.
fn rests_on_chains(set: &Set<'_>, entry: &EntryId) -> BTreeSet<ChainId> {
    let Some(kept) = set.get(entry) else {
        return BTreeSet::new();
    };
    let mut on = BTreeSet::from([*entry]);
    let mut key = None;
    let session = match content(kept) {
        Some(Content::Change(change)) => match change.by {
            ActsBy::Designation(_) => None,
            ActsBy::Statement(under) | ActsBy::Grant { grant: under, .. } => {
                on.insert(under);
                None
            }
            ActsBy::Session { session, grant, .. } => {
                on.extend(grant);
                Some(session)
            }
        },
        Some(Content::FinishedInSession(finished)) => Some(finished.session),
        _ => None,
    };
    if let Some(session) = session {
        on.insert(session);
        if let Some(Statement::Session(session)) = statement(set, &session) {
            on.extend([session.terms.page, session.terms.login, session.keys]);
            key = Some(session.terms.key);
        }
    }
    let speaks_for_one = |id: &EntryId| match statement(set, id) {
        Some(Statement::LendingAccepted(accepted)) => on.contains(&accepted.lending),
        Some(Statement::ProofAccepted(accepted)) => on.contains(&accepted.entry),
        _ => false,
    };
    let of_the_key = set
        .values()
        .filter_map(|kept| kept.header().opening())
        .filter(|(by, _)| Some(*by) == key)
        .map(|(key, root)| ChainId::of(&key, &root));
    set.iter()
        .filter(|(id, _)| on.contains(*id) || speaks_for_one(id))
        .map(|(_, kept)| kept.header().chain())
        .chain(of_the_key)
        .collect()
}

/// Whether two kept entries of `chain` share a number.
fn is_forked(set: &Set<'_>, chain: &ChainId) -> bool {
    let mut numbers = BTreeSet::new();
    set.values()
        .filter(|kept| kept.header().chain() == *chain)
        .any(|kept| !numbers.insert(kept.number()))
}

/// What a set that grew showed.
#[derive(Debug, Default)]
pub struct Grown {
    /// What broke the rules of this module.
    pub wrong: Vec<String>,
    /// How often a settled answer changed, by what arrived.
    pub changed: BTreeMap<&'static str, u64>,
}

/// Why a settled entry that the last arrival took back may be taken back.
/// `None` when the rules give no reason.
fn reason(
    set: &Set<'_>,
    arrival: &Durable,
    forks: bool,
    entry: &EntryId,
    now: &Standing,
) -> Option<&'static str> {
    let id = arrival.header().id();
    if matches!(&now.verdict, Verdict::NotInForce(Lapse::Removed { removal, .. }) if *removal == id)
    {
        return Some("a removal");
    }
    if let Verdict::NotInForce(Lapse::Removed { removal, .. }) = &now.verdict {
        if accepted_with(set, arrival).contains(removal) {
            return Some("a voter that accepted the proof of a removal");
        }
        if matches!(statement(set, &id), Some(Statement::Session(_))) {
            return Some("a session stated again, under keys that were withdrawn");
        }
    }
    // Another copy of the version shows the same value, and only until the
    // later version does.
    if now.verdict == Verdict::Refused(Refusal::StaleRecordVersion) {
        return Some("a later version, beside an earlier copy of this one");
    }
    let chain = arrival.header().chain();
    let chains = rests_on_chains(set, entry);
    // One voter held a branch of a browser, and the word of another that
    // confirmed a second branch arrives, or what that word waited for. Then the
    // majority decides.
    let names = |of: &ChainId| {
        said_with(set, arrival)
            .filter_map(|said| content(set.get(&said)?))
            .any(|said| matches!(said, Content::Receipt(said) if said.head_in(of).is_some()))
    };
    if votes(set, &chain)
        && matches!(now.verdict, Verdict::Forked(_) | Verdict::Held)
        && set.get(entry).is_some_and(|entry| {
            let of = entry.header().chain();
            is_forked(set, &of) && names(&of)
        })
    {
        return Some("a voter that confirmed the other branch of a browser");
    }
    // Both branches lay here, and nobody could tell that they are in the chain
    // before the arrival closed the gap in front of them.
    let bares_a_fork = || {
        let waited: BTreeSet<EntryId> =
            said_with(set, arrival).filter(|said| *said != id).collect();
        let numbers: BTreeSet<_> = waited
            .iter()
            .filter_map(|id| Some(set.get(id)?.number()))
            .collect();
        numbers.len() < waited.len()
    };
    if !forks {
        return (chains.contains(&chain) && bares_a_fork())
            .then_some("a fork of a chain it rests on, whose gap is closed now");
    }
    if chains.contains(&chain) {
        Some("a fork of a chain it rests on")
    } else if chains.iter().any(|chain| is_forked(set, chain)) {
        // The entry is past a fork, and stood by the word of this signer.
        Some("a fork of the chain of a voter whose word held it")
    } else if signed_a_receipt(set, &chain)
        && (now.verdict == Verdict::Accepted
            || matches!(
                now.verdict,
                Verdict::NotInForce(Lapse::Expired { .. } | Lapse::NotYet { .. })
            ))
    {
        Some(if votes(set, &chain) {
            "a fork of the chain of a voter that dated it"
        } else {
            "a fork of the chain of a signer with no vote that dated it"
        })
    } else {
        None
    }
}

/// Whether the key of `chain` has a vote on some list in the set.
fn votes(set: &Set<'_>, chain: &ChainId) -> bool {
    let key = set
        .values()
        .filter(|kept| kept.header().chain() == *chain)
        .find_map(|kept| kept.header().opening())
        .map(|(key, _)| key);
    set.values().any(|kept| match content(kept) {
        Some(Content::FoundPrincipal(founding)) => founding
            .nodes
            .members()
            .iter()
            .any(|member| Some(member.key) == key && member.roles.votes()),
        _ => false,
    })
}

fn signed_a_receipt(set: &Set<'_>, chain: &ChainId) -> bool {
    set.values().any(|kept| {
        kept.header().chain() == *chain && matches!(content(kept), Some(Content::Receipt(_)))
    })
}

/// The entries whose proof the arrival accepts, or an entry of its chain that
/// waited for it. A later entry of a chain says nothing before the arrival
/// closes the gap.
fn accepted_with(set: &Set<'_>, arrival: &Durable) -> BTreeSet<EntryId> {
    said_with(set, arrival)
        .filter_map(|last| match statement(set, &last) {
            Some(Statement::ProofAccepted(accepted)) => Some(accepted.entry),
            _ => None,
        })
        .collect()
}

/// The arrival, and what of its chain waited for it.
fn said_with<'a>(set: &'a Set<'_>, arrival: &Durable) -> impl Iterator<Item = EntryId> + use<'a> {
    let id = arrival.header().id();
    let chain = arrival.header().chain();
    let waited = move |last: &EntryId| {
        std::iter::successors(Some(*last), |at| {
            match &set.get(at)?.header().fields().place {
                Place::Next(link) => Some(link.previous()),
                Place::First { .. } | Place::Transient { .. } => None,
            }
        })
        .any(|at| at == id)
    };
    set.iter()
        .filter(move |(last, kept)| kept.header().chain() == chain && waited(last))
        .map(|(last, _)| *last)
}

/// Whether a token in the entry carries a claim that is not allowed, or is no
/// token. Whoever receives the entry keeps its header alone.
fn says_too_much(entry: &Durable) -> bool {
    let token = match content(entry) {
        Some(Content::Statement(statement)) => match *statement {
            Statement::Session(session) => Some(session.token),
            _ => None,
        },
        Some(Content::Through(through)) => through.proof.map(|proof| proof.token),
        Some(Content::Change(change)) => match change.by {
            ActsBy::Session { proof, .. } => proof.map(|proof| proof.token),
            _ => None,
        },
        _ => None,
    };
    token.is_some_and(|token| !matches!(unexpected_claim(&token), Ok(None)))
}

/// Whether `key` signed the entry `id`, under any root that the set knows.
fn signs(set: &Set<'_>, key: &PublicKey, id: &EntryId) -> bool {
    let Some(entry) = set.get(id) else {
        return false;
    };
    set.values()
        .filter_map(|one| one.header().founds())
        .any(|root| entry.header().chain() == ChainId::of(key, &root))
}

/// Why a settled entry that is still shown may be less sure after an arrival.
/// `opened` gives the keys of the sessions that the arrival made permitted: it
/// states one, or it is what one that was held had waited for.
fn doubt(
    set: &Set<'_>,
    arrival: &Durable,
    stands: &Standing,
    opened: &BTreeSet<PublicKey>,
) -> Option<&'static str> {
    if says_too_much(arrival) {
        return Some("still shown, beside a header");
    }
    if accepted_with(set, arrival)
        .iter()
        .any(|entry| matches!(statement(set, entry), Some(Statement::Removal(_))))
    {
        return Some("still shown, beside a removal whose proof is accepted now");
    }
    // A voter accepted an entry that is a header here. It may be a removal.
    if let Some(lacked) = &stands.lacks
        && set.get(lacked).is_some_and(|lacked| {
            matches!(lacked.delivery(), Delivery::Withheld(_)) || says_too_much(lacked)
        })
        && accepted_with(set, arrival).contains(lacked)
    {
        return Some("still shown, beside a header that a voter accepted now");
    }
    // A header lay here, and now its signer has a session. So it may speak for
    // the person of that session.
    if let Some(lacked) = &stands.lacks
        && opened.iter().any(|key| signs(set, key, lacked))
    {
        return Some("still shown, beside a header of a session that holds now");
    }
    // Without the founding of a session's person nobody could tell that this
    // header is by a node of theirs.
    if let (Some(lacked), Some(Content::FoundPrincipal(founding))) =
        (&stands.lacks, content(arrival))
        && set
            .get(lacked)
            .is_some_and(|lacked| matches!(lacked.delivery(), Delivery::Withheld(_)))
        && founding
            .nodes
            .members()
            .iter()
            .any(|member| signs(set, &member.key, lacked))
    {
        return Some("still shown, beside a header by a person who is known now");
    }
    let is_garbage = matches!(arrival.delivery(), Delivery::Full(entry) if entry.open().is_err());
    match (arrival.delivery(), content(arrival)) {
        (Delivery::Withheld(_), _) => Some("still shown, beside a header"),
        (_, None) if !is_garbage => Some("still shown, beside content this build does not read"),
        (_, Some(Content::Statement(statement))) if matches!(*statement, Statement::Removal(_)) => {
            Some("still shown, beside a removal that lacks an entry")
        }
        (_, Some(Content::Through(through)))
            if matches!(through.statement, Statement::Removal(_)) =>
        {
            Some("still shown, beside a removal that lacks an entry")
        }
        _ => None,
    }
}

/// The arrivals in the order a node takes them. A node keeps no entry of a
/// chain before the first entry of that chain, since it has no key to check it
/// with. Its sender hands it over again, here right after that first entry.
/// Without this a removal would seem to be held, and to say nothing, until an
/// entry that is no removal opened its chain.
fn as_a_node_takes_them(arrivals: &[Durable]) -> Vec<&Durable> {
    let mut taken = Vec::new();
    let mut opened = BTreeSet::new();
    let mut early: BTreeMap<ChainId, Vec<&Durable>> = BTreeMap::new();
    for arrival in arrivals {
        let chain = arrival.header().chain();
        let opens = arrival.header().opening().is_some();
        if !opens && !opened.contains(&chain) {
            early.entry(chain).or_default().push(arrival);
            continue;
        }
        taken.push(arrival);
        if opens && opened.insert(chain) {
            taken.extend(early.remove(&chain).into_iter().flatten());
        }
    }
    taken
}

/// The entries that a fork does not hold back, though it holds back the one
/// before. Two branches of one chain stand in part then.
fn past_a_gap(set: &Set<'_>, stands: &BTreeMap<EntryId, Standing>) -> Vec<EntryId> {
    let verdict = |id: &EntryId| stands.get(id).map(|standing| &standing.verdict);
    set.iter()
        .filter(|(id, _)| {
            matches!(
                verdict(id),
                Some(Verdict::Accepted | Verdict::Withheld | Verdict::NotInForce(_))
            )
        })
        .filter(|(_, kept)| match &kept.header().fields().place {
            Place::Next(link) => matches!(
                verdict(&link.previous()),
                Some(Verdict::Forked(_) | Verdict::Held)
            ),
            Place::First { .. } | Place::Transient { .. } => false,
        })
        .map(|(id, _)| *id)
        .collect()
}

/// Grows a set by `arrivals`, in order, and reads each answer at each step.
/// One that arrives as a header may arrive again with its content.
///
/// An entry that a removal cut is shown again only when a receipt says that
/// it was finished: the receipt arrives, or an entry it waited for. Any
/// other second entry with one number shows nothing again.
///
/// At most one branch of a chain stands, whole from its fork on.
///
/// A settled entry is taken back only when a removal arrives, or a second
/// entry with one number in a chain that it rests on: its own, that of a
/// statement it needs, or that of a signer whose receipt it needs. The word of
/// a second voter takes back an entry of a browser when it confirms another
/// branch. A copy of a strict version is taken back as well, once a later
/// version and an earlier copy are known.
#[must_use]
pub fn grow(arrivals: &[Durable], now: WallTime) -> Grown {
    let mut set = Set::new();
    let mut cut: BTreeMap<EntryId, EntryId> = BTreeMap::new();
    let mut settled: BTreeSet<EntryId> = BTreeSet::new();
    let mut sessions: BTreeSet<EntryId> = BTreeSet::new();
    let mut grown = Grown::default();
    for arrival in as_a_node_takes_them(arrivals) {
        let id = arrival.header().id();
        let forks = set.values().any(|kept| {
            kept.header().id() != id
                && kept.header().chain() == arrival.header().chain()
                && kept.number() == arrival.number()
        });
        let says_receipt = matches!(content(arrival), Some(Content::Receipt(_)));
        set.insert(id, arrival);
        let all: BTreeMap<EntryId, Standing> =
            standing(set.values().copied(), now).into_iter().collect();
        let opened: BTreeSet<PublicKey> = all
            .iter()
            .filter(|(_, stands)| stands.verdict == Verdict::Accepted)
            .filter_map(|(id, _)| match statement(&set, id)? {
                Statement::Session(session) => Some((*id, session.terms.key)),
                _ => None,
            })
            .filter(|(id, _)| sessions.insert(*id))
            .map(|(_, key)| key)
            .collect();
        for entry in past_a_gap(&set, &all) {
            grown
                .wrong
                .push(format!("{entry} stands past one that a fork holds"));
        }
        for (entry, stands) in all {
            match &stands.verdict {
                Verdict::NotInForce(Lapse::Removed { removal, .. }) => {
                    cut.insert(entry, *removal);
                }
                // It is still cut. The fork of the session's key is given first,
                // and hides the removal of a right of the session.
                Verdict::NotInForce(Lapse::KeyForked { .. }) => {}
                // Of other two lapses the removal is the one that is given. So
                // one that is given another says that no removal cuts it now.
                Verdict::Accepted | Verdict::NotInForce(_) => {
                    if let Some(removal) = cut.remove(&entry)
                        && (!may_be_finished(&set, &removal, &entry)
                            || forks && !says_receipt && !a_receipt_waited_for(&set, &id))
                    {
                        grown
                            .wrong
                            .push(format!("{id} brings back {entry}, which {removal} cut"));
                    }
                }
                _ => {}
            }
            if stands.is_settled() {
                settled.insert(entry);
            } else if settled.remove(&entry) {
                let shown = stands.verdict == Verdict::Accepted;
                let why = shown
                    .then(|| doubt(&set, arrival, &stands, &opened))
                    .flatten()
                    .or_else(|| reason(&set, arrival, forks, &entry, &stands));
                if let Some(why) = why {
                    let seen = grown.changed.entry(why).or_default();
                    *seen = seen.saturating_add(1);
                } else {
                    grown
                        .wrong
                        .push(format!("{id} takes back {entry}: {stands:?}"));
                }
            }
        }
    }
    grown
}
