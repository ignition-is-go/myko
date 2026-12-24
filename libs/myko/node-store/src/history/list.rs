//! The live undo list of each user, fed by what reaches the disk.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use myko::{
    entities::undo::{
        UNDO_DIFF_ENTITIES, UNDO_LIST_CAPACITY, UNDO_LIST_KEYS_PER_TRANSACTION, UndoListChange,
        UndoListEngine, UndoListSeed, UndoLogSnapshot, UndoPreviewAccumulator, UndoPreviewInput,
    },
    hyphae::{Cell, CellImmutable, CellMutable, Mutable as _},
    item::is_undoable_entity,
    server::CommittedHistoryEvent,
};
use myko_entry::Finish;
use serde_json::Value;

use super::{History, Reading, key, row_id, written_at};

/// Rows of all listed transactions whose later changes are looked up.
const KEYS: usize = 8192;
/// Later transactions the list names for one of its own.
const BLOCKERS: usize = 32;
/// The greatest row, and the greatest sum of rows, whose fields are compared
/// for one transaction. The list then says that its diffs are not complete.
const ROW_BYTES: usize = 16 << 10;
const ROWS_BYTES: usize = 64 << 10;

/// What one entry on the disk means for the list.
pub enum Made {
    Change(Box<UndoListChange>),
    Finished(Vec<Finish>),
}

enum Job {
    Stored(u64, Vec<Made>),
    Hydrate(Arc<str>),
}

pub struct Live {
    engine: Mutex<UndoListEngine>,
    jobs: flume::Sender<Job>,
    committed: Cell<Option<Arc<CommittedHistoryEvent>>, CellMutable>,
}

impl Live {
    /// Starts the thread that keeps the lists. It ends when the last holder
    /// of the lists is gone.
    pub(crate) fn start(history: Arc<History>) -> std::io::Result<Arc<Self>> {
        let (jobs, waiting) = flume::unbounded();
        let live = Arc::new(Self {
            engine: Mutex::default(),
            jobs,
            committed: Cell::new(None),
        });
        let weak = Arc::downgrade(&live);
        std::thread::Builder::new()
            .name("myko-node-history".to_owned())
            .spawn(move || {
                let mut failed = HashSet::new();
                while let Ok(job) = waiting.recv() {
                    let Some(live) = weak.upgrade() else {
                        return;
                    };
                    live.run(&history, job, &mut failed);
                }
            })?;
        Ok(live)
    }

    fn engine(&self) -> MutexGuard<'_, UndoListEngine> {
        self.engine.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands over what one commit put on the disk, up to entry `head`.
    pub(crate) fn stored(&self, head: u64, made: Vec<Made>) {
        if !made.is_empty() {
            drop(self.jobs.send(Job::Stored(head, made)));
        }
    }

    pub fn committed(&self) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
        self.committed.clone().lock()
    }

    pub fn watch(&self, user: &str) -> Cell<Arc<UndoLogSnapshot>, CellImmutable> {
        let user: Arc<str> = user.into();
        let (cell, hydrates) = self.engine().watch(Arc::clone(&user));
        if hydrates {
            drop(self.jobs.send(Job::Hydrate(user)));
        }
        cell
    }

    fn run(&self, history: &History, job: Job, failed: &mut HashSet<Arc<str>>) {
        match job {
            Job::Stored(head, made) => {
                let mut changes = Vec::new();
                for made in made {
                    match made {
                        Made::Change(change) => changes.push(*change),
                        Made::Finished(finishes) => {
                            self.changed(head, &std::mem::take(&mut changes));
                            for finish in finishes {
                                self.finished(history, head, &finish);
                            }
                        }
                    }
                }
                self.changed(head, &changes);
                // An outage is over once a commit is in the index again.
                for user in failed.drain() {
                    drop(self.jobs.send(Job::Hydrate(user)));
                }
            }
            Job::Hydrate(user) => {
                let publications = match hydrate(history, &user) {
                    Ok((cutoff, seeds, more)) => {
                        failed.remove(&user);
                        self.engine().hydrate(&user, cutoff, seeds, more)
                    }
                    Err(error) => {
                        failed.insert(Arc::clone(&user));
                        self.engine().fail(&user, error)
                    }
                };
                for publication in publications {
                    publication.publish();
                }
            }
        }
    }

    fn changed(&self, head: u64, changes: &[UndoListChange]) {
        if changes.is_empty() {
            return;
        }
        let publications = self.engine().records(head, changes);
        for publication in publications {
            publication.publish();
        }
        for change in changes {
            self.committed.set(Some(Arc::new(CommittedHistoryEvent {
                key: change.key.clone(),
                row_id: change.row_id,
            })));
        }
    }

    fn finished(&self, history: &History, head: u64, finish: &Finish) {
        let first = history
            .view()
            .and_then(|view| view.transaction(&finish.transaction));
        let Ok(Some((first, _))) = first else {
            // The list cannot be kept up, so it is read again.
            drop(self.jobs.send(Job::Hydrate(Arc::clone(&finish.user))));
            return;
        };
        let (publications, refill) =
            self.engine()
                .complete(head, &finish.transaction, &finish.user, row_id(first));
        for publication in publications {
            publication.publish();
        }
        for user in refill {
            drop(self.jobs.send(Job::Hydrate(user)));
        }
    }
}

/// The list of `user` as the index has it: the entry it reaches to, what can
/// be undone, and whether there is more.
fn hydrate(history: &History, user: &str) -> Result<(u64, Vec<UndoListSeed>, bool), String> {
    let mut reading = history.read()?;
    let mut found = Vec::new();
    reading.view.open(user, u64::MAX, |first, transaction| {
        let parts = reading.view.parts(transaction, usize::MAX)?;
        if parts.iter().any(|(_, ty, _)| is_undoable_entity(ty)) {
            found.push((first, transaction.to_owned(), parts));
        }
        Ok(found.len() <= UNDO_LIST_CAPACITY)
    })?;
    let more = found.len() > UNDO_LIST_CAPACITY;
    found.truncate(UNDO_LIST_CAPACITY);

    let mut keys = KEYS;
    let mut compensated = HashMap::new();
    let mut seeds = Vec::new();
    for (first, transaction, parts) in found {
        if let Some(seed) = seed(
            &mut reading,
            &mut compensated,
            &mut keys,
            (first, &transaction),
            &parts,
        )? {
            seeds.push(seed);
        }
        reading.forget();
    }
    Ok((reading.view.covered()?, seeds, more))
}

type Parts = [(u64, String, String)];

fn seed(
    reading: &mut Reading<'_>,
    compensated: &mut HashMap<String, bool>,
    keys: &mut usize,
    (first, transaction): (u64, &str),
    parts: &Parts,
) -> Result<Option<UndoListSeed>, String> {
    let truncated = parts.len() > UNDO_LIST_KEYS_PER_TRANSACTION;
    let mut changes = Vec::new();
    let mut labeled = false;
    for (number, ty, id) in parts.iter().take(UNDO_LIST_KEYS_PER_TRANSACTION) {
        let change = listed(reading, *number, ty, id, !labeled)?;
        labeled |= change.label.is_some();
        changes.push(change);
    }
    let Some(mut seed) = UndoListSeed::from_changes(row_id(first), &changes, truncated) else {
        return Ok(None);
    };
    seed.mixed = parts.iter().any(|(_, ty, _)| !is_undoable_entity(ty));
    if truncated && let Some((last, ..)) = parts.last() {
        // A row's last change may be past the ones looked at here, and a
        // change before it is no later change of somebody else's.
        for held in seed.keys.values_mut() {
            *held = row_id(*last);
        }
    }
    if seed.keys.len() > *keys {
        seed.keys.clear();
        seed.entry.details_truncated = true;
    }
    *keys = keys.saturating_sub(seed.keys.len());
    block(reading, compensated, transaction, &mut seed)?;
    compare(reading, parts, &mut seed)?;
    Ok(Some(seed))
}

/// One change as the list has it, without its fields. `labels` asks for the
/// row's name too.
fn listed(
    reading: &mut Reading<'_>,
    number: u64,
    ty: &str,
    id: &str,
    labels: bool,
) -> Result<UndoListChange, String> {
    let change = reading.change(number)?;
    let (transaction, provenance) = change
        .origin
        .as_ref()
        .map_or_else(|| (Arc::from(""), None), super::provenance_of);
    let mut listed = UndoListChange {
        row_id: row_id(number),
        transaction_id: Arc::clone(&transaction),
        key: key(ty, id),
        user_id: None,
        command: "Edit".into(),
        created_at: written_at(change.time.0),
        undo: false,
        receipt: None,
        label: None,
        attributed: false,
        preview: None,
    };
    if let Some(provenance) = provenance {
        listed.undo = provenance.undo_of_tx.is_some();
        listed.attributed = provenance.actor_user_id.is_some();
        listed.user_id = provenance
            .actor_user_id
            .map(|user| Arc::from(user.as_ref()));
        listed.command = provenance.command_id;
    }
    if labels && let Ok(ty) = reading.ty(ty) {
        let event = reading.event(&ty, id, number)?;
        listed.label = event
            .record
            .event
            .item
            .get("name")
            .and_then(Value::as_str)
            .map(|name| name.chars().take(160).collect());
    }
    Ok(listed)
}

/// Finds the later changes of others to the rows of `seed`.
fn block(
    reading: &mut Reading<'_>,
    compensated: &mut HashMap<String, bool>,
    transaction: &str,
    seed: &mut UndoListSeed,
) -> Result<(), String> {
    let mut found: BTreeMap<String, (u64, String, String)> = BTreeMap::new();
    for (key, last) in &seed.keys {
        let after = u64::try_from(*last).unwrap_or(u64::MAX);
        let view = &reading.view;
        view.changes(&key.item_type, &key.item_id, after, u64::MAX, |place| {
            let known = compensated.get(&place.transaction).copied();
            let cancels = known.map_or_else(|| view.is_compensated(&place.transaction), Ok)?;
            if known.is_none() {
                compensated.insert(place.transaction.clone(), cancels);
            }
            if place.transaction != transaction && !cancels {
                let held = found.entry(place.transaction).or_default();
                if place.number > held.0 {
                    *held = (
                        place.number,
                        key.item_type.to_string(),
                        key.item_id.to_string(),
                    );
                }
            }
            Ok(found.len() <= BLOCKERS)
        })?;
    }
    seed.entry.details_truncated |= found.len() > BLOCKERS;
    for (number, ty, id) in found.into_values().take(BLOCKERS) {
        let blocker = listed(reading, number, &ty, &id, true)?;
        seed.blockers.push(blocker);
    }
    Ok(())
}

/// Compares the rows of `seed` before and after it, field by field.
fn compare(
    reading: &mut Reading<'_>,
    parts: &Parts,
    seed: &mut UndoListSeed,
) -> Result<(), String> {
    let rows: BTreeSet<_> = seed
        .keys
        .keys()
        .filter(|key| is_undoable_entity(&key.item_type))
        .cloned()
        .collect();
    let complete = !seed.mixed && !seed.entry.details_truncated && rows.len() <= UNDO_DIFF_ENTITIES;
    let mut diffs = UndoPreviewAccumulator::default();
    let mut total = 0_usize;
    for key in rows.into_iter().take(UNDO_DIFF_ENTITIES) {
        let ty = reading.ty(&key.item_type)?;
        let mut numbers = parts
            .iter()
            .filter(|(_, ty, id)| **ty == *key.item_type && **id == *key.item_id)
            .map(|(number, ..)| *number);
        let Some(first) = numbers.next() else {
            continue;
        };
        let last = numbers.next_back().unwrap_or(first);
        let before = reading.row(&ty, &key.item_id, first.saturating_sub(1))?;
        let after = reading.row(&ty, &key.item_id, last)?;
        let (before, after) = (before.map(Value::Object), after.map(Value::Object));
        let bytes = |row: &Option<Value>| -> Result<usize, String> {
            row.as_ref().map_or(Ok(0), |row| {
                serde_json::to_vec(row)
                    .map(|bytes| bytes.len())
                    .map_err(|error| error.to_string())
            })
        };
        let (old, new) = (bytes(&before)?, bytes(&after)?);
        let small = old <= ROW_BYTES && new <= ROW_BYTES;
        if small {
            total = total.saturating_add(old).saturating_add(new);
        }
        if small && total <= ROWS_BYTES {
            let input = UndoPreviewInput::capture(&key, before.as_ref(), after.as_ref());
            diffs.record(&key, Some(&input));
        } else {
            diffs.record(&key, None);
        }
    }
    let (diffs, compared) = diffs.finish();
    seed.entry.entity_diffs = Arc::new(diffs);
    seed.entry.diffs_complete = complete && compared;
    Ok(())
}
