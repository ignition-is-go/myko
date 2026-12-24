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
        CommittedHistoryEvent, HandlerRegistry, HistoryEntityKey, HistoryFilter, HistoryPage,
        HistoryReplayProvider, HistorySubscription, TransactionChange, TransactionHistory,
        UserTransaction, history_storage_types,
    },
    store::StoreRegistry,
    wire::{MEvent, QueryWindow},
};
use serde_json::Value;

use super::{
    History, Live, Reading,
    feed::{Feed, history_event},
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
    /// One row of the transaction `transaction`, whose entries there are
    /// `numbers`, in order.
    fn changed(
        &mut self,
        transaction: &str,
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
        // NOTE(ts): from the first entry on, not from the last. A change of
        // somebody else's between two entries of the transaction would be
        // lost by an undo that puts back what was before the first.
        let mut blocking = None;
        let view = &self.view;
        view.changes(name, id, first, u64::MAX, |place| {
            let other = place.transaction != transaction
                && !ignored.iter().any(|tx| **tx == *place.transaction)
                && !view.is_compensated(&place.transaction)?;
            if other {
                blocking = Some(place.number);
            }
            Ok(!other)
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

impl HistoryReplayProvider for Provider {
    fn history_identity(&self) -> Option<String> {
        Some(self.history.identity())
    }

    fn undo_boundary_exists(&self, id: &str) -> Result<bool, String> {
        self.history.view()?.has_boundary(id)
    }

    fn transaction_exists(&self, tx: &str) -> Result<bool, String> {
        self.history.has_transaction(tx)
    }

    fn transaction_history(&self, tx: &str) -> Result<TransactionHistory, String> {
        self.transaction_history_excluding(tx, &[])
    }

    fn transaction_history_excluding(
        &self,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<TransactionHistory, String> {
        let mut reading = self.history.read()?;
        let Some((first, _)) = reading.view.transaction(tx)? else {
            return Err("transaction was not found".into());
        };
        let mut records = Vec::new();
        let mut rows: BTreeMap<HistoryEntityKey, (u64, u64)> = BTreeMap::new();
        for (number, ty, id) in reading.view.parts(tx, usize::MAX)? {
            let named = reading.ty(&ty)?;
            records.push(reading.event(&named, &id, number)?.record);
            rows.entry(super::key(&ty, &id))
                .and_modify(|bounds| bounds.1 = number)
                .or_insert((number, number));
        }
        let changes = rows
            .into_iter()
            .map(|(key, bounds)| reading.changed(tx, ignored, key, bounds))
            .collect::<Result<_, _>>()?;
        Ok(TransactionHistory {
            transaction_id: tx.into(),
            records,
            changes,
            already_undone: reading.view.is_undone(tx)?,
            complete: reading.view.is_complete(tx)?,
            predates_undo_boundary: first <= reading.view.boundary()?,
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
        let mut page = Vec::new();
        self.history
            .read()?
            .open(user.as_ref(), before, |first, transaction| {
                page.push(UserTransaction {
                    transaction_id: transaction.into(),
                    first_id: row_id(first),
                });
                Ok(page.len() < limit)
            })?;
        Ok(page)
    }

    fn entity_event_at(
        &self,
        key: &HistoryEntityKey,
        row_id: i64,
    ) -> Result<Option<MEvent>, String> {
        let until = u64::try_from(row_id).unwrap_or(0);
        let mut reading = self.history.read()?;
        let Some(place) = reading.view.newest(&key.item_type, &key.item_id, until)? else {
            return Ok(None);
        };
        let ty = reading.ty(&key.item_type)?;
        let event = reading.event(&ty, &key.item_id, place.number)?;
        Ok(Some(event.record.event))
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
        let mut reading = self.history.read()?;
        let wanted = window.offset.saturating_add(window.limit);
        let mut found = Vec::new();
        let mut total = 0_u64;
        for ty in history_storage_types(&key.item_type) {
            total = total.saturating_add(reading.view.count(&ty, &key.item_id)?);
            let mut taken = 0_usize;
            if wanted > 0 {
                reading
                    .view
                    .changes(&ty, &key.item_id, 0, u64::MAX, |place| {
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
                let ty = reading.ty(&ty)?;
                reading.event(&ty, &key.item_id, number).map(history_event)
            })
            .collect::<Result<_, String>>()?;
        Ok(HistoryPage {
            events,
            total_count: usize::try_from(total).map_err(|error| error.to_string())?,
        })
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
        let mut reading = self.history.read()?;
        let mut rows: HashMap<String, Vec<String>> = HashMap::new();
        reading.view.rows(|ty, id| {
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
            let ty = reading.ty(&name)?;
            for id in ids {
                let mut newest = None;
                reading.view.changes(&name, &id, 0, u64::MAX, |place| {
                    let then = place.time <= until;
                    newest = then.then_some(place);
                    Ok(!then)
                })?;
                reading.forget();
                let Some(place) = newest.filter(|place| !place.removal) else {
                    continue;
                };
                let Some(row) = reading.row(&ty, &id, place.number)? else {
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
