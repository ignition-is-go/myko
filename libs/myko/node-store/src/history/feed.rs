//! The chain as a feed: every change so far, then each as it is stored.

use std::{
    collections::BTreeSet,
    sync::{Arc, PoisonError},
    time::Duration,
};

use myko::server::{
    HistoryEntityKey, HistoryEvent, HistoryFeedRow, HistoryFilter, HistoryResetReason,
    HistorySubscription, HistoryUpdate,
};
use myko_entry::{CONTROL, Subject};
use myko_journal::Shelf;

use super::{CLOSED, Event, Reading, index::change_of, name_of, provider::Reads, row_id, time};

/// The most entries one poll looks at, so a poll over a long history returns.
const PAGE: u64 = 1000;

pub struct Feed {
    reads: Reads,
    wanted: Arc<Wanted>,
    /// The last entry looked at.
    at: u64,
    /// Whether the start was announced.
    started: bool,
    /// Whether the end of what was stored was announced since the last row.
    announced: bool,
}

/// The changes a feed is of. All of them when it names none.
struct Wanted {
    types: BTreeSet<Arc<str>>,
    entities: BTreeSet<HistoryEntityKey>,
}

impl Feed {
    pub(super) fn new(reads: Reads, filter: HistoryFilter) -> Self {
        Self {
            reads,
            wanted: Arc::new(Wanted {
                types: filter.item_types.into_iter().collect(),
                entities: filter.entities.into_iter().collect(),
            }),
            at: 0,
            started: false,
            announced: false,
        }
    }
}

impl Wanted {
    fn row(
        &self,
        reading: &mut Reading<'_>,
        number: u64,
    ) -> Result<Option<HistoryFeedRow>, String> {
        let record = reading.history.record(number)?;
        // An entry of another node that is set aside changed no row.
        if record.shelf != Shelf::Accepted {
            return Ok(None);
        }
        let Some(change) = change_of(&record) else {
            return Ok(None);
        };
        let Subject::Entity(id) = &change.subject else {
            return Ok(None);
        };
        let root = reading.history.root_of(&record)?;
        if &*change.ty.package == CONTROL || change.migration(&root).is_some() {
            return Ok(None);
        }
        let wanted = (self.types.is_empty() && self.entities.is_empty())
            || self.types.contains(&change.ty.name)
            || self.entities.contains(&super::key(&change.ty.name, id));
        if !wanted {
            return Ok(None);
        }
        let event = reading
            .ty(&name_of(&change.ty))
            .and_then(|ty| reading.event(&ty, id, number))
            .map(history_event);
        Ok(Some(HistoryFeedRow {
            id: row_id(number),
            event,
        }))
    }
}

pub fn history_event(event: Event) -> HistoryEvent {
    HistoryEvent {
        id: row_id(event.number),
        created_at: time(event.time),
        event: event.record.event,
    }
}

impl HistorySubscription for Feed {
    fn poll(&mut self, timeout: Duration) -> Result<HistoryUpdate, String> {
        if !self.started {
            self.started = true;
            return Ok(HistoryUpdate::Reset(HistoryResetReason::Initial));
        }
        let deadline = std::time::Instant::now().checked_add(timeout);
        loop {
            let (wanted, at) = (Arc::clone(&self.wanted), self.at);
            let (covered, until, rows) = self.reads.read(move |history| {
                let mut reading = history.read()?;
                let covered = reading.view.covered()?;
                let until = covered.min(at.saturating_add(PAGE));
                let mut rows = Vec::new();
                for number in at.saturating_add(1)..=until {
                    rows.extend(wanted.row(&mut reading, number)?);
                    reading.forget();
                }
                Ok((covered, until, rows))
            })?;
            self.at = self.at.max(until);
            if !rows.is_empty() {
                self.announced = false;
                return Ok(HistoryUpdate::Rows(rows));
            }
            if self.at < covered {
                continue;
            }
            if !self.announced {
                self.announced = true;
                return Ok(HistoryUpdate::CaughtUp {
                    last_id: row_id(self.at),
                });
            }
            let left = deadline
                .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
            let history = &self.reads.history;
            let state = history.lock();
            let idle = |state: &mut super::State| state.covered <= self.at && !state.closed;
            let state = match left {
                Some(left) => {
                    history
                        .moved
                        .wait_timeout_while(state, left, idle)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => history
                    .moved
                    .wait_while(state, idle)
                    .unwrap_or_else(PoisonError::into_inner),
            };
            if state.closed {
                return Err(CLOSED.to_owned());
            }
            if state.covered <= self.at {
                return Ok(HistoryUpdate::Idle);
            }
        }
    }
}
