//! The live undo list of each user, fed by what reaches the disk.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use myko::{
    entities::undo::{
        UNDO_DIFF_ENTITIES, UNDO_LIST_CAPACITY, UNDO_LIST_KEYS_PER_TRANSACTION, UndoListChange,
        UndoListEngine, UndoListKey, UndoListSeed, UndoLogSnapshot, UndoPreviewAccumulator,
        UndoPreviewInput,
    },
    hyphae::{Cell, CellImmutable, CellMutable, Mutable as _},
    item::is_undoable_entity,
    server::CommittedHistoryEvent,
};
use myko_entry::Finish;
use serde_json::Value;

use super::{
    History, Reading,
    index::{View, Whose},
    key, row_id, written_at,
};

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
    /// The entry that says it, and what it says.
    Finished(u64, Vec<Finish>),
}

/// The transaction `whose` as the lists know it.
fn listed_as(whose: Whose<'_>, again: bool) -> UndoListKey {
    UndoListKey {
        transaction_id: whose.transaction.into(),
        user: Some(whose.user.into()),
        again,
    }
}

fn whose_of(change: &UndoListChange) -> Whose<'_> {
    Whose {
        transaction: &change.transaction.transaction_id,
        user: change.user_id.as_deref().unwrap_or_default(),
    }
}

enum Job {
    Stored(u64, Vec<Made>),
    Hydrate(Arc<str>),
    /// The index was made again.
    Remade,
    /// What counts of the entries is not what it was.
    ReadAgain,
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
            // Each value is an event of its own, for another row.
            committed: Cell::new(None).no_coalesce(),
        });
        let weak = Arc::downgrade(&live);
        // The thread holds the history, so what the history holds must not keep
        // the thread.
        let remade = Weak::clone(&weak);
        history.when_remade(move || {
            if let Some(live) = remade.upgrade() {
                drop(live.jobs.send(Job::Remade));
            }
        });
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

    /// Has every list read again.
    pub(crate) fn read_again(&self) {
        drop(self.jobs.send(Job::ReadAgain));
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

    fn run(&self, history: &Arc<History>, job: Job, failed: &mut HashSet<Arc<str>>) {
        match job {
            Job::Stored(head, made) => {
                if let Err(error) = self.store(history, head, made) {
                    // The lists cannot be kept up, so each is read again.
                    tracing::warn!(%error, "the undo lists are read again");
                    failed.extend(self.engine().watched());
                }
                // An outage is over once a commit is in the index again.
                for user in failed.drain() {
                    drop(self.jobs.send(Job::Hydrate(user)));
                }
            }
            Job::ReadAgain => {
                let watched = self.engine().watched();
                for user in watched {
                    drop(self.jobs.send(Job::Hydrate(user)));
                }
            }
            Job::Remade => {
                for user in failed.drain() {
                    drop(self.jobs.send(Job::Hydrate(user)));
                }
            }
            Job::Hydrate(user) => {
                let publications = match history.checked(|| hydrate(history, &user)) {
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

    fn store(&self, history: &Arc<History>, head: u64, made: Vec<Made>) -> Result<(), String> {
        let mut changes = Vec::new();
        let mut groups = Vec::new();
        let committed = made
            .iter()
            .filter_map(|made| match made {
                Made::Change(change) => Some(Arc::new(CommittedHistoryEvent {
                    key: change.key.clone(),
                    row_id: change.row_id,
                })),
                Made::Finished(..) => None,
            })
            .collect::<Vec<_>>();
        let kept = history.checked(|| {
            let view = history.view()?;
            for made in made {
                match made {
                    Made::Change(mut change) => {
                        let whose = whose_of(&change);
                        let number = u64::try_from(change.row_id).unwrap_or_default();
                        let again =
                            !whose.transaction.is_empty() && !view.is_part(whose, number)?;
                        // What an undo does after its end belongs to it.
                        let passed = again && change.undo && view.is_undo(whose)?;
                        change.transaction = listed_as(whose, again);
                        if !passed {
                            changes.push(*change);
                        }
                    }
                    Made::Finished(number, finishes) => {
                        let mut ended = Vec::new();
                        for finish in finishes {
                            let whose = Whose {
                                transaction: &finish.transaction,
                                user: &finish.user,
                            };
                            match view.transaction(whose)? {
                                Some((first, Some(end))) if end == number => {
                                    ended.push((finish, first));
                                }
                                // Only its first end counts.
                                _ => {}
                            }
                        }
                        groups.push((std::mem::take(&mut changes), ended));
                    }
                }
            }
            for (changes, ended) in &groups {
                self.changed(head, changes);
                for (finish, first) in ended {
                    self.finished(&view, head, finish, *first)?;
                }
            }
            self.changed(head, &changes);
            Ok(())
        });
        for event in committed {
            self.committed.set(Some(event));
        }
        kept
    }

    fn changed(&self, head: u64, changes: &[UndoListChange]) {
        if changes.is_empty() {
            return;
        }
        let publications = self.engine().records(head, changes);
        for publication in publications {
            publication.publish();
        }
    }

    fn finished(&self, view: &View, head: u64, finish: &Finish, first: u64) -> Result<(), String> {
        let whose = Whose {
            transaction: &finish.transaction,
            user: &finish.user,
        };
        let is_watched = self.engine().watched().contains(&finish.user);
        // The engine sees only what comes after the end. Somebody who changed
        // a row before it is found in the index.
        let crossed = is_watched && is_crossed(view, whose)?;
        let (publications, mut refill) =
            self.engine()
                .complete(head, &listed_as(whose, false), &finish.user, row_id(first));
        if crossed && !refill.contains(&finish.user) {
            refill.push(Arc::clone(&finish.user));
        }
        for publication in publications {
            // That list would say for a moment that nobody is in the way. It
            // comes out once it is read again.
            if !(crossed && publication.actor() == &*finish.user) {
                publication.publish();
            }
        }
        for user in refill {
            drop(self.jobs.send(Job::Hydrate(user)));
        }
        Ok(())
    }
}

/// Whether anything is in the way of an undo of `whose`.
fn is_crossed(view: &View, whose: Whose<'_>) -> Result<bool, String> {
    let mut crossed = false;
    for ((ty, id), bounds) in rows_of(&view.parts(whose)?) {
        view.in_the_way(whose, (ty, id), bounds, |_| {
            crossed = true;
            Ok(false)
        })?;
        if crossed {
            break;
        }
    }
    Ok(crossed)
}

/// Each row among `parts`, with its first and its last entry there.
fn rows_of(parts: &Parts) -> BTreeMap<(&str, &str), (u64, u64)> {
    let mut rows = BTreeMap::new();
    for (number, ty, id) in parts {
        rows.entry((&**ty, &**id))
            .and_modify(|bounds: &mut (u64, u64)| bounds.1 = *number)
            .or_insert((*number, *number));
    }
    rows
}

/// The list of `user` as the index has it: the entry it reaches to, what can
/// be undone, and whether there is more.
fn hydrate(history: &History, user: &str) -> Result<(u64, Vec<UndoListSeed>, bool), String> {
    let mut reading = history.read()?;
    let mut found = Vec::new();
    reading.open(user, u64::MAX, |first, whose| {
        let parts = reading.view.parts(whose)?;
        if parts.iter().any(|(_, ty, _)| is_undoable_entity(ty)) {
            found.push((first, whose.transaction.to_owned(), parts));
        }
        Ok(found.len() <= UNDO_LIST_CAPACITY)
    })?;
    let more = found.len() > UNDO_LIST_CAPACITY;
    found.truncate(UNDO_LIST_CAPACITY);

    let mut keys = KEYS;
    let mut seeds = Vec::new();
    for (first, transaction, parts) in found {
        if let Some(seed) = seed(
            &mut reading,
            &mut keys,
            first,
            Whose {
                transaction: &transaction,
                user,
            },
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
    keys: &mut usize,
    first: u64,
    whose: Whose<'_>,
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
    seed.entry.interrupted = reading.is_interrupted(whose)?;
    seed.mixed = parts.iter().any(|(_, ty, _)| !is_undoable_entity(ty));
    let rows = rows_of(parts);
    // A row's last change may be past the ones looked at here.
    for (key, held) in &mut seed.keys {
        if let Some((_, last)) = rows.get(&(&*key.item_type, &*key.item_id)) {
            *held = row_id(*last);
        }
    }
    if seed.keys.len() > *keys {
        seed.keys.clear();
        seed.entry.details_truncated = true;
    }
    *keys = keys.saturating_sub(seed.keys.len());
    block(reading, whose, &rows, &mut seed)?;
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
        transaction: Arc::clone(&transaction).into(),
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
    let whose = whose_of(&listed);
    let again = !whose.transaction.is_empty() && !reading.view.is_part(whose, number)?;
    listed.transaction = listed_as(whose, again);
    if labels && let Ok(ty) = reading.ty(ty, id) {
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

/// Finds who is in the way of an undo of `seed`, which is `whose`.
fn block(
    reading: &mut Reading<'_>,
    whose: Whose<'_>,
    rows: &BTreeMap<(&str, &str), (u64, u64)>,
    seed: &mut UndoListSeed,
) -> Result<(), String> {
    // By its transaction, its user, and whether it is no part of that one.
    let mut found: BTreeMap<(String, String, bool), (u64, String, String)> = BTreeMap::new();
    // In the order of the rows, so a list that is cut is cut the same each time.
    for (&row, bounds) in rows {
        if !seed.keys.contains_key(&key(row.0, row.1)) {
            continue;
        }
        reading.view.in_the_way(whose, row, *bounds, |place| {
            let held = found
                .entry((place.transaction, place.user, place.again))
                .or_default();
            if place.number > held.0 {
                *held = (place.number, row.0.to_owned(), row.1.to_owned());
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
        let ty = reading.ty(&key.item_type, &key.item_id)?;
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
