//! The marks this voter gives its signatures, and those its journal counts.

use std::{cell::Cell, collections::BTreeMap, num::NonZeroU64};

use myko_entry::{Mark, StartId};
use myko_journal::{JournalError, Note};

/// What this node signed toward decisions, counted by start.
///
/// A mark is given in memory and stored in the next commit, which is the one
/// that stores what was signed. The node hands nothing out before that. So a
/// mark that a failed commit or a stop loses is on no signature that anybody
/// else can hold.
pub struct Marks {
    start: StartId,
    /// How many signatures this start made.
    given: Cell<u64>,
    /// The highest count of each start that the journal holds, this one's
    /// too.
    stored: BTreeMap<StartId, u64>,
}

impl Marks {
    /// The marks of a node that starts now, over those its journal counts.
    ///
    /// A start that drew the id of an earlier one takes another. Its count
    /// would begin again below that of the earlier start, and this voter would
    /// take its own older signatures for forgotten ones.
    pub fn new(mut start: StartId, counted: impl IntoIterator<Item = Mark>) -> Self {
        let stored: BTreeMap<_, _> = counted
            .into_iter()
            .map(|mark| (mark.start, mark.count.get()))
            .collect();
        while stored.contains_key(&start) {
            start = start.other();
        }
        Self {
            start,
            given: Cell::new(0),
            stored,
        }
    }

    /// Takes the marks out of the notes of a journal, and leaves the others.
    pub fn take_from(notes: &mut Vec<Note>) -> Result<Vec<Mark>, JournalError> {
        notes
            .extract_if(.., |note| Mark::is_name(&note.name))
            .map(|note| {
                Mark::decode(&note.value)
                    .ok()
                    .filter(|mark| mark.name() == note.name)
                    .ok_or_else(|| JournalError("the count of a voter's signatures".to_owned()))
            })
            .collect()
    }

    /// The mark of the next signature.
    pub fn next(&self) -> Mark {
        let count = NonZeroU64::MIN.saturating_add(self.given.get());
        self.given.set(count.get());
        Mark {
            start: self.start,
            count,
        }
    }

    /// The note that counts every mark given, unless the journal holds it.
    pub fn unstored(&self) -> Option<Note> {
        let last = Mark {
            start: self.start,
            count: NonZeroU64::new(self.given.get())?,
        };
        (!self.counts(&last)).then(|| Note {
            name: last.name(),
            value: last.encode(),
        })
    }

    /// Every mark given is in the journal now.
    pub fn are_stored(&mut self) {
        if self.given.get() > 0 {
            self.stored.insert(self.start, self.given.get());
        }
    }

    /// Whether the journal counts the signature with this mark.
    pub fn counts(&self, mark: &Mark) -> bool {
        self.stored
            .get(&mark.start)
            .is_some_and(|stored| mark.count.get() <= *stored)
    }
}
