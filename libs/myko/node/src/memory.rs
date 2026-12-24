//! What a node keeps in memory, and how a start finds it again.
//!
//! The standing of every entry and the state of every subject are functions
//! of the entries in the journal. A node could make both again from all of
//! them, and [`read_all`] does. Most entries are settled, though: an accepted
//! change that only a fork or the end of its statement can take back, whose
//! every value was replaced. The node leaves those on the disk.
//!
//! The journal keeps a note of what stayed in memory, by id alone. A start
//! reads those entries, checks each against its id, and judges them again
//! with the clock as it is now. So a note never says what an entry says or
//! what is shown. It only says which entries need not be read.
//!
//! The notes of a commit lie in the commit. They say what the engine holds
//! with that commit's entries in it, and what the state held before them. The
//! note named [`LAST`] lists those entries, so a start takes them into the
//! state as the node was about to. Notes that do not cover every entry of the
//! journal are not used, and every entry is read.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{ChainId, Durable, EntryId, PublicKey, Root, Sequence, WallTime};
use myko_journal::{Journal, JournalError, Note, Record, Shelf};

use crate::{
    level::Levels,
    standing::{
        Kept,
        cold::Run,
        engine::{Engine, Marks, Moves},
    },
    state::{Mark, Moving, Past, State},
};

/// The form of the notes and the rules they rest on. A build that judges in
/// another way states another number, and reads every entry once.
const FORM: [u8; 1] = [1];

const FORM_NAME: &[u8] = b"form";
const LAST: &[u8] = b"last";
/// Before an entry id: the engine holds it, with whether it is linked.
const ENGINE: u8 = 1;
/// Before a chain id and a number: a run starts there.
const RUN: u8 = 2;
/// Before an entry id: the state holds it.
const STATE: u8 = 3;

/// How many entries a start reads from the journal at a time.
const AT_ONCE: usize = 8192;

pub struct Memory {
    pub engine: Engine,
    pub state: State,
    pub levels: Levels,
}

/// What the journal's notes say, read and not yet checked.
#[derive(Default)]
pub struct Notes {
    engine: BTreeMap<EntryId, bool>,
    runs: Vec<(ChainId, Sequence, Run)>,
    state: BTreeMap<EntryId, Mark>,
    last: BTreeSet<EntryId>,
}

fn number(bytes: &[u8]) -> Option<Sequence> {
    Sequence::new(u64::from_be_bytes(bytes.try_into().ok()?))
}

fn entry(bytes: &[u8]) -> Option<EntryId> {
    Some(EntryId::from_bytes(bytes.try_into().ok()?))
}

fn named(kind: u8, parts: &[&[u8]]) -> Vec<u8> {
    let mut name = vec![kind];
    for part in parts {
        name.extend_from_slice(part);
    }
    name
}

impl Notes {
    /// `None` when there are none, or when they are not in this build's form.
    pub fn read(notes: &[(Vec<u8>, Vec<u8>)]) -> Option<Self> {
        let mut read = Self::default();
        let mut formed = false;
        for (name, value) in notes {
            match (&**name, &**value) {
                (FORM_NAME, form) => formed = form == FORM,
                (LAST, ids) => {
                    let ids = ids.chunks(32).map(entry).collect::<Option<Vec<_>>>()?;
                    read.last.extend(ids);
                }
                ([ENGINE, id @ ..], [linked]) => {
                    read.engine.insert(entry(id)?, *linked == 1);
                }
                ([RUN, place @ ..], run) => {
                    let (chain, first) = place.split_at_checked(32)?;
                    let (last, by) = run.split_at_checked(8)?;
                    let by = if by.is_empty() {
                        None
                    } else {
                        Some(entry(by)?)
                    };
                    let chain = ChainId::from_bytes(chain.try_into().ok()?);
                    let last = number(last)?;
                    read.runs.push((chain, number(first)?, Run { last, by }));
                }
                ([STATE, id @ ..], [1]) => {
                    read.state.insert(entry(id)?, Mark::Whole);
                }
                ([STATE, id @ ..], [2]) => {
                    read.state.insert(entry(id)?, Mark::Witness);
                }
                _ => return None,
            }
        }
        formed.then_some(read)
    }

    /// The notes that bring stored ones in line with these changes.
    fn write(
        marks: Marks,
        state: Vec<(EntryId, Option<Mark>)>,
        last: impl IntoIterator<Item = EntryId>,
    ) -> Vec<Note> {
        let last: Vec<u8> = last.into_iter().flat_map(|id| id.to_bytes()).collect();
        let mut notes = vec![
            Note {
                name: FORM_NAME.to_vec(),
                value: Some(FORM.to_vec()),
            },
            Note {
                name: LAST.to_vec(),
                value: Some(last),
            },
        ];
        notes.extend(marks.hot.into_iter().map(|(id, linked)| Note {
            name: named(ENGINE, &[&id.to_bytes()]),
            value: linked.map(|linked| vec![u8::from(linked)]),
        }));
        notes.extend(marks.runs.into_iter().map(|(chain, first, run)| Note {
            name: named(RUN, &[&chain.to_bytes(), &first.get().to_be_bytes()]),
            value: run.map(|run| {
                let mut value = run.last.get().to_be_bytes().to_vec();
                value.extend(run.by.iter().flat_map(EntryId::to_bytes));
                value
            }),
        }));
        notes.extend(state.into_iter().map(|(id, mark)| Note {
            name: named(STATE, &[&id.to_bytes()]),
            value: mark.map(|mark| match mark {
                Mark::Whole => vec![1],
                Mark::Witness => vec![2],
            }),
        }));
        notes
    }
}

/// The arrival and every entry it moved, each on its new shelf.
pub fn moving<J: Journal>(
    engine: &Engine,
    journal: &J,
    arrival: Option<Durable>,
    moves: Moves,
) -> Result<Vec<Moving>, JournalError> {
    let new = arrival.as_ref().map(|durable| durable.header().id());
    let mut moving = Vec::new();
    let mut add = |record: Record, was_accepted: bool| {
        let header = record.header();
        if let Some((_, root)) = engine.opening(&header.chain())
            && let Some(standing) = engine.standing(&header.id())
        {
            moving.push(Moving {
                root,
                record: Record::new(record.durable().clone(), standing.shelf()),
                standing,
                was_accepted,
            });
        }
    };
    if let Some(durable) = arrival {
        add(Record::new(durable, Shelf::Quarantined), false);
    }
    for moved in moves {
        if Some(moved.id) != new
            && let Some(record) = journal.entry(&moved.id)?
        {
            add(record, moved.was == Some(Shelf::Accepted));
        }
    }
    Ok(moving)
}

/// Commits `moving`, with the notes that go with it.
pub fn store<J: Journal>(
    journal: &mut J,
    engine: &mut Engine,
    state: &mut State,
    moving: &[Moving],
) -> Result<(), JournalError> {
    let last = moving.iter().map(|one| one.record.header().id());
    let notes = Notes::write(engine.fold(), state.marks(), last);
    let batch = moving.iter().map(|one| one.record.clone()).collect();
    journal.commit_noted(batch, notes)
}

/// Hands over every record of `journal`, each once.
///
/// The records of a chain come in the order of their numbers. What stands
/// does not depend on the order, but the work does: an entry that arrives
/// before the one it links to waits and is tried again.
fn each<J: Journal>(
    journal: &J,
    mut take: impl FnMut(Record) -> Result<(), JournalError>,
) -> Result<(), JournalError> {
    let set_aside = journal.set_aside()?;
    let mut listed = BTreeSet::new();
    for chain in journal.chains()? {
        // NOTE(ts): an entry leaves quarantine only after every one before
        // it is stored, so nothing past the first empty number is off the
        // set-aside list. The journal's top is no bound: a quarantined entry can
        // claim any number. Checkpoints (unit 8) let a chain start later
        // than 1, and then this walk starts at the cut the chain links to.
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let found = journal.at(&chain, number)?;
            if found.is_empty() {
                break;
            }
            for record in found {
                if record.shelf != Shelf::Accepted {
                    listed.insert(record.header().id());
                }
                take(record)?;
            }
            at = number.next();
        }
    }
    for record in set_aside {
        if !listed.contains(&record.header().id()) {
            take(record)?;
        }
    }
    Ok(())
}

pub fn load<J: Journal>(journal: &J) -> Result<Vec<Record>, JournalError> {
    let mut records = Vec::new();
    each(journal, |record| {
        records.push(record);
        Ok(())
    })?;
    Ok(records)
}

/// Makes the memory from every entry, as if they arrived now, and notes it.
pub fn read_all<J: Journal>(
    journal: &mut J,
    stale: Vec<(Vec<u8>, Vec<u8>)>,
    now: WallTime,
) -> Result<Memory, JournalError> {
    let mut engine = Engine::new(now);
    let mut state = State::default();
    let mut levels = Levels::default();
    // The shelf of each entry that lies on another one in the journal.
    let mut wrong: BTreeMap<EntryId, Shelf> = BTreeMap::new();
    each(journal, |record| {
        let header = record.header();
        let Some(opening) = header.opening().or_else(|| engine.opening(&header.chain())) else {
            return Ok(());
        };
        let (id, stored) = (header.id(), record.shelf);
        let moves = engine.arrive(Kept::of(record.durable(), opening), journal)?;
        let mut shelves = BTreeMap::from([(id, stored)]);
        for moved in &moves {
            if moved.id != id
                && let Some(record) = journal.entry(&moved.id)?
            {
                shelves.insert(moved.id, record.shelf);
            }
        }
        let moving = moving(&engine, journal, Some(record.durable().clone()), moves)?;
        for one in &moving {
            let id = one.record.header().id();
            if shelves.get(&id) == Some(&one.record.shelf) {
                wrong.remove(&id);
            } else {
                wrong.insert(id, one.record.shelf);
            }
            levels.index(one.root, &one.record, &one.standing);
        }
        state.index(&moving, journal, &engine)?;
        engine.fold();
        Ok(())
    })?;
    let mut corrected = Vec::new();
    for (id, shelf) in wrong {
        if let Some(record) = journal.entry(&id)? {
            corrected.push(Record::new(record.durable().clone(), shelf));
        }
    }
    let memory = |engine, state| Memory {
        engine,
        state,
        levels,
    };
    if !journal.keeps_notes() {
        if !corrected.is_empty() {
            journal.commit(corrected)?;
        }
        return Ok(memory(engine, state));
    }
    let mut notes = Notes::write(engine.all_marks(), state.all_marks(), []);
    let kept: BTreeSet<&[u8]> = notes.iter().map(|note| &*note.name).collect();
    let gone: Vec<Note> = stale
        .into_iter()
        .filter(|(name, _)| !kept.contains(&**name))
        .map(|(name, _)| Note { name, value: None })
        .collect();
    notes.extend(gone);
    journal.commit_noted(corrected, notes)?;
    Ok(memory(engine, state))
}

/// The key and the root of every chain in the journal.
fn openings<J: Journal>(journal: &J) -> Result<BTreeMap<ChainId, (PublicKey, Root)>, JournalError> {
    let mut openings = BTreeMap::new();
    for chain in journal.chains()? {
        for record in journal.at(&chain, Sequence::FIRST)? {
            if let Some(opening) = record.header().opening() {
                openings.insert(chain, opening);
            }
        }
    }
    Ok(openings)
}

/// Whether the notes list every entry that is not accepted, or that shares
/// its number, or that follows the last one of its chain. Together with
/// [`Engine::is_whole`] no entry of the journal is left out.
fn covers<J: Journal>(
    journal: &J,
    notes: &Notes,
    engine: &Engine,
    openings: &BTreeMap<ChainId, (PublicKey, Root)>,
) -> Result<bool, JournalError> {
    let listed = |records: Vec<Record>| {
        records
            .iter()
            .all(|record| notes.engine.contains_key(&record.header().id()))
    };
    if !engine.is_whole()
        || !notes
            .runs
            .iter()
            .all(|(chain, _, _)| openings.contains_key(chain))
        || !listed(journal.set_aside()?)
    {
        return Ok(false);
    }
    let mut places = journal.forks()?;
    for chain in openings.keys() {
        let next = engine
            .last(chain)
            .map_or(Some(Sequence::FIRST), |last| last.number.next());
        places.extend(next.map(|number| (*chain, number)));
    }
    for (chain, number) in places {
        if !listed(journal.at(&chain, number)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The memory that `notes` describe. `None` when they do not fit the journal.
pub fn restore<J: Journal>(
    journal: &mut J,
    notes: &Notes,
    now: WallTime,
) -> Result<Option<Memory>, JournalError> {
    let openings = openings(journal)?;
    let ids: Vec<EntryId> = notes.engine.keys().copied().collect();
    let records = journal.entries(&ids)?;
    let mut hot = Vec::new();
    for record in &records {
        let header = record.header();
        let (Some(opening), Some(linked)) = (
            openings.get(&header.chain()),
            notes.engine.get(&header.id()),
        ) else {
            return Ok(None);
        };
        hot.push((Kept::of(record.durable(), *opening), *linked));
    }
    if hot.len() != ids.len() {
        return Ok(None);
    }
    let mut engine = Engine::restore(now, openings.clone(), notes.runs.clone(), hot, journal)?;
    if !covers(journal, notes, &engine, &openings)? {
        return Ok(None);
    }

    let mut state = State::default();
    let mut levels = Levels::default();
    let mut moving = Vec::new();
    for record in records {
        let header = record.header();
        if let Some((_, root)) = engine.opening(&header.chain())
            && let Some(standing) = engine.standing(&header.id())
        {
            levels.index(root, &record, &standing);
            state.put_aside(root, &record, &standing);
            // The clock moved, and the entry with it.
            if record.shelf != standing.shelf() {
                moving.push(Moving {
                    root,
                    record: Record::new(record.durable().clone(), standing.shelf()),
                    standing,
                    was_accepted: true,
                });
            }
        }
    }
    let corrected = !moving.is_empty();
    let listed: BTreeSet<EntryId> = moving.iter().map(|one| one.record.header().id()).collect();
    for id in notes.last.difference(&listed) {
        let Some(record) = journal.entry(id)? else {
            return Ok(None);
        };
        let standing = engine
            .standing(id)
            .or_else(|| engine.standing_on_disk(&record));
        let (Some((_, root)), Some(standing)) =
            (engine.opening(&record.header().chain()), standing)
        else {
            return Ok(None);
        };
        moving.push(Moving {
            root,
            record,
            standing,
            was_accepted: true,
        });
    }

    let past = Past::new(
        journal,
        &engine,
        moving.iter().map(|one| one.record.header().id()).collect(),
    );
    let ids: Vec<EntryId> = notes.state.keys().copied().collect();
    let mut found: usize = 0;
    for ids in ids.chunks(AT_ONCE) {
        for record in journal.entries(ids)? {
            let header = record.header();
            let (Some((_, root)), Some(mark)) = (
                engine.opening(&header.chain()),
                notes.state.get(&header.id()),
            ) else {
                return Ok(None);
            };
            state.restore(root, &record, *mark, &notes.state, &past)?;
            found = found.saturating_add(1);
        }
    }
    if found != ids.len() {
        return Ok(None);
    }
    state.restored();
    if corrected {
        store(journal, &mut engine, &mut state, &moving)?;
    }
    state.index(&moving, journal, &engine)?;
    Ok(Some(Memory {
        engine,
        state,
        levels,
    }))
}
