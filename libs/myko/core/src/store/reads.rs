//! What somebody read of the stores.
//!
//! A command changes the shared rows while it runs, and others see each change
//! before it is on the disk. So a command notes what it reads. At its end the
//! store saves it with, or after, every change of others that it can have
//! seen. See [`Operation`](crate::server::Operation).
//!
//! A single row is noted by its name. A set of rows, such as a query, a count
//! or a report, is noted by its type, because a row that is missing counts as
//! well. Any use of a store of the registry notes its type, unless the caller
//! says more exactly what it reads.
//!
//! A query, a view and a report are built once and shared. Each keeps what it
//! reads, also when it reads something new later. Whoever takes one reads all
//! of that.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// From how many rows of one type on the whole type is noted. The rows would
/// take more memory than the answer is worth.
const ROWS_OF_A_TYPE: usize = 1024;

/// From how many links on those that nobody else holds are folded in.
const LINKS: usize = 64;

thread_local! {
    /// Who the reads of this thread are for, innermost last. `None` is nobody.
    static READER: RefCell<Vec<Option<Arc<Reads>>>> = const { RefCell::new(Vec::new()) };
}

/// All that an answer can rest on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestsOn {
    /// Every row there is.
    pub everything: bool,
    /// Every row of these types, also one that is not there.
    pub types: HashSet<Arc<str>>,
    /// These rows, each a type and an id.
    pub rows: HashSet<(Arc<str>, Arc<str>)>,
    /// All that these transactions wrote.
    pub transactions: HashSet<Arc<str>>,
    /// All that these users wrote.
    pub users: HashSet<Arc<str>>,
}

impl RestsOn {
    /// Every row there is.
    #[must_use]
    pub fn everything() -> Self {
        Self {
            everything: true,
            ..Self::default()
        }
    }

    /// Every row of `entity_type`.
    #[must_use]
    pub fn of_type(entity_type: &str) -> Self {
        Self {
            types: HashSet::from([entity_type.into()]),
            ..Self::default()
        }
    }

    /// Whether it names something that `written` does. The rows of `written`
    /// are those that somebody wrote.
    #[must_use]
    pub fn names(&self, written: &Self) -> bool {
        let row =
            |row: &(Arc<str>, Arc<str>)| self.types.contains(&row.0) || self.rows.contains(row);
        self.everything && *written != Self::default()
            || written.rows.iter().any(row)
            || !self.transactions.is_disjoint(&written.transactions)
            || !self.users.is_disjoint(&written.users)
    }

    /// Adds all that `other` names.
    pub fn add(&mut self, other: Self) {
        self.everything |= other.everything;
        self.types.extend(other.types);
        self.rows.extend(other.rows);
        self.transactions.extend(other.transactions);
        self.users.extend(other.users);
    }
}

/// What one reader has read so far. It only grows.
#[derive(Default)]
pub struct Reads(Mutex<Noted>);

#[derive(Default)]
struct Noted {
    everything: bool,
    types: HashSet<Arc<str>>,
    rows: HashMap<Arc<str>, HashSet<Arc<str>>>,
    transactions: HashSet<Arc<str>>,
    /// Others that it reads from, which can still grow.
    from: Vec<Arc<Reads>>,
    /// How many links there were after the last fold.
    folded: usize,
}

impl Noted {
    fn a_type(&mut self, entity_type: &str) {
        if !self.types.contains(entity_type) {
            self.types.insert(entity_type.into());
            self.rows.remove(entity_type);
        }
    }

    fn a_row(&mut self, entity_type: &str, id: &Arc<str>) {
        if self.types.contains(entity_type) {
            return;
        }
        if let Some(rows) = self.rows.get_mut(entity_type) {
            rows.insert(Arc::clone(id));
            if rows.len() >= ROWS_OF_A_TYPE {
                self.a_type(entity_type);
            }
        } else {
            let rows = HashSet::from([Arc::clone(id)]);
            self.rows.insert(entity_type.into(), rows);
        }
    }

    /// Takes in what nobody else can add to any more, so that a report that
    /// keeps asking for others does not grow without end.
    fn fold(&mut self) {
        if self.from.len() < LINKS.max(self.folded.saturating_mul(2)) {
            return;
        }
        for link in std::mem::take(&mut self.from) {
            match Arc::try_unwrap(link) {
                Ok(alone) => {
                    let noted = alone.0.into_inner().unwrap_or_else(PoisonError::into_inner);
                    self.everything |= noted.everything;
                    self.transactions.extend(noted.transactions);
                    for entity_type in &noted.types {
                        self.a_type(entity_type);
                    }
                    for (entity_type, rows) in &noted.rows {
                        for id in rows {
                            self.a_row(entity_type, id);
                        }
                    }
                    self.from.extend(noted.from);
                }
                Err(shared) => self.from.push(shared),
            }
        }
        // Many of them can have read from the same one.
        let mut held = HashSet::new();
        self.from.retain(|link| held.insert(Arc::as_ptr(link)));
        self.folded = self.from.len();
    }
}

impl Reads {
    fn noted(&self) -> MutexGuard<'_, Noted> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn note_type(&self, entity_type: &str) {
        self.noted().a_type(entity_type);
    }

    pub(crate) fn note_everything(&self) {
        self.noted().everything = true;
    }

    /// Notes all that `other` reads, now and later.
    pub(crate) fn note_all_of(self: &Arc<Self>, other: &Arc<Self>) {
        if Arc::ptr_eq(self, other) {
            return;
        }
        let mut noted = self.noted();
        if !noted.from.iter().any(|from| Arc::ptr_eq(from, other)) {
            noted.from.push(Arc::clone(other));
            noted.fold();
        }
        drop(noted);
    }

    /// All of it, as it is now.
    #[must_use]
    pub fn rests_on(self: &Arc<Self>) -> RestsOn {
        let mut all = RestsOn::default();
        let mut done = HashSet::new();
        let mut next = vec![Arc::clone(self)];
        while let Some(reads) = next.pop() {
            if !done.insert(Arc::as_ptr(&reads)) {
                continue;
            }
            let noted = reads.noted();
            all.everything |= noted.everything;
            all.types.extend(noted.types.iter().cloned());
            all.transactions.extend(noted.transactions.iter().cloned());
            for (entity_type, rows) in &noted.rows {
                let rows = rows
                    .iter()
                    .map(|id| (Arc::clone(entity_type), Arc::clone(id)));
                all.rows.extend(rows);
            }
            next.extend(noted.from.iter().cloned());
        }
        all
    }
}

/// Runs `work`, and notes what it reads on this thread for `reader`. With
/// `None` nobody notes it.
pub fn reading_for<R>(reader: Option<Arc<Reads>>, work: impl FnOnce() -> R) -> R {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let reader = READER.with(|readers| readers.borrow_mut().pop());
            drop(reader);
        }
    }
    READER.with(|readers| readers.borrow_mut().push(reader));
    let _restore = Restore;
    work()
}

/// As [`hyphae::batch`]. `work` reads for whom this thread reads. What its
/// changes set off, such as a live view, is not about the answer.
pub fn batch<R>(work: impl FnOnce() -> R) -> R {
    let reader = READER.with(|readers| readers.borrow().last().cloned().flatten());
    match reader {
        Some(reader) => reading_for(None, || hyphae::batch(|| reading_for(Some(reader), work))),
        None => hyphae::batch(work),
    }
}

/// Whether somebody notes what this thread reads.
pub fn is_noted() -> bool {
    READER.with(|readers| readers.borrow().last().is_some_and(Option::is_some))
}

fn with_reader(note: impl FnOnce(&Arc<Reads>)) {
    READER.with(|readers| {
        if let Some(Some(reader)) = readers.borrow().last() {
            note(reader);
        }
    });
}

/// Notes that this thread read a set of rows of `entity_type`.
pub fn note_type(entity_type: &str) {
    with_reader(|reader| reader.note_type(entity_type));
}

/// Notes that this thread read one row, or that it is not there.
pub fn note_row(entity_type: &str, id: &Arc<str>) {
    with_reader(|reader| reader.noted().a_row(entity_type, id));
}

/// Notes that this thread works because of what the transaction `tx` wrote.
pub fn note_transaction(tx: &Arc<str>) {
    with_reader(|reader| {
        reader.noted().transactions.insert(Arc::clone(tx));
    });
}

/// Notes that this thread can have read anything.
pub fn note_everything() {
    with_reader(|reader| reader.note_everything());
}

/// Notes that this thread reads all that `other` does.
pub fn note_all_of(other: &Arc<Reads>) {
    with_reader(|reader| reader.note_all_of(other));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(entity_type: &str, id: &str) -> (Arc<str>, Arc<str>) {
        (entity_type.into(), id.into())
    }

    #[test]
    fn a_reader_has_what_it_reads_through_others_also_when_they_read_more() {
        let (command, report) = (Arc::new(Reads::default()), Arc::new(Reads::default()));
        reading_for(Some(command.clone()), || {
            note_row("Note", &"one".into());
            reading_for(None, || note_type("Hidden"));
            reading_for(Some(report.clone()), || note_type("Part"));
            note_all_of(&report);
        });
        note_type("Nobody");
        report.note_all_of(&command);
        report.note_type("Later");
        let all = command.rests_on();
        assert_eq!(all.types, HashSet::from(["Part".into(), "Later".into()]));
        assert_eq!(all.rows, HashSet::from([row("Note", "one")]));
        assert!(!all.everything);
        report.note_everything();
        assert!(command.rests_on().everything);
    }

    #[test]
    fn many_rows_become_their_type_and_many_links_what_they_hold() {
        let [reads, shared, of_the_first] = [(); 3].map(|()| Arc::new(Reads::default()));
        reading_for(Some(reads.clone()), || {
            for id in 0..ROWS_OF_A_TYPE {
                note_row("Note", &id.to_string().into());
            }
            for id in 0..LINKS * 4 {
                let other = Arc::new(Reads::default());
                other.noted().a_row("Part", &id.to_string().into());
                other.note_all_of(&shared);
                if id == 0 {
                    other.note_all_of(&of_the_first);
                }
                note_all_of(&other);
            }
        });
        // One that somebody else still holds can read more.
        of_the_first.note_type("Later");
        let all = reads.rests_on();
        assert_eq!(all.types, HashSet::from(["Note".into(), "Later".into()]));
        assert_eq!(all.rows.len(), LINKS * 4);
        assert!(reads.noted().from.len() <= LINKS * 2);
    }

    #[test]
    fn a_panic_puts_back_who_read_before() {
        let reads = Arc::new(Reads::default());
        reading_for(Some(reads.clone()), || {
            let panics = || reading_for(None, || std::panic::resume_unwind(Box::new(())));
            assert!(std::panic::catch_unwind(panics).is_err());
            assert!(is_noted());
        });
        assert!(!is_noted());
    }
}
