//! A removal is final: what the rules say of a set that grows.
//!
//! The other checks compare answers about one set. This one hands the
//! standing function a set that grows by one entry, and fails when an entry
//! that a removal had cut is shown again.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, ChainId, Content, Delivery, Durable, EntryId, Opened, Place, Removed, Root, Statement,
    WallTime,
};
use myko_node::{Lapse, Verdict, standing};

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
/// It may unless a voter of the owner made the cut. A lender that names no
/// entry of the chain of `cut` leaves finished work, whoever it is.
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
    let by_a_voter = set
        .values()
        .filter_map(|entry| entry.header().opening())
        .any(|(_, root)| voters(set, root).contains(&removing.header().chain()));
    let withdrawn = statement(set, &removed);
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
    !by_a_voter
        || matches!(withdrawn, Some(Statement::Lending(_))) && !names
        || matches!(withdrawn, Some(Statement::IssuerKeys(_))) && other_keys()
}

/// Whether a receipt names `entry`, or an entry that links back to it. The
/// receipt then says more once `entry` is held.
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
            receipt.heads().iter().any(|head| links_back(head.entry))
        }
        _ => false,
    })
}

/// The entries that a removal cut at some point of `arrivals` and that are
/// shown at a later one, with what they were told each time.
///
/// `arrivals` are the entries a node takes, in order. One that arrives as a
/// header may arrive again with its content. Work that somebody other than a
/// voter of the owner cut may be shown again when a receipt says that it was
/// finished: the receipt arrives, or an entry it waited for. A second entry
/// with one number that no receipt waited for shows nothing again.
#[must_use]
pub fn given_back(arrivals: &[Durable], now: WallTime) -> Vec<String> {
    let mut set = Set::new();
    let mut cut: BTreeMap<EntryId, EntryId> = BTreeMap::new();
    let mut found = Vec::new();
    for arrival in arrivals {
        let id = arrival.header().id();
        let forks = set.values().any(|kept| {
            kept.header().id() != id
                && kept.header().chain() == arrival.header().chain()
                && kept.number() == arrival.number()
        });
        set.insert(id, arrival);
        for (entry, stands) in standing(set.values().copied(), now) {
            match &stands.verdict {
                Verdict::NotInForce(Lapse::Removed { removal, .. }) => {
                    cut.insert(entry, *removal);
                }
                Verdict::Accepted => {
                    if let Some(removal) = cut.remove(&entry)
                        && (!may_be_finished(&set, &removal, &entry)
                            || forks && !a_receipt_waited_for(&set, &id))
                    {
                        found.push(format!("{id} brings back {entry}, which {removal} cut"));
                    }
                }
                _ => {}
            }
        }
    }
    found
}
