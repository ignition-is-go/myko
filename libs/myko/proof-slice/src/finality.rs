//! A removal is final: what the rules say of a set that grows.
//!
//! The other checks compare answers about one set. This one hands the
//! standing function a set that grows by one entry, and fails when an entry
//! that a removal had cut is shown again.

use std::collections::BTreeMap;

use myko_entry::{
    ChainId, Content, Delivery, Durable, EntryId, Opened, Removal, Removed, Sequence, Statement,
    WallTime,
};
use myko_node::{Lapse, Verdict, standing};

fn statement(set: &BTreeMap<EntryId, &Durable>, id: &EntryId) -> Option<Statement> {
    let Delivery::Full(entry) = set.get(id)?.delivery() else {
        return None;
    };
    match entry.open() {
        Ok(Opened::Content(Content::Statement(statement))) => Some(*statement),
        _ => None,
    }
}

/// Whether a receipt may still show that `cut` was finished before `removal`:
/// the removal withdraws a lending, and names no entry of the chain of
/// `cut`.
fn may_be_finished(set: &BTreeMap<EntryId, &Durable>, removal: &EntryId, cut: &EntryId) -> bool {
    let (Some(Statement::Removal(removal)), Some(cut)) = (statement(set, removal), set.get(cut))
    else {
        return false;
    };
    let names = |removal: &Removal| removal.last_in(&cut.header().chain()).is_some();
    let Removed::Statement(removed) = removal.removes;
    matches!(statement(set, &removed), Some(Statement::Lending(_))) && !names(&removal)
}

/// The entries that a removal cut at some point of `arrivals` and that are
/// shown at a later one, with what they were told each time.
///
/// `arrivals` are the entries a node takes, in order. One that arrives as a
/// header may arrive again with its content. A receipt may show that lent work
/// was finished, once the head it names is held. A second entry with one
/// number shows it only when it is that head, in the chain of the work.
#[must_use]
pub fn given_back(arrivals: &[Durable], now: WallTime) -> Vec<String> {
    let mut set: BTreeMap<EntryId, &Durable> = BTreeMap::new();
    let mut cut: BTreeMap<EntryId, EntryId> = BTreeMap::new();
    let mut found = Vec::new();
    for arrival in arrivals {
        let id = arrival.header().id();
        let place = |of: &Durable| -> (ChainId, Sequence) { (of.header().chain(), of.number()) };
        let forks = set
            .values()
            .any(|kept| kept.header().id() != id && place(kept) == place(arrival));
        set.insert(id, arrival);
        let is_of_its_chain = |cut: &EntryId| {
            set.get(cut)
                .is_some_and(|cut| cut.header().chain() == arrival.header().chain())
        };
        for (entry, stands) in standing(set.values().copied(), now) {
            match &stands.verdict {
                Verdict::NotInForce(Lapse::Removed { removal, .. }) => {
                    cut.insert(entry, *removal);
                }
                Verdict::Accepted => {
                    if let Some(removal) = cut.remove(&entry)
                        && (forks && !is_of_its_chain(&entry)
                            || !may_be_finished(&set, &removal, &entry))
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
