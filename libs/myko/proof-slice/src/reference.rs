//! The level of a package, worked out plainly from what a node holds.
//!
//! It shares no code with the node's own index. A test compares the two after
//! every delivery and after every restart.
//!
//! It takes which entries stand from the standing function of `myko-node`,
//! applied to the same entries. It reads no shelf, so it is a function of the
//! set of entries and of nothing else.

use myko_entry::{
    Authority, ChainId, Content, Control, Delivery, Opened, PublicKey, Root, Sequence, WallTime,
};
use myko_journal::{Journal, JournalError, Record, Shelf};
use myko_node::standing;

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

/// The level of `package` under `root`, as a function of the entries in
/// `held`. The shelf of each is not read.
///
/// It is the greatest major that the root's founding or a level decision
/// names, among the entries that the standing function admits and that are
/// held with their content. Whether an admitted entry is in force plays no
/// part, so a decision whose carrier forked counts. The clock decides force
/// and never admission, so the function is asked at time zero.
#[must_use]
pub fn level(held: &[Record], root: &Root, package: &str) -> Option<u32> {
    let stands = standing(held.iter().map(Record::durable), WallTime(0));
    held.iter()
        .filter(|record| {
            stands
                .get(&record.header().id())
                .is_some_and(|standing| standing.shelf() != Shelf::Quarantined)
        })
        .filter(|record| {
            opening(held, &record.header().chain()).is_some_and(|(_, under)| under == *root)
        })
        .filter_map(|record| {
            let Delivery::Full(entry) = record.delivery() else {
                return None;
            };
            match entry.open() {
                Ok(Opened::Content(Content::FoundThing(founding))) => {
                    (&*founding.ty.package == package).then_some(founding.ty.major)
                }
                Ok(Opened::Content(Content::Change(change))) => {
                    let Authority::Strict(_) = &change.authority else {
                        return None;
                    };
                    let Ok(Some(Control::Levels(majors))) = Control::of(&change) else {
                        return None;
                    };
                    majors.get().get(package).copied()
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
