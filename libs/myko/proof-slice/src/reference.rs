//! The level of a package, worked out plainly from what a node holds.
//!
//! It shares no code with the node's own index. A test compares the two after
//! every delivery and after every restart.

use myko_entry::{
    ActsBy, Authority, ChainId, Content, Control, Delivery, FoundPrincipal, ListVersion, Opened,
    PublicKey, Root, Sequence,
};
use myko_journal::{Journal, JournalError, Record, Shelf};

/// Everything `journal` holds of every chain up to its first gap. What is
/// past a gap is in quarantine.
pub fn held(journal: &impl Journal) -> Result<Vec<Record>, JournalError> {
    let mut held = Vec::new();
    for chain in journal.chains()? {
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let records = journal.at(&chain, number)?;
            if records.is_empty() {
                break;
            }
            held.extend(records);
            at = number.next();
        }
    }
    Ok(held)
}

/// The level of `package` under `root`, as a function of `held` and the shelf
/// each entry is on.
///
/// It is the greatest major that the root's founding or a level decision
/// names. An entry in quarantine or without its content says nothing. The
/// others count when the founding of the root's owner allows them: a founding
/// signed by one of the owner's nodes, and a decision of one of them that a
/// majority of the owner's voters signed. The shelf plays no other part, so a
/// decision whose carrier forked counts.
#[must_use]
pub fn level(held: &[Record], root: &Root, package: &str) -> Option<u32> {
    let said: Vec<(&Record, Content)> = held
        .iter()
        .filter(|record| record.shelf != Shelf::Quarantined)
        .filter_map(|record| {
            let Delivery::Full(entry) = record.delivery() else {
                return None;
            };
            match entry.open() {
                Ok(Opened::Content(content)) => Some((record, content)),
                _ => None,
            }
        })
        .collect();
    let founding = |of: &Root| {
        said.iter()
            .find(|(record, _)| record.header().founds() == Some(*of))
            .map(|(_, content)| content)
    };
    let owner = match root {
        Root::Principal(id) => *id,
        Root::Thing(_) => match founding(root)? {
            Content::FoundThing(founding) => founding.owner,
            _ => return None,
        },
    };
    let Content::FoundPrincipal(FoundPrincipal { nodes, .. }) = founding(&Root::Principal(owner))?
    else {
        return None;
    };
    said.iter()
        .filter_map(|(record, content)| {
            let (key, under) = opening(held, &record.header().chain())?;
            if under != *root {
                return None;
            }
            match content {
                Content::FoundThing(founding) => (&*founding.ty.package == package
                    && nodes.members().iter().any(|member| member.key == key))
                .then_some(founding.ty.major),
                Content::Change(change) => {
                    let Authority::Strict(decision) = &change.authority else {
                        return None;
                    };
                    let Ok(Some(Control::Levels(majors))) = Control::of(change) else {
                        return None;
                    };
                    let ballot = change.ballot(owner, *root, decision.record, decision.list);
                    (change.made_for == owner
                        && change.by == ActsBy::Designation(ListVersion::FIRST)
                        && decision.list == ListVersion::FIRST
                        && nodes
                            .member(&change.writer)
                            .is_some_and(|member| member.key == key)
                        && nodes.verify_majority(&ballot, decision.votes()).is_ok())
                    .then(|| majors.get().get(package).copied())
                    .flatten()
                }
                _ => None,
            }
        })
        .max()
}

/// The key and the root of a chain, from its first entry.
fn opening(held: &[Record], chain: &ChainId) -> Option<(PublicKey, Root)> {
    held.iter()
        .filter(|record| record.header().chain() == *chain)
        .find_map(|record| record.header().opening())
}
