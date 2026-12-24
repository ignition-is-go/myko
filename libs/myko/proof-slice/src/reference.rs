//! The level of a package, worked out plainly from what a node holds.
//!
//! It shares no code with the node's own index. A test compares the two after
//! every delivery and after every restart.
//!
//! It takes which entries stand from the standing function of `myko-node`,
//! applied to the same entries. It reads no shelf, so it is a function of the
//! set of entries and of nothing else.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{
    Authority, CONTROL, ChainId, Change, Content, Control, Delivery, Edit, EntryId, Height, Opened,
    PublicKey, Root, Sequence, Subject, TypeName, WallTime,
};
use myko_journal::{Journal, JournalError, Record};
use myko_node::{Alternate, Shown, Standing, Verdict, standing};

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
/// names, among the entries that the standing function permits and that are
/// held with their content. Whether a permitted entry is in force plays no
/// part, so a decision whose carrier forked counts. The clock decides force
/// and never permission, so the function is asked at time zero.
#[must_use]
pub fn level(held: &[Record], root: &Root, package: &str) -> Option<u32> {
    let stands = standing(held.iter().map(Record::durable), WallTime(0));
    held.iter()
        .filter(|record| {
            stands
                .get(&record.header().id())
                .is_some_and(Standing::is_permitted)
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

/// One subject as this file reads it: its root, its type at major 0, and
/// itself.
pub type Of = (Root, TypeName, Subject);

/// What every field of every subject shows, worked out from all of `held`.
///
/// It follows the rule and nothing else: a change that names another for a field takes
/// its place there, a removal does so in every field, and what is left is
/// shown. A subject that a migration wrote in is left out, and so is one that
/// is an edge or a control type.
#[must_use]
pub fn shown(held: &[Record], now: WallTime) -> BTreeMap<Of, BTreeMap<String, Shown>> {
    let stands = standing(held.iter().map(Record::durable), now);
    let mut roots = BTreeMap::new();
    for record in held {
        if let Some((_, root)) = record.header().opening() {
            roots.insert(record.header().chain(), root);
        }
    }
    let mut subjects: BTreeMap<Of, Option<Vec<(EntryId, Change)>>> = BTreeMap::new();
    for record in held {
        let id = record.header().id();
        let (Some(root), Delivery::Full(entry)) =
            (roots.get(&record.header().chain()), record.delivery())
        else {
            continue;
        };
        let accepted = stands
            .get(&id)
            .is_some_and(|standing| standing.verdict == Verdict::Accepted);
        let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
            continue;
        };
        if !accepted
            || &*change.ty.package == CONTROL
            || !matches!(change.subject, Subject::Entity(_))
        {
            continue;
        }
        let ty = TypeName {
            major: 0,
            ..change.ty.clone()
        };
        let changes = subjects
            .entry((*root, ty, change.subject.clone()))
            .or_insert_with(|| Some(Vec::new()));
        if change.migration(root).is_some() {
            *changes = None;
        } else if let Some(changes) = changes {
            changes.push((id, *change));
        }
    }
    subjects
        .into_iter()
        .filter_map(|(of, changes)| {
            let level = level(held, &of.0, &of.1.package)?;
            let fields = fields_of(&changes?, level);
            Some((of, fields))
        })
        .collect()
}

fn fields_of(changes: &[(EntryId, Change)], level: u32) -> BTreeMap<String, Shown> {
    let below: Vec<_> = changes
        .iter()
        .filter(|(_, change)| change.ty.major <= level)
        .collect();
    if below.is_empty() {
        return BTreeMap::new();
    }
    let mut names = BTreeSet::new();
    for (_, change) in changes {
        if let Edit::Fields(edits) = &change.edit {
            names.extend(edits.edits().iter().map(|edit| edit.field.to_string()));
        }
    }
    let show = |field: &String| {
        let mut current: Vec<Alternate> = below
            .iter()
            .filter_map(|(id, change)| {
                let (value, height) = written(change, field)?;
                let replaced = below
                    .iter()
                    .any(|(_, by)| by.ty.major >= change.ty.major && replaces(by, id, field));
                (!replaced).then_some(Alternate {
                    value,
                    height,
                    entry: *id,
                    major: change.ty.major,
                })
            })
            .collect();
        current.sort_by_key(|one| Reverse((one.height, one.entry)));
        let mut told: Vec<Alternate> = Vec::new();
        for one in current {
            let same = |other: &Alternate| {
                other.value == one.value && (one.value.is_none() || other.major == one.major)
            };
            if !told.iter().any(same) {
                told.push(one);
            }
        }
        match told.as_slice() {
            [
                Alternate {
                    value: Some(value),
                    major,
                    ..
                },
            ] if *major < level => Shown::Older {
                value: value.clone(),
                major: *major,
            },
            [
                Alternate {
                    value: Some(value), ..
                },
            ] => Shown::Value(value.clone()),
            [] | [_] => Shown::Absent,
            _ => Shown::Collision(told),
        }
    };
    names
        .iter()
        .map(|name| (name.clone(), show(name)))
        .collect()
}

/// The value and the height that `change` states in `field`.
fn written(change: &Change, field: &str) -> Option<(Option<Vec<u8>>, Height)> {
    match &change.edit {
        Edit::Remove(seen) => Some((None, seen.height())),
        Edit::Fields(edits) => {
            let edit = edits.edits().iter().find(|edit| &*edit.field == field)?;
            let value = edit.value.as_ref().map(|value| value.as_bytes().to_vec());
            Some((value, edit.seen.height()))
        }
    }
}

fn replaces(by: &Change, id: &EntryId, field: &str) -> bool {
    match &by.edit {
        Edit::Remove(seen) => seen.entries().contains(id),
        Edit::Fields(edits) => edits
            .edits()
            .iter()
            .any(|edit| &*edit.field == field && edit.seen.entries().contains(id)),
    }
}
