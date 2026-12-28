//! Durable history query and replay support.

use std::{
    any::Any,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak, mpsc},
};

use chrono::{DateTime, Utc};

use crate::{
    common::with_id::{WithId, WithTypedId},
    core::capability::HistoryReading,
    hyphae::{
        Cell, CellImmutable, CellMutable, Gettable as _, Mutable, Signal, Watchable, WeakCell,
    },
    item::{AnyItem, Eventable},
    query::{
        QueryHandler, QueryWindowBuildArgs, ReadAccess, WindowedQuerySnapshot, WindowedQuerySource,
    },
    server::{
        HandlerRegistry,
        history_rights::{HistoryReader, Loaded, Look},
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType, QueryWindow},
};

/// A durable event returned by an entity-history lookup.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEvent {
    pub id: i64,
    pub created_at: DateTime<Utc>,
    pub event: MEvent,
}

impl WithId for HistoryEvent {
    fn id(&self) -> Arc<str> {
        self.id.to_string().into()
    }
}

impl WithTypedId for HistoryEvent {
    type Id = i64;

    fn typed_id(&self) -> Self::Id {
        self.id
    }
}

impl AnyItem for HistoryEvent {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn entity_type(&self) -> &'static str {
        Self::ENTITY_NAME_STATIC
    }

    fn equals(&self, other: &dyn AnyItem) -> bool {
        other.as_any().downcast_ref::<Self>() == Some(self)
    }
}

impl Eventable for HistoryEvent {
    const ENTITY_NAME_STATIC: &'static str = "HistoryEvent";
}

/// One bounded page from an entity's complete durable history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPage {
    pub events: Vec<HistoryEvent>,
    pub total_count: usize,
}

/// The newest end of an entity's durable history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryHead {
    /// The newest event.
    pub last: Option<HistoryEvent>,
    /// The newest event that stored a state. A deletion is none.
    pub state: Option<HistoryEvent>,
}

impl HistoryHead {
    /// The head as `page` has it, which was read from offset 0 with `limit`.
    /// `None` when older events could still have a part of it.
    #[must_use]
    pub fn in_first_page(page: &HistoryPage, limit: usize) -> Option<Self> {
        let state = page
            .events
            .iter()
            .find(|event| event.event.change_type == MEventType::SET);
        (state.is_some() || page.events.len() < limit).then(|| Self {
            last: page.events.first().cloned(),
            state: state.cloned(),
        })
    }
}

/// Typed identity of an entity whose durable event history is queried.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HistoryEntityKey {
    pub item_type: Arc<str>,
    pub item_id: Arc<str>,
}

/// Physical representations contributing to one logical entity's history.
pub struct EntityHistoryAliasRegistration {
    pub logical_type: &'static str,
    pub storage_types: &'static [&'static str],
}
inventory::collect!(EntityHistoryAliasRegistration);

#[must_use]
pub fn history_storage_types(kind: &str) -> Vec<String> {
    let mut kinds = vec![kind.to_owned()];
    for alias in inventory::iter::<EntityHistoryAliasRegistration> {
        if alias.logical_type == kind {
            kinds.extend(alias.storage_types.iter().map(|kind| (*kind).to_owned()));
        }
    }
    kinds.sort();
    kinds.dedup();
    kinds
}

/// A committed `PostgreSQL` history row observed through the backend's notify stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedHistoryEvent {
    pub key: HistoryEntityKey,
    pub row_id: i64,
}

impl HistoryEntityKey {
    #[must_use]
    pub fn new(item_type: impl Into<Arc<str>>, item_id: impl Into<Arc<str>>) -> Self {
        Self {
            item_type: item_type.into(),
            item_id: item_id.into(),
        }
    }
}

/// Live, server-windowed durable history for one entity, newest first.
///
/// The history of a row of a protected type goes to who may read the row now.
/// A deleted row is judged as it was last stored, under the parents that the
/// stores have now. Everybody else gets the answer for a row that never was.
#[myko_macros::myko_query(HistoryEvent, export = false)]
pub struct EntityHistory {
    pub item_type: String,
    pub item_id: Arc<str>,
}

impl EntityHistory {
    /// Build a history query from the entity's registered Rust type rather
    /// than duplicating its wire name at the call site.
    #[must_use]
    pub fn for_entity<T: Eventable>(item_id: impl Into<Arc<str>>) -> Self {
        Self {
            item_type: T::ENTITY_NAME_STATIC.to_string(),
            item_id: item_id.into(),
        }
    }
}

impl QueryHandler for EntityHistory {
    const ONLY_WINDOWED: bool = true;

    fn build_window(
        ctx: QueryWindowBuildArgs<Self>,
    ) -> Result<Option<WindowedQuerySource>, String> {
        let key = HistoryEntityKey::new(ctx.query.item_type.clone(), ctx.query.item_id.clone());
        Ok(Some(entity_history_window_source(
            &ctx.query_context,
            key,
            ctx.window,
        )?))
    }
}

/// One live page of a history.
struct HistoryWindow {
    reader: HistoryReader,
    state: Mutex<HistoryWindowState>,
}

struct HistoryWindowState {
    /// Where the answers go, once the first one is there.
    out: Option<WeakCell<Arc<WindowedQuerySnapshot>, CellMutable>>,
    read: ReadAccess,
    selection: QueryWindow,
    /// How many reads of the history were started.
    started: u64,
    /// The latest started read of those that came back.
    held: Option<Held>,
    /// The caller moved the window and has no answer for it yet.
    owed: bool,
    /// Whether the last answer was that of a row that never was.
    empty: bool,
    /// Whether [`HistoryWindow::read_later`] has a read to come.
    later: bool,
}

struct Held {
    started: u64,
    window: QueryWindow,
    loaded: Loaded,
    shown: bool,
}

impl HistoryWindow {
    fn lock(&self) -> MutexGuard<'_, HistoryWindowState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the page again, at `next` when the caller moved the window. No
    /// lock is held while the history is read.
    fn refresh(self: &Arc<Self>, next: Option<QueryWindow>) -> Result<(), String> {
        let (started, window, mut read) = {
            let mut state = self.lock();
            state.later = false;
            if let Some(next) = next {
                state.selection = next;
                state.owed = true;
            }
            state.started = state.started.wrapping_add(1);
            (state.started, state.selection.clone(), state.read.clone())
        };
        let loaded = self.reader.load(&window, &mut read)?;
        let mut state = self.lock();
        if state
            .held
            .as_ref()
            .is_none_or(|held| held.started < started)
        {
            state.held = Some(Held {
                started,
                window,
                loaded,
                shown: false,
            });
        }
        drop(state);
        self.show();
        Ok(())
    }

    /// The first answer, in the cell that gets the later ones.
    fn begin(self: &Arc<Self>) -> Cell<Arc<WindowedQuerySnapshot>, CellMutable> {
        let mut state = self.lock();
        let first = state
            .answer(&self.reader)
            .unwrap_or_else(|| WindowedQuerySnapshot {
                entries: Vec::new(),
                total_count: 0,
                window: Some(state.selection.clone()),
            });
        let out = Cell::new(Arc::new(first));
        state.out = Some(out.downgrade());
        self.read_later(state);
        out
    }

    /// Judge the page again and give the answer, if there is a new one.
    // The state is held until the batch has the answer.
    #[allow(clippy::significant_drop_tightening)]
    fn show(self: &Arc<Self>) {
        let mut state = self.lock();
        let Some(out) = state.out.as_ref().and_then(WeakCell::upgrade) else {
            return;
        };
        // So two looks answer in the order in which they judged.
        crate::hyphae::batch(move || {
            if let Some(answer) = state.answer(&self.reader) {
                out.set(Arc::new(answer));
            }
            self.read_later(state);
        });
    }

    /// Read the page that the last look found missing, on a thread of its own.
    /// The look can be a part of a write, which must not wait for a disk.
    fn read_later(self: &Arc<Self>, state: MutexGuard<'_, HistoryWindowState>) {
        static LATER: OnceLock<mpsc::Sender<Weak<HistoryWindow>>> = OnceLock::new();
        let wanted = state.later;
        drop(state);
        if !wanted {
            return;
        }
        let later = LATER.get_or_init(|| {
            let (ask, asked) = mpsc::channel::<Weak<Self>>();
            let started = std::thread::Builder::new()
                .name("myko-history-late".to_owned())
                .spawn(move || {
                    for window in asked {
                        if let Some(Err(error)) = window.upgrade().map(|it| it.refresh(None)) {
                            tracing::warn!(%error, "could not read a history that came into reach");
                        }
                    }
                });
            if let Err(error) = started {
                tracing::error!(%error, "no thread reads the histories that come into reach");
            }
            ask
        });
        drop(later.send(Arc::downgrade(self)));
    }
}

impl HistoryWindowState {
    /// The page if the caller may have it, else the page of a row that never
    /// was. `None` when the caller has that answer already: another one would
    /// tell that something happened to the row.
    fn answer(&mut self, reader: &HistoryReader) -> Option<WindowedQuerySnapshot> {
        let held = self.held.as_mut()?;
        let page = match reader.look(&held.loaded, &mut self.read) {
            Look::Page(page) => Some(page).filter(|page| page.total_count > 0),
            Look::Nothing => None,
            Look::ReadAgain => {
                self.later = true;
                // The page comes when it is read. What was shown goes now.
                if !held.shown {
                    return None;
                }
                None
            }
        };
        let owed = self.owed && held.window == self.selection;
        let news = if page.is_some() {
            !held.shown
        } else {
            !self.empty
        };
        if !owed && !news {
            return None;
        }
        self.owed &= !owed;
        self.empty = page.is_none();
        held.shown = page.is_some();
        Some(WindowedQuerySnapshot {
            entries: page
                .into_iter()
                .flat_map(|page| &page.events)
                .map(|event| {
                    let row: Arc<dyn AnyItem> = Arc::new(event.clone());
                    (event.id(), row)
                })
                .collect(),
            total_count: page.map_or(0, |page| page.total_count),
            window: Some(held.window.clone()),
        })
    }
}

fn entity_history_window_source(
    context: &crate::query::QueryBuildContext,
    key: HistoryEntityKey,
    initial_window: QueryWindow,
) -> Result<WindowedQuerySource, String> {
    let (reader, read) = context.__history_reader(key)?;
    let places = reader.places(&read);
    let window = Arc::new(HistoryWindow {
        reader,
        state: Mutex::new(HistoryWindowState {
            out: None,
            read,
            selection: initial_window,
            started: 0,
            held: None,
            owed: false,
            empty: true,
            later: false,
        }),
    });

    let for_commits = window.clone();
    let committed = context.committed_history_event();
    // A subscription begins with the last value. The first read below knows
    // that event. To read for it as well would take longer exactly when the
    // last write of anybody was one to this row.
    let known = committed.get();
    let commits = committed.subscribe(move |signal| {
        let Signal::Value(committed) = signal else {
            return;
        };
        let Some(committed) = committed.as_ref() else {
            return;
        };
        if known
            .as_ref()
            .is_some_and(|known| Arc::ptr_eq(known, committed))
        {
            return;
        }
        let reader = &for_commits.reader;
        if committed.key.item_id != reader.key().item_id
            || !reader
                .kinds()
                .iter()
                .any(|kind| kind.as_str() == committed.key.item_type.as_ref())
        {
            return;
        }
        if let Err(error) = for_commits.refresh(None) {
            tracing::warn!(%error, "could not refresh entity history window");
        }
    });
    let moves: Vec<_> = places
        .iter()
        .map(|place| {
            let for_moves = window.clone();
            place.noted().subscribe(move |_| for_moves.show())
        })
        .collect();
    window.refresh(None)?;
    let snapshots = window.begin();
    snapshots.own(commits);
    for moved in moves {
        snapshots.own(moved);
    }

    let set_window = move |next: Option<QueryWindow>| {
        let Some(next) = next else {
            return;
        };
        if let Err(error) = window.refresh(Some(next)) {
            tracing::warn!(%error, "could not move entity history window");
        }
    };

    Ok(WindowedQuerySource::new(snapshots.lock(), set_window))
}

/// Provider for replaying historical events into a temporary `StoreRegistry`.
///
/// Implemented by the server layer (e.g., `PostgresHistoryReplayProvider`)
/// to enable point-in-time snapshots without coupling myko to a
/// specific persistence backend.
pub trait HistoryReplayProvider: Send + Sync {
    /// Opaque durable-history identity, compared internally with routed persisters.
    fn history_identity(&self) -> Option<String> {
        None
    }

    /// Check a durable, internally authored undo boundary by migration id.
    /// # Errors
    /// Returns an error if boundary storage is unsupported or unavailable.
    fn undo_boundary_exists(&self, _id: &str) -> Result<bool, String> {
        Err("undo history boundaries are unsupported".into())
    }

    /// Check whether a transaction already has any durable events.
    /// # Errors
    /// Returns an error when the backend cannot establish freshness.
    fn transaction_exists(&self, _tx: &str) -> Result<bool, String> {
        Err("transaction history is unsupported".into())
    }

    /// Load one repeatable snapshot of a transaction, prior states and latest revisions.
    /// # Errors
    /// Returns an error when history is missing or unsupported.
    fn transaction_history(&self, _tx: &str) -> Result<super::TransactionHistory, String> {
        Err("transaction history is unsupported".into())
    }

    /// Load history ignoring newer transactions already included in a checked undo range.
    /// # Errors
    /// Returns an error when range planning is unsupported or history cannot be read.
    fn transaction_history_excluding(
        &self,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<super::TransactionHistory, String> {
        if ignored.is_empty() {
            self.transaction_history(tx)
        } else {
            Err("transaction range planning is unsupported".into())
        }
    }

    /// As [`Self::transaction_history_excluding`], for the transaction that
    /// `user` made. Clients choose the ids, so two users can use the same one.
    /// A backend that tells them apart gives this user's. When this user made
    /// none, it can give the one of another user, and its author says whose it
    /// is. `ignored` are transactions of the same user.
    /// # Errors
    /// Returns the errors of [`Self::transaction_history_excluding`].
    fn user_transaction_history(
        &self,
        _user: &crate::identity::UserId,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<super::TransactionHistory, String> {
        self.transaction_history_excluding(tx, ignored)
    }

    /// Select the latest original authored transaction not already reversed.
    /// # Errors
    /// Returns a backend error rather than an empty successful history.
    fn latest_user_transaction(
        &self,
        _user: &crate::identity::UserId,
    ) -> Result<Option<Arc<str>>, String> {
        Err("user transaction history is unsupported".into())
    }

    /// Page original, completed, unreversed transactions in originating order.
    /// # Errors
    /// Returns an error when selection is unsupported or history cannot be read.
    fn user_transaction_page(
        &self,
        _user: &crate::identity::UserId,
        _before_first_id: Option<i64>,
        _limit: usize,
    ) -> Result<Vec<super::UserTransaction>, String> {
        Err("user transaction paging is unsupported".into())
    }

    /// Read the last event for an entity at or before a durable log revision.
    /// Includes tombstones, allowing callers to recover historical ownership.
    /// # Errors
    /// Returns an error when lookup is unsupported or history is unreadable.
    fn entity_event_at(
        &self,
        _key: &HistoryEntityKey,
        _row_id: i64,
    ) -> Result<Option<MEvent>, String> {
        Err("historical entity lookup is unsupported".into())
    }

    /// Subscribe to filtered durable replay followed by live committed changes.
    /// Poll the blocking subscription off the reactive thread.
    ///
    /// # Errors
    /// Returns an error if subscriptions are unsupported or the filter is invalid.
    fn subscribe_history(
        &self,
        filter: super::HistoryFilter,
    ) -> Result<Box<dyn super::HistorySubscription>, String> {
        let _ = filter;
        Err("History subscriptions are not supported by this provider".to_string())
    }

    /// Bounded, shared in-memory undo metadata for one authenticated actor.
    /// # Errors
    /// Returns an error when the backend has no live undo projection.
    fn undo_list_source(
        &self,
        _user: &crate::identity::UserId,
    ) -> Result<Cell<Arc<crate::entities::undo::UndoLogSnapshot>, CellImmutable>, String> {
        Err("live undo metadata is unsupported".into())
    }

    /// Latest committed history row observed through the backend notification stream.
    fn committed_history_event(&self) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
        Cell::new(None).lock()
    }

    /// Load one window from an entity's durable history, newest first.
    ///
    /// # Errors
    ///
    /// Returns an error when history is unsupported or the page cannot be
    /// read.
    fn entity_history_page(
        &self,
        key: &HistoryEntityKey,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        let _ = (key, window);
        Err("Entity history is not supported by this provider".to_string())
    }

    /// Load the newest end of an entity's durable history.
    ///
    /// It is read to judge who may have the history, also for those who may
    /// not and for a row that has none. A backend should answer it in a time
    /// that does not grow with the number of events. This one reads pages.
    ///
    /// # Errors
    ///
    /// Returns an error when history is unsupported or cannot be read.
    fn entity_history_head(&self, key: &HistoryEntityKey) -> Result<HistoryHead, String> {
        let mut limit = 1_usize;
        loop {
            let page = self.entity_history_page(key, &QueryWindow { offset: 0, limit })?;
            if let Some(head) = HistoryHead::in_first_page(&page, limit) {
                return Ok(head);
            }
            limit = limit.saturating_mul(2);
        }
    }

    /// Replay all events with `created_at <= until` into a fresh `StoreRegistry`.
    ///
    /// `until` is an ISO 8601 timestamp string.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn replay_to_store(
        &self,
        until: &str,
        handler_registry: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String>;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::{
        query::{QueryBuildContext, QueryContext},
        request::RequestContext,
        search::SearchIndex,
        server::{
            HandlerRegistry, MykoServerContext, MykoServerRuntime, PersisterRouter,
            RelationshipManager,
        },
    };

    struct TestHistoryProvider {
        rows: Mutex<Vec<HistoryEvent>>,
        committed: Cell<Option<Arc<CommittedHistoryEvent>>, CellMutable>,
        reads: AtomicUsize,
    }

    impl TestHistoryProvider {
        fn new(rows: Vec<HistoryEvent>) -> Self {
            Self {
                rows: Mutex::new(rows),
                committed: Cell::new(None),
                reads: AtomicUsize::new(0),
            }
        }

        fn commit(&self, key: HistoryEntityKey, event: HistoryEvent) {
            let row_id = event.id;
            self.rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(0, event);
            self.committed
                .set(Some(Arc::new(CommittedHistoryEvent { key, row_id })));
        }
    }

    impl HistoryReplayProvider for TestHistoryProvider {
        fn committed_history_event(
            &self,
        ) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
            self.committed.clone().lock()
        }

        fn entity_history_page(
            &self,
            _key: &HistoryEntityKey,
            window: &QueryWindow,
        ) -> Result<HistoryPage, String> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let rows = self
                .rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let total_count = rows.len();
            let start = window.offset.min(total_count);
            let end = start.saturating_add(window.limit).min(total_count);
            let Some(events) = rows.get(start..end) else {
                return Err(format!(
                    "invalid history window {start}..{end} for {total_count} rows"
                ));
            };
            let events = events.to_vec();
            drop(rows);
            Ok(HistoryPage {
                events,
                total_count,
            })
        }

        fn replay_to_store(
            &self,
            _until: &str,
            _handler_registry: &HandlerRegistry,
        ) -> Result<Arc<StoreRegistry>, String> {
            Err("unused in history-window tests".to_string())
        }
    }

    fn history_event(id: i64) -> HistoryEvent {
        HistoryEvent {
            id,
            created_at: DateTime::from_timestamp(id, 0).unwrap_or_default(),
            event: MEvent {
                item: json!({ "id": "entity-1", "value": id }),
                change_type: MEventType::SET,
                item_type: "TestEntity".into(),
                created_at: format!("event-{id}").into(),
                tx: format!("tx-{id}").into(),
                source_id: None,
            },
        }
    }

    #[cfg(feature = "typegen")]
    #[test]
    fn rust_only_history_query_stays_out_of_typegen() {
        let catalog = crate::codegen_types::TypegenCatalog::collect(env!("CARGO_CRATE_NAME"));

        assert!(
            catalog
                .queries
                .iter()
                .all(|query| query.query_id != "EntityHistory")
        );
        assert!(
            catalog
                .types
                .iter()
                .all(|registration| registration.type_name != "HistoryEvent")
        );
    }

    fn query_context(provider: Arc<TestHistoryProvider>) -> QueryBuildContext {
        let host_id = Uuid::new_v4();
        let registry = Arc::new(StoreRegistry::new());
        let server = Arc::new(MykoServerContext::new(
            host_id,
            registry.clone(),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(PersisterRouter::default()),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: Some(provider),
            },
        ));
        QueryBuildContext::new(
            Arc::new(QueryContext {
                req: Arc::new(RequestContext::from_client(
                    "history-test".into(),
                    "client-test".into(),
                    host_id,
                )),
            }),
            registry,
            Some(server),
        )
    }

    #[test]
    fn history_window_pages_at_the_provider_and_refreshes_matching_commits() {
        let provider = Arc::new(TestHistoryProvider::new(vec![
            history_event(3),
            history_event(2),
            history_event(1),
        ]));
        let key = HistoryEntityKey::new("TestEntity", "entity-1");
        let source = entity_history_window_source(
            &query_context(provider.clone()),
            key.clone(),
            QueryWindow {
                offset: 0,
                limit: 2,
            },
        );
        assert!(source.is_ok());
        let Ok(source) = source else {
            return;
        };

        let initial = source.snapshots().get();
        assert_eq!(initial.total_count, 3);
        assert_eq!(
            initial
                .entries
                .iter()
                .map(|(id, _)| id.as_ref())
                .collect::<Vec<_>>(),
            vec!["3", "2"]
        );
        assert_eq!(provider.reads.load(Ordering::Relaxed), 1);

        source.set_window(Some(QueryWindow {
            offset: 2,
            limit: 2,
        }));
        let older = source.snapshots().get();
        assert_eq!(
            older
                .entries
                .iter()
                .map(|(id, _)| id.as_ref())
                .collect::<Vec<_>>(),
            vec!["1"]
        );

        provider.committed.set(Some(Arc::new(CommittedHistoryEvent {
            key: HistoryEntityKey::new("OtherEntity", "entity-1"),
            row_id: 99,
        })));
        assert_eq!(provider.reads.load(Ordering::Relaxed), 2);

        provider.commit(key, history_event(4));
        let refreshed = source.snapshots().get();
        assert_eq!(refreshed.total_count, 4);
        assert_eq!(
            refreshed
                .entries
                .iter()
                .map(|(id, _)| id.as_ref())
                .collect::<Vec<_>>(),
            vec!["2", "1"]
        );
        assert_eq!(provider.reads.load(Ordering::Relaxed), 3);
    }
}
