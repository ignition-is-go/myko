//! The history a server asks for, answered from the chain.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use myko::{
    entities::undo::UndoLogSnapshot,
    hyphae::{Cell, CellImmutable},
    identity::UserId,
    server::{
        CommittedHistoryEvent, EnsuredRow, GoneRow, HandlerRegistry, HistoryEntityKey,
        HistoryFilter, HistoryPage, HistoryReplayProvider, HistorySubscription, RowChange, Seen,
        SinceMade, TransactionChange, TransactionHistory, UserTransaction, history_storage_types,
    },
    store::StoreRegistry,
    wire::{MEvent, QueryWindow},
};
use serde_json::Value;

use super::{
    History, Live, Reading,
    feed::{Feed, history_event},
    index::{self, Whose},
    row_id,
};

/// The most transactions one page of a user's history holds.
const PAGE: usize = 200;

/// Undo, history and replay over the chain of one store.
pub struct Provider {
    history: Arc<History>,
    live: Arc<Live>,
}

impl Provider {
    pub(crate) const fn new(history: Arc<History>, live: Arc<Live>) -> Self {
        Self { history, live }
    }
}

impl History {
    /// Names this history. A store and its provider give the same name.
    pub(crate) fn identity(&self) -> String {
        format!("node-store:{}", self.id)
    }
}

impl Reading<'_> {
    /// The history of `whose`. The changes of the transactions of the same
    /// user in `ignored` are in nobody's way.
    fn transaction(
        &mut self,
        whose: Whose<'_>,
        ignored: &[Arc<str>],
    ) -> Result<TransactionHistory, String> {
        let Some((first, end)) = self.view.transaction(whose)? else {
            return Err("transaction was not found".into());
        };
        let mut records = Vec::new();
        let mut rows: BTreeMap<HistoryEntityKey, (u64, u64)> = BTreeMap::new();
        for (number, ty, id) in self.view.parts(whose)? {
            let named = self.ty(&ty)?;
            let record = self.event(&named, &id, number)?.record;
            if *record.event.tx != *whose.transaction {
                return Err(index::fault(format!(
                    "entry {number} is not of transaction {}",
                    whose.transaction
                )));
            }
            records.push(record);
            rows.entry(super::key(&ty, &id))
                .and_modify(|bounds| bounds.1 = number)
                .or_insert((number, number));
        }
        let changes = rows
            .into_iter()
            .map(|(key, bounds)| self.changed(whose, ignored, key, bounds))
            .collect::<Result<_, _>>()?;
        Ok(TransactionHistory {
            transaction_id: whose.transaction.into(),
            records,
            changes,
            already_undone: self.view.is_undone(whose)?,
            complete: end.is_some(),
            predates_undo_boundary: first <= self.view.boundary()?,
        })
    }

    /// The history of the only transaction with the id `tx`.
    fn only_transaction(
        &mut self,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<TransactionHistory, String> {
        let users = self.view.users(tx)?;
        let mut named = users.iter().filter(|user| !user.is_empty());
        let user = named.next();
        if named.next().is_some() {
            return Err(format!(
                "more than one user used the transaction ID {tx}, so it names no single transaction"
            ));
        }
        self.transaction(
            Whose {
                transaction: tx,
                user: user.map_or("", |user| user),
            },
            ignored,
        )
    }

    /// One row of the transaction `whose`, whose entries there begin and end
    /// at `first` and `last`.
    fn changed(
        &mut self,
        whose: Whose<'_>,
        ignored: &[Arc<str>],
        key: HistoryEntityKey,
        (first, last): (u64, u64),
    ) -> Result<TransactionChange, String> {
        let ty = self.ty(&key.item_type)?;
        let (name, id) = (&*key.item_type, &*key.item_id);
        let ended = self.event(&ty, id, last)?;
        // The row as it was when the transaction began, not as its last change
        // left it. A rewrite to a new major can lie between the two, and then
        // only the later one is there to read.
        let until = first.saturating_sub(1);
        let before = match self.view.newest(name, id, until)? {
            None => None,
            // No undo reads the row that a removal took away. It is there for
            // a reader, when this build can still read it.
            Some(place) if place.removal => self
                .event(&ty, id, place.number)
                .or_else(|_| self.event_showing(&ty, id, place.number, until))
                .map(Some)?,
            Some(place) => Some(self.event_showing(&ty, id, place.number, until)?),
        }
        .map(|event| event.record.event);
        let latest = self
            .view
            .newest(name, id, u64::MAX)?
            .map_or(last, |place| place.number);
        let mut blocking = None;
        self.view
            .in_the_way(whose, (name, id), (first, last), |place| {
                let passed = place.user == whose.user
                    && !place.again
                    && ignored.iter().any(|tx| **tx == *place.transaction);
                if !passed {
                    blocking = Some(place.number);
                }
                Ok(passed)
            })?;
        let blocking = blocking
            .map(|number| self.event(&ty, id, number))
            .transpose()?;
        Ok(TransactionChange {
            before,
            last: ended.record.event,
            last_id: row_id(last),
            latest_id: row_id(latest),
            has_conflict: blocking.is_some(),
            blocking_record: blocking.map(|event| event.record),
            key,
        })
    }
}

impl Reading<'_> {
    /// What stands between `row` as it was at entry `until` and the write that
    /// made it, for `user` and the transactions `among`.
    fn since_made(
        &mut self,
        row: &EnsuredRow,
        user: &str,
        among: &[Arc<str>],
        until: u64,
    ) -> Result<Option<Vec<Arc<str>>>, String> {
        let (ty, id) = (&*row.key.item_type, &*row.key.item_id);
        let mut since = SinceMade::new(among);
        let mut until = until;
        while let Some(place) = self.view.newest(ty, id, until)? {
            until = place.number.saturating_sub(1);
            let by_command = !place.user.is_empty()
                || self
                    .change(place.number)?
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.operation.is_some());
            let seen = since.see(RowChange {
                transaction: &place.transaction,
                is_removal: place.removal,
                is_own: !user.is_empty() && place.user == user && !place.again,
                by_command,
                is_cancelled: self.view.is_compensated(&place)?,
            });
            match seen {
                Seen::GoOn => {}
                Seen::InTheWay => return Ok(None),
                Seen::Made => {
                    let was_gone = self.was_gone(row, until)?;
                    return Ok(was_gone.then(|| since.edits()));
                }
            }
        }
        Ok(None)
    }

    /// Whether there was no such row after entry `until`: it was never
    /// written, or it or one of its parents was removed after its last write.
    fn was_gone(&self, row: &EnsuredRow, until: u64) -> Result<bool, String> {
        let Some(last) = self
            .view
            .newest(&row.key.item_type, &row.key.item_id, until)?
        else {
            return Ok(true);
        };
        let mut is_gone = last.removal;
        for parent in &row.parents {
            let (ty, id) = (&parent.item_type, &parent.item_id);
            self.view.changes(ty, id, last.number, until, |place| {
                is_gone |= place.removal;
                Ok(!is_gone)
            })?;
        }
        Ok(is_gone)
    }

    /// The rows of the type `name` that are gone since entry `after`.
    fn gone(&mut self, name: &str, after: u64, is_closed: bool) -> Result<Vec<GoneRow>, String> {
        let mut found = Vec::new();
        for id in self.view.ids(name)? {
            if let Some(place) = self.view.newest(name, &id, u64::MAX)?
                && if place.number > after {
                    place.removal && place.user.is_empty()
                } else {
                    is_closed && !place.removal
                }
            {
                found.push((id, place));
            }
        }
        if found.is_empty() {
            return Ok(Vec::new());
        }
        let ty = self.ty(name)?;
        let mut gone = Vec::new();
        for (id, place) in found {
            let record = self.event(&ty, &id, place.number)?.record;
            if !place.removal || record.provenance.is_none() {
                gone.push(GoneRow {
                    last: record.event,
                    row_id: row_id(place.number.saturating_sub(u64::from(place.removal))),
                });
            }
        }
        Ok(gone)
    }

    fn page(
        &mut self,
        key: &HistoryEntityKey,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        let wanted = window.offset.saturating_add(window.limit);
        let mut found = Vec::new();
        let mut total = 0_u64;
        for ty in history_storage_types(&key.item_type) {
            total = total.saturating_add(self.view.count(&ty, &key.item_id)?);
            let mut taken = 0_usize;
            if wanted > 0 {
                self.view.changes(&ty, &key.item_id, 0, u64::MAX, |place| {
                    found.push((place.number, ty.clone()));
                    taken = taken.saturating_add(1);
                    Ok(taken < wanted)
                })?;
            }
        }
        found.sort_unstable_by(|left, right| right.cmp(left));
        let events = found
            .into_iter()
            .skip(window.offset)
            .take(window.limit)
            .map(|(number, ty)| {
                let ty = self.ty(&ty)?;
                self.event(&ty, &key.item_id, number).map(history_event)
            })
            .collect::<Result<_, String>>()?;
        Ok(HistoryPage {
            events,
            total_count: usize::try_from(total).map_err(|error| error.to_string())?,
        })
    }

    /// Every row that `registry` reads as it was at the time `until`, in
    /// milliseconds.
    fn replay(
        &mut self,
        until: u64,
        handler_registry: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        let mut rows: HashMap<String, Vec<String>> = HashMap::new();
        self.view.rows(|ty, id| {
            if handler_registry.item_parser(ty).is_some() {
                rows.entry(ty.to_owned()).or_default().push(id.to_owned());
            }
            Ok(())
        })?;
        let registry = StoreRegistry::new();
        for (name, ids) in rows {
            let Some(parse) = handler_registry.item_parser(&name) else {
                continue;
            };
            let ty = self.ty(&name)?;
            for id in ids {
                let mut newest = None;
                self.view.changes(&name, &id, 0, u64::MAX, |place| {
                    let then = place.time <= until;
                    newest = then.then_some(place);
                    Ok(!then)
                })?;
                self.forget();
                let Some(place) = newest.filter(|place| !place.removal) else {
                    continue;
                };
                let Some(row) = self.row(&ty, &id, place.number)? else {
                    continue;
                };
                match parse(Value::Object(row)) {
                    Ok(item) => {
                        registry.get_or_create(&name).insert(item.id(), item);
                    }
                    Err(error) => {
                        tracing::warn!(r#type = %name, %id, %error, "a replayed row does not decode");
                    }
                }
            }
        }
        Ok(Arc::new(registry))
    }
}

impl HistoryReplayProvider for Provider {
    fn history_identity(&self) -> Option<String> {
        Some(self.history.identity())
    }

    fn undo_boundary_exists(&self, id: &str) -> Result<bool, String> {
        self.history
            .checked(|| self.history.view()?.has_boundary(id))
    }

    fn transaction_exists(&self, tx: &str) -> Result<bool, String> {
        self.history
            .checked(|| Ok(!self.history.view()?.users(tx)?.is_empty()))
    }

    fn transaction_history(&self, tx: &str) -> Result<TransactionHistory, String> {
        self.transaction_history_excluding(tx, &[])
    }

    fn transaction_history_excluding(
        &self,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<TransactionHistory, String> {
        self.history
            .checked(|| self.history.read()?.only_transaction(tx, ignored))
    }

    fn user_transaction_history(
        &self,
        user: &UserId,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<TransactionHistory, String> {
        let whose = Whose {
            transaction: tx,
            user: user.as_ref(),
        };
        self.history.checked(|| {
            let mut reading = self.history.read()?;
            if reading.view.transaction(whose)?.is_some() {
                reading.transaction(whose, ignored)
            } else {
                reading.only_transaction(tx, ignored)
            }
        })
    }

    fn latest_user_transaction(&self, user: &UserId) -> Result<Option<Arc<str>>, String> {
        Ok(self
            .user_transaction_page(user, None, 1)?
            .into_iter()
            .next()
            .map(|found| found.transaction_id))
    }

    fn user_transaction_page(
        &self,
        user: &UserId,
        before_first_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<UserTransaction>, String> {
        if !(1..=PAGE).contains(&limit) {
            return Err(format!(
                "transaction page size must be between 1 and {PAGE}"
            ));
        }
        let before = before_first_id.map_or(u64::MAX, |id| u64::try_from(id).unwrap_or(0));
        self.history.checked(|| {
            let mut page = Vec::new();
            self.history
                .read()?
                .open(user.as_ref(), before, |first, whose| {
                    page.push(UserTransaction {
                        transaction_id: whose.transaction.into(),
                        first_id: row_id(first),
                    });
                    Ok(page.len() < limit)
                })?;
            Ok(page)
        })
    }

    fn entity_event_at(
        &self,
        key: &HistoryEntityKey,
        row_id: i64,
    ) -> Result<Option<MEvent>, String> {
        let until = u64::try_from(row_id).unwrap_or(0);
        self.history.checked(|| {
            let mut reading = self.history.read()?;
            let Some(place) = reading.view.newest(&key.item_type, &key.item_id, until)? else {
                return Ok(None);
            };
            let ty = reading.ty(&key.item_type)?;
            let event = reading.event(&ty, &key.item_id, place.number)?;
            Ok(Some(event.record.event))
        })
    }

    fn edits_since_made(
        &self,
        user: &UserId,
        row: &EnsuredRow,
        among: &[Arc<str>],
        until: i64,
    ) -> Result<Option<Vec<Arc<str>>>, String> {
        let until = u64::try_from(until).unwrap_or(0);
        self.history.checked(|| {
            self.history
                .read()?
                .since_made(row, user.as_ref(), among, until)
        })
    }

    fn gone_without_command(
        &self,
        item_type: &str,
        after: i64,
        is_closed: bool,
    ) -> Result<Vec<GoneRow>, String> {
        let after = u64::try_from(after).unwrap_or(0);
        self.history
            .checked(|| self.history.read()?.gone(item_type, after, is_closed))
    }

    fn subscribe_history(
        &self,
        filter: HistoryFilter,
    ) -> Result<Box<dyn HistorySubscription>, String> {
        Ok(Box::new(Feed::new(Arc::clone(&self.history), filter)))
    }

    fn undo_list_source(
        &self,
        user: &UserId,
    ) -> Result<Cell<Arc<UndoLogSnapshot>, CellImmutable>, String> {
        Ok(self.live.watch(user.as_ref()))
    }

    fn committed_history_event(&self) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
        self.live.committed()
    }

    fn entity_history_page(
        &self,
        key: &HistoryEntityKey,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        self.history
            .checked(|| self.history.read()?.page(key, window))
    }

    fn replay_to_store(
        &self,
        until: &str,
        handler_registry: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        let until = chrono::DateTime::parse_from_rfc3339(until)
            .map_err(|error| format!("{until:?} is not a time: {error}"))?
            .timestamp_millis();
        let until = u64::try_from(until).unwrap_or(0);
        self.history
            .checked(|| self.history.read()?.replay(until, handler_registry))
    }
}
