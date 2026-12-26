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
            rows.entry(ty.to_owned()).or_default().push(id.to_owned());
            Ok(())
        })?;
        // While a row goes to the new name of its type it is under both, and
        // the new one counts. So those come last.
        let mut rows: Vec<_> = rows.into_iter().collect();
        rows.sort_by_key(|(name, _)| handler_registry.item_parser(name).is_some());
        let registry = StoreRegistry::new();
        let mut left_out: BTreeMap<String, u64> = BTreeMap::new();
        for (name, ids) in rows {
            let ty = if handler_registry.item_parser(&name).is_some() {
                Some(self.ty(&name)?)
            } else {
                None
            };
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
                if self.is_of_another_form(ty.as_ref(), &name, &id, place.number)? {
                    let left: &mut u64 = left_out.entry(name.clone()).or_default();
                    *left = left.saturating_add(1);
                    continue;
                }
                let found = match &ty {
                    Some(ty) => self.row(ty, &id, place.number)?.map(|row| (&*name, row)),
                    None => self.earlier_row(&name, &id, place.number)?,
                };
                let Some((name, row)) = found else {
                    continue;
                };
                let Some(parse) = handler_registry.item_parser(name) else {
                    continue;
                };
                match parse(Value::Object(row)) {
                    Ok(item) => {
                        registry.get_or_create(name).insert(item.id(), item);
                    }
                    Err(error) => {
                        tracing::warn!(r#type = %name, %id, %error, "a replayed row does not decode");
                    }
                }
            }
        }
        for (name, rows) in left_out {
            tracing::error!(
                r#type = %name,
                rows,
                "a replay leaves out rows that had a form which this build does not read exactly"
            );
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
