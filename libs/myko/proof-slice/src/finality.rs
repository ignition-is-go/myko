//! A removal is final: what the rules say of a set that grows.
//!
//! The other checks compare answers about one set. This one hands the
//! standing function a set that grows by one entry, and fails when an entry
//! that a removal had cut is shown again.

use std::collections::BTreeMap;

use myko_entry::{
    Content, Delivery, Durable, EntryId, Opened, Place, Removal, Removed, Statement, WallTime,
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
        _ => None,
    }
}

/// Whether a receipt may still show that `cut` was finished before `removal`:
/// the removal withdraws a lending, and names no entry of the chain of
/// `cut`.
fn may_be_finished(set: &Set<'_>, removal: &EntryId, cut: &EntryId) -> bool {
    let (Some(Statement::Removal(removal)), Some(cut)) = (statement(set, removal), set.get(cut))
    else {
        return false;
    };
    let names = |removal: &Removal| removal.last_in(&cut.header().chain()).is_some();
    let Removed::Statement(removed) = removal.removes;
    matches!(statement(set, &removed), Some(Statement::Lending(_))) && !names(&removal)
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
/// header may arrive again with its content. Lent work that a removal cut may
/// be shown again when a receipt says that it was finished: the receipt
/// arrives, or an entry it waited for. A second entry with one number that no
/// receipt waited for shows nothing again.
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
