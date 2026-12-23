//! `PostgreSQL` producer and consumer for the cell-based server.
//!
//! Architecture:
//! - Producer persists `MEvent` rows into a durable table.
//! - Consumer replays table rows (catch-up), then follows new inserts via LISTEN/NOTIFY.

use std::{
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ::postgres::{Client, Config as PgClientConfig, NoTls};
use chrono::{DateTime, Utc};
use confique::Config as _;
use myko::{
    event::{MEvent, MEventType},
    hyphae::{Cell, CellImmutable, CellMutable, Mutable},
    server::{
        CheckedPersistError, CommittedHistoryEvent, EventRecord, HandlerRegistry, HistoryEntityKey,
        HistoryEvent, HistoryPage, LogId, LogLoad, LogRow, LogTail, MykoServerContext,
        PersistError, PersistHealth, Persister, RevisionGuard,
    },
    store::StoreRegistry,
    wire::QueryWindow,
};
use postgres::fallible_iterator::FallibleIterator;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

mod history_feed;
mod oauth_store;
mod saga_cursor;
mod schema;
mod tail_gaps;
mod transactions;
mod undo_list;

pub use oauth_store::PostgresOAuthStore;
use saga_cursor::SagaCursor;
pub(crate) use saga_cursor::SagaCursorSetup;
pub use schema::{REQUIRED_SCHEMA_VERSION, SCHEMA_VERSION, SchemaError, migrate};
use schema::{check_server_settings, ensure_schema};
use tail_gaps::{GAP_TTL, SNAPSHOT_GAP_WINDOW, TailGaps};

const PG_KEEPALIVE_IDLE_SECS: u64 = 30;
const PG_KEEPALIVE_INTERVAL_SECS: u64 = 10;
const PG_KEEPALIVE_RETRIES: u32 = 3;
const PG_PRODUCER_MAX_BATCH: usize = 256;
const PG_FETCH_BATCH: i64 = 1000;
/// Least time between lookups of ids the tail has passed but not yet seen.
const PG_GAP_RECHECK: Duration = Duration::from_millis(100);

/// `PostgreSQL` configuration.
#[derive(Debug, Clone)]
pub struct PostgresConfig {
    /// `PostgreSQL` connection URL.
    pub url: String,
    /// Events table name.
    pub table: String,
    /// LISTEN/NOTIFY channel name.
    pub channel: String,
}

/// Persisted event row fetched from Postgres.
#[derive(Debug, Clone)]
pub struct PersistedEvent {
    pub id: i64,
    pub created_at: String,
    pub event: MEvent,
}

impl PostgresConfig {
    /// Load the `PostgreSQL` settings from the process environment.
    ///
    /// The URL is optional because Myko can still be used with an in-memory
    /// persister. When it is present, all values are parsed before the config
    /// reaches the server runtime.
    ///
    /// # Errors
    ///
    /// Returns the configuration error if an environment value cannot be
    /// loaded or parsed.
    pub fn try_from_env() -> Result<Option<Self>, confique::Error> {
        let values = PostgresEnvironment::builder().env().load()?;
        let Some(url) = values.url else {
            return Ok(None);
        };

        Ok(Some(Self {
            url,
            table: values.table,
            channel: values.channel,
        }))
    }

    /// Create config from environment.
    ///
    /// - `MYKO_POSTGRES_URL` (required)
    /// - `MYKO_POSTGRES_TABLE` (optional, default `myko_events`)
    /// - `MYKO_POSTGRES_CHANNEL` (optional, default `myko_events_notify`)
    #[must_use]
    pub fn from_env() -> Option<Self> {
        Self::try_from_env().ok().flatten()
    }
}

#[derive(confique::Config)]
struct PostgresEnvironment {
    #[config(env = "MYKO_POSTGRES_URL")]
    url: Option<String>,
    #[config(env = "MYKO_POSTGRES_TABLE", default = "myko_events")]
    table: String,
    #[config(env = "MYKO_POSTGRES_CHANNEL", default = "myko_events_notify")]
    channel: String,
}

pub(crate) fn postgres_catch_up_timeout_from_env() -> Result<Option<Duration>, String> {
    crate::time_limits::POSTGRES_CATCH_UP_TIMEOUT.try_from_env()
}

/// Read API for durable event history (windback/replay providers).
pub struct PostgresHistoryStore {
    config: PostgresConfig,
}

impl PostgresHistoryStore {
    /// Create a history store and ensure schema exists.
    ///
    /// # Errors
    ///
    /// Returns an error when configured identifiers are invalid.
    pub fn new(config: PostgresConfig) -> Result<Self, String> {
        validate_ident(&config.table)?;
        validate_ident(&config.channel)?;
        Ok(Self { config })
    }

    /// Read durable envelopes without discarding provenance. Legacy rows return
    /// None; metadata is correlation evidence, never verified user identity.
    ///
    /// # Errors
    /// Returns an error when `PostgreSQL` cannot be queried or a row is invalid.
    pub fn load_records_after_id(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<(i64, EventRecord)>, String> {
        let mut client = connect_pg_client(&self.config, "history(load_records_after_id)")?;
        let sql = format!(
            "SELECT id, event::text FROM {} WHERE id > $1 ORDER BY id ASC LIMIT $2",
            qi(&self.config.table)
        );
        client
            .query(&sql, &[&after_id, &limit])
            .map_err(|e| format!("history query failed: {e}"))?
            .into_iter()
            .map(|row| {
                let id: i64 = row.get(0);
                let json: String = row.get(1);
                serde_json::from_str(&json)
                    .map(|record| (id, record))
                    .map_err(|e| format!("invalid history record id={id}: {e}"))
            })
            .collect()
    }

    /// Read events with `id > after_id`, ascending.
    ///
    /// # Errors
    ///
    /// Returns an error when `PostgreSQL` cannot be queried or a row is invalid.
    pub fn load_after_id(&self, after_id: i64, limit: i64) -> Result<Vec<PersistedEvent>, String> {
        let mut client = connect_pg_client(&self.config, "history(load_after_id)")?;
        let sql = format!(
            "SELECT id, created_at, event::text FROM {} WHERE id > $1 ORDER BY id ASC LIMIT $2",
            qi(&self.config.table)
        );
        let rows = client
            .query(&sql, &[&after_id, &limit])
            .map_err(|e| format!("history query failed: {e}"))?;
        rows.into_iter()
            .map(row_to_persisted_event)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Read events with `id > after_id` and `created_at <= until`, ascending.
    ///
    /// # Errors
    ///
    /// Returns an error when the timestamp is invalid or `PostgreSQL` cannot be queried.
    pub fn load_until(
        &self,
        after_id: i64,
        until: &str,
        limit: i64,
    ) -> Result<Vec<PersistedEvent>, String> {
        let mut client = connect_pg_client(&self.config, "history(load_until)")?;
        // NOTE(ts): Validate timestamp format to prevent SQL injection
        if !until
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-.:+TZ ".contains(c))
        {
            return Err(format!("Invalid timestamp format: {until}"));
        }
        let sql = format!(
            "SELECT id, created_at, event::text FROM {} WHERE id > {} AND created_at <= '{}'::timestamptz ORDER BY id ASC LIMIT {}",
            qi(&self.config.table),
            after_id,
            until,
            limit
        );
        let rows = client
            .query(&sql, &[])
            .map_err(|e| format!("history query failed: {e}"))?;
        rows.into_iter()
            .map(row_to_persisted_event)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Read events in a time window, ascending.
    ///
    /// # Errors
    ///
    /// Returns an error when `PostgreSQL` cannot be queried or a row is invalid.
    pub fn load_between(
        &self,
        from_iso: &str,
        to_iso: &str,
        limit: i64,
    ) -> Result<Vec<PersistedEvent>, String> {
        let mut client = connect_pg_client(&self.config, "history(load_between)")?;
        let sql = format!(
            "SELECT id, created_at, event::text FROM {} WHERE created_at >= $1::timestamptz AND created_at <= $2::timestamptz ORDER BY id ASC LIMIT $3",
            qi(&self.config.table)
        );
        let rows = client
            .query(&sql, &[&from_iso, &to_iso, &limit])
            .map_err(|e| format!("history query failed: {e}"))?;
        rows.into_iter()
            .map(row_to_persisted_event)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Read durable events for one entity, newest first.
    ///
    /// # Errors
    ///
    /// Returns an error when `PostgreSQL` cannot count, read, or decode the
    /// requested history page.
    pub fn load_entity_history_page(
        &self,
        item_type: &str,
        item_id: &str,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        let item_types = myko::server::history_storage_types(item_type);
        let mut client = connect_pg_client(&self.config, "history(entity)")?;
        let count_sql = format!(
            "SELECT COUNT(*)::bigint FROM {} WHERE item_type = ANY($1) AND item_id = $2",
            qi(&self.config.table)
        );
        let total_count: i64 = client
            .query_one(&count_sql, &[&item_types, &item_id])
            .map_err(|e| format!("history count query failed: {e}"))?
            .get(0);
        let total_count = usize::try_from(total_count)
            .map_err(|_| "history row count does not fit usize".to_string())?;
        let sql = format!(
            "SELECT id, created_at, event::text FROM {} WHERE item_type = ANY($1) AND item_id = $2 ORDER BY id DESC LIMIT $3 OFFSET $4",
            qi(&self.config.table)
        );
        let limit = i64::try_from(window.limit)
            .map_err(|_| "history page size is too large".to_string())?;
        let offset = i64::try_from(window.offset)
            .map_err(|_| "history page offset is too large".to_string())?;
        let rows = client
            .query(&sql, &[&item_types, &item_id, &limit, &offset])
            .map_err(|e| format!("history query failed: {e}"))?;
        let events = rows
            .into_iter()
            .map(|row| {
                let id: i64 = row.get(0);
                let created_at: DateTime<Utc> = row.get(1);
                let event_json: String = row.get(2);
                let event = MEvent::from_str_trim(&event_json)
                    .map_err(|e| format!("invalid history event payload for id={id}: {e}"))?;
                Ok(HistoryEvent {
                    id,
                    created_at,
                    event,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(HistoryPage {
            events,
            total_count,
        })
    }
}

/// `HistoryReplayProvider` backed by `PostgresHistoryStore`.
pub struct PostgresHistoryReplayProvider {
    undo_list: Arc<undo_list::Source>,
    config: PostgresConfig,
    committed: Cell<Option<Arc<CommittedHistoryEvent>>, CellMutable>,
}

impl PostgresHistoryReplayProvider {
    #[must_use]
    pub fn new(config: PostgresConfig) -> Self {
        let undo_list = undo_list::Source::shared(&config);
        Self {
            undo_list,
            config,
            committed: Cell::new(None),
        }
    }

    fn observe_committed(&self, key: HistoryEntityKey, row_id: i64) {
        self.committed
            .set(Some(Arc::new(CommittedHistoryEvent { key, row_id })));
    }
}

impl myko::server::HistoryReplayProvider for PostgresHistoryReplayProvider {
    fn undo_list_source(
        &self,
        user: &myko::identity::UserId,
    ) -> Result<Cell<Arc<myko::entities::undo::UndoLogSnapshot>, CellImmutable>, String> {
        Ok(self.undo_list.watch(user.as_ref()))
    }
    fn undo_boundary_exists(&self, id: &str) -> Result<bool, String> {
        PostgresHistoryStore::new(self.config.clone())?.undo_boundary_exists(id)
    }

    fn history_identity(&self) -> Option<String> {
        Some(format!(
            "postgres:{}:{}",
            self.config.url, self.config.table
        ))
    }

    fn transaction_exists(&self, tx: &str) -> Result<bool, String> {
        PostgresHistoryStore::new(self.config.clone())?.transaction_exists(tx)
    }

    fn transaction_history(&self, tx: &str) -> Result<myko::server::TransactionHistory, String> {
        PostgresHistoryStore::new(self.config.clone())?.transaction_history(tx)
    }

    fn transaction_history_excluding(
        &self,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<myko::server::TransactionHistory, String> {
        PostgresHistoryStore::new(self.config.clone())?.transaction_history_excluding(tx, ignored)
    }

    fn latest_user_transaction(
        &self,
        user: &myko::identity::UserId,
    ) -> Result<Option<Arc<str>>, String> {
        PostgresHistoryStore::new(self.config.clone())?.latest_user_transaction(user)
    }

    fn user_transaction_page(
        &self,
        user: &myko::identity::UserId,
        before_first_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<myko::server::UserTransaction>, String> {
        PostgresHistoryStore::new(self.config.clone())?.user_transaction_page(
            user,
            before_first_id,
            limit,
        )
    }

    fn entity_event_at(
        &self,
        key: &myko::server::HistoryEntityKey,
        row_id: i64,
    ) -> Result<Option<MEvent>, String> {
        PostgresHistoryStore::new(self.config.clone())?.entity_event_at(key, row_id)
    }

    fn subscribe_history(
        &self,
        filter: myko::server::HistoryFilter,
    ) -> Result<Box<dyn myko::server::HistorySubscription>, String> {
        validate_ident(&self.config.table)?;
        validate_ident(&self.config.channel)?;
        Ok(Box::new(history_feed::PostgresHistorySubscription::new(
            self.config.clone(),
            filter,
        )))
    }

    fn committed_history_event(&self) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
        self.committed.clone().lock()
    }

    fn entity_history_page(
        &self,
        key: &HistoryEntityKey,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        PostgresHistoryStore::new(self.config.clone())?.load_entity_history_page(
            &key.item_type,
            &key.item_id,
            window,
        )
    }

    fn replay_to_store(
        &self,
        until: &str,
        handler_registry: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        eprintln!(
            "[HistoryReplay] loading snapshot as of {} from {}",
            until, self.config.url
        );

        // NOTE(ts): Validate timestamp format to prevent SQL injection
        if !until
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-.:+TZ ".contains(c))
        {
            return Err(format!("Invalid timestamp format: {until}"));
        }

        let mut client = connect_pg_client(&self.config, "history_replay")?;
        let table = qi(&self.config.table);
        let registry = StoreRegistry::new();

        // NOTE(ts): Use DISTINCT ON to get the latest event per entity as of the
        // timestamp, same approach as the bootstrap snapshot but time-bounded.
        // Only include entities whose latest event is a SET (not deleted).
        let sql = format!(
            "
            WITH latest AS (
                SELECT DISTINCT ON (item_type, item_id)
                    id, change_type
                FROM {table}
                WHERE created_at <= '{until}'::timestamptz
                ORDER BY item_type, item_id, id DESC
            )
            SELECT e.event::text
            FROM latest
            JOIN {table} e ON e.id = latest.id
            WHERE latest.change_type = 'SET'
            ORDER BY e.id ASC
            "
        );

        let rows = client
            .query(&sql, &[])
            .map_err(|e| format!("history snapshot query failed: {e}"))?;

        let mut count = 0usize;
        for row in &rows {
            let event_json: String = row.get(0);
            match MEvent::from_str_trim(&event_json) {
                Ok(event) => {
                    if let Some(parse) = handler_registry.item_parser(&event.item_type)
                        && let Ok(item) = parse(event.item.clone())
                    {
                        let store = registry.get_or_create(&event.item_type);
                        store.insert(item.id(), item);
                        count = count.saturating_add(1);
                    }
                }
                Err(err) => {
                    eprintln!("[HistoryReplay] invalid event row: {err}");
                }
            }
        }

        eprintln!(
            "[HistoryReplay] loaded {} entities from {} rows as of {}",
            count,
            rows.len(),
            until
        );

        Ok(Arc::new(registry))
    }
}

enum ProducerRequest {
    Event(
        EventRecord,
        Option<Arc<myko::entities::undo::UndoPreviewInput>>,
    ),
    Barrier(flume::Sender<()>),
    /// Records written together, only if the guarded item's newest row in the
    /// log still has the expected revision.
    Checked {
        records: Vec<EventRecord>,
        guard: RevisionGuard,
        reply: flume::Sender<Result<(), CheckedPersistError>>,
    },
    Complete {
        tx: String,
        user: String,
    },
}

/// Handle to the `PostgreSQL` producer.
#[derive(Clone)]
pub struct PostgresProducerHandle {
    sender: flume::Sender<ProducerRequest>,
    host_id: Uuid,
    config: PostgresConfig,
    health: Arc<PersistHealth>,
}

impl PostgresProducerHandle {
    /// Persist an event. Enqueues to the background producer thread and
    /// returns immediately. Returns Err only if the channel is full (backpressure).
    ///
    /// # Errors
    ///
    /// Returns an error when the producer thread is unavailable.
    pub fn produce(&self, event: MEvent) -> Result<(), PersistError> {
        self.produce_record(EventRecord {
            event,
            provenance: None,
        })
    }

    fn produce_record(&self, record: EventRecord) -> Result<(), PersistError> {
        self.produce_record_with_preview(record, None)
    }
    fn produce_record_with_preview(
        &self,
        mut record: EventRecord,
        preview: Option<Arc<myko::entities::undo::UndoPreviewInput>>,
    ) -> Result<(), PersistError> {
        // Caller labels are untrusted. PostgreSQL JSONB cannot encode NUL,
        // and retrying such a sidecar would poison an otherwise valid batch.
        if record.provenance.as_ref().is_some_and(|provenance| {
            provenance.request_tx.contains('\0')
                || provenance
                    .actor_user_id
                    .as_ref()
                    .is_some_and(|user| user.as_ref().contains('\0'))
                || provenance
                    .undo_of_tx
                    .as_ref()
                    .is_some_and(|tx| tx.contains('\0'))
                || provenance.command_id.contains('\0')
                || provenance
                    .unverified_client_id
                    .as_ref()
                    .is_some_and(|id| id.contains('\0'))
                || provenance.lineage.iter().any(|entry| entry.contains('\0'))
        }) {
            let message = "operation provenance contains unsupported null bytes".to_string();
            self.health.record_dropped(message.clone());
            return Err(PersistError {
                entity_type: record.event.item_type,
                message,
            });
        }
        let event = &mut record.event;
        if event.source_id.is_none() {
            event.source_id = Some(std::sync::Arc::from(self.host_id.to_string()));
        }
        let entity_type = event.item_type.clone();
        if self
            .sender
            .send(ProducerRequest::Event(record, preview))
            .is_ok()
        {
            self.health.record_enqueue();
            Ok(())
        } else {
            let msg = "Postgres producer thread not running".to_string();
            self.health.record_dropped(msg.clone());
            Err(PersistError {
                entity_type,
                message: msg,
            })
        }
    }
}

impl Persister for PostgresProducerHandle {
    fn wants_undo_preview(&self) -> bool {
        true
    }
    fn persist_record_with_preview(
        &self,
        record: EventRecord,
        preview: Option<Arc<myko::entities::undo::UndoPreviewInput>>,
    ) -> Result<(), PersistError> {
        self.produce_record_with_preview(record, preview)
    }

    fn history_identity(&self) -> Option<String> {
        Some(format!(
            "postgres:{}:{}",
            self.config.url, self.config.table
        ))
    }

    fn complete_transaction(&self, tx: &str, user: &myko::identity::UserId) -> Result<(), String> {
        self.sender
            .send(ProducerRequest::Complete {
                tx: tx.to_owned(),
                user: user.to_string(),
            })
            .map_err(|_| "Postgres producer stopped".to_owned())
    }

    fn tails_own_rows(&self) -> bool {
        true
    }

    fn persist_checked(
        &self,
        mut records: Vec<EventRecord>,
        guard: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        for record in &mut records {
            if record.provenance.as_ref().is_some_and(|provenance| {
                provenance.request_tx.contains('\0')
                    || provenance
                        .actor_user_id
                        .as_ref()
                        .is_some_and(|user| user.as_ref().contains('\0'))
                    || provenance
                        .undo_of_tx
                        .as_ref()
                        .is_some_and(|tx| tx.contains('\0'))
                    || provenance.command_id.contains('\0')
                    || provenance
                        .unverified_client_id
                        .as_ref()
                        .is_some_and(|id| id.contains('\0'))
                    || provenance.lineage.iter().any(|entry| entry.contains('\0'))
            }) {
                return Err(CheckedPersistError::Failed(PersistError {
                    entity_type: record.event.item_type.clone(),
                    message: "operation provenance contains unsupported null bytes".into(),
                }));
            }
            if record.event.source_id.is_none() {
                record.event.source_id = Some(Arc::from(self.host_id.to_string()));
            }
        }
        let (reply, answer) = flume::bounded(1);
        let unavailable = |message: String| {
            CheckedPersistError::Failed(PersistError {
                entity_type: guard.entity_type.clone(),
                message,
            })
        };
        self.sender
            .send(ProducerRequest::Checked {
                records,
                guard: guard.clone(),
                reply,
            })
            .map_err(|_| unavailable("Postgres producer thread not running".into()))?;
        // Past this wait the producer drops the request unless it already
        // began, so a timed-out write is normally never inserted late.
        crate::time_limits::POSTGRES_FLUSH_TIMEOUT
            .recv(&answer)
            .map_err(|_| {
                unavailable(format!(
                    "timed out waiting for durable PostgreSQL persistence (raise {})",
                    crate::time_limits::POSTGRES_FLUSH_TIMEOUT.env()
                ))
            })?
    }

    fn flush(&self) -> Result<(), String> {
        let (tx, rx) = flume::bounded(1);
        self.sender
            .send(ProducerRequest::Barrier(tx))
            .map_err(|_| "Postgres producer stopped".to_owned())?;
        crate::time_limits::POSTGRES_FLUSH_TIMEOUT
            .recv(&rx)
            .map_err(|_| {
                format!(
                    "timed out waiting for durable PostgreSQL persistence (raise {})",
                    crate::time_limits::POSTGRES_FLUSH_TIMEOUT.env()
                )
            })
    }

    fn persist_record(&self, record: EventRecord) -> Result<(), PersistError> {
        self.produce_record(record)
    }

    fn supports_provenance(&self) -> bool {
        true
    }

    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.produce(event)
    }

    fn health(&self) -> Arc<PersistHealth> {
        self.health.clone()
    }

    fn startup_healthcheck(&self) -> Result<(), String> {
        validate_ident(&self.config.table)?;
        validate_ident(&self.config.channel)?;
        Ok(())
    }
}

/// `PostgreSQL` producer — background thread with fail-fast error propagation.
pub struct PostgresProducer {
    handle: PostgresProducerHandle,
}

impl PostgresProducer {
    /// Create a new `PostgreSQL` producer.
    ///
    /// # Errors
    ///
    /// Returns an error when configured identifiers are invalid.
    pub fn new(config: &PostgresConfig, host_id: Uuid) -> Result<Self, String> {
        validate_ident(&config.table)?;
        validate_ident(&config.channel)?;

        let health = Arc::new(PersistHealth::default());
        let (tx, rx) = flume::unbounded::<ProducerRequest>();
        let cfg = config.clone();
        let thread_health = health.clone();
        std::thread::spawn(move || run_producer_loop(&cfg, &rx, &thread_health));

        Ok(Self {
            handle: PostgresProducerHandle {
                sender: tx,
                host_id,
                config: config.clone(),
                health,
            },
        })
    }

    /// Get a shareable persister handle.
    #[must_use]
    pub fn handle(&self) -> PostgresProducerHandle {
        self.handle.clone()
    }
}

fn run_producer_loop(
    config: &PostgresConfig,
    rx: &flume::Receiver<ProducerRequest>,
    health: &Arc<PersistHealth>,
) {
    let undo_list = undo_list::Source::shared(config);
    let mut client: Option<Client> = None;
    let mut batch = Vec::<EventRecord>::new();
    let mut previews = Vec::new();
    // Transactions whose last event is in `batch`, recorded together after it.
    let mut completes: Vec<(String, String)> = Vec::new();
    let mut pending: Option<ProducerRequest> = None;
    loop {
        if batch.is_empty() && completes.is_empty() && pending.is_none() {
            match rx.recv() {
                Ok(ProducerRequest::Event(record, preview)) => {
                    batch.push(record);
                    previews.push(preview);
                }
                Ok(ProducerRequest::Complete { tx, user }) => completes.push((tx, user)),
                Ok(request) => pending = Some(request),
                Err(_) => break,
            }
        }
        // NOTE(ts): A completion follows its transaction's events, so a batch
        // can carry on past it; only a barrier ends one early. Stopping at each
        // completion made every one-event command its own round trips.
        while pending.is_none() && batch.len() < PG_PRODUCER_MAX_BATCH {
            match rx.try_recv() {
                Ok(ProducerRequest::Event(record, preview)) => {
                    batch.push(record);
                    previews.push(preview);
                }
                Ok(ProducerRequest::Complete { tx, user }) => completes.push((tx, user)),
                Ok(request) => pending = Some(request),
                Err(_) => break,
            }
        }
        if client.is_none() {
            client = connect_producer_client(config);
        }
        let mut sequence = undo_list
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = if let Some(client) = client.as_mut() {
            insert_event_batch(client, config, &batch).and_then(|mut changes| {
                for (change, preview) in changes.iter_mut().zip(&previews) {
                    change.preview.clone_from(preview);
                }
                undo_list.records(&mut sequence, changes);
                record_completions(client, config, &completes).map(|completed| {
                    for (tx, user, first) in completed {
                        undo_list.complete(&mut sequence, &tx, &user, first);
                    }
                })
            })
        } else {
            health.record_error_no_dequeue("Postgres producer connection failed".into());
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        drop(sequence);
        match result {
            Ok(()) => {
                health.record_success_batch(u64::try_from(batch.len()).unwrap_or(u64::MAX));
                batch.clear();
                previews.clear();
                completes.clear();
                match pending.take() {
                    Some(ProducerRequest::Barrier(reply)) => {
                        let _ = reply.send(());
                    }
                    Some(request @ ProducerRequest::Checked { .. }) => {
                        pending = run_checked(&mut client, config, &undo_list, health, request);
                    }
                    _ => {}
                }
            }
            Err(error) => {
                let message =
                    format_pg_error("persist transaction history", Some(&config.url), &error);
                // NOTE(ts): The batch stays queued and retries; without this log a schema problem
                // only surfaces as a flush timeout far from its cause.
                error!("{message}");
                health.record_error_no_dequeue(message);
                client = None;
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Run one checked write and answer its caller. Returns the request when the
/// database failed, to be tried again, unless its caller has stopped waiting.
fn run_checked(
    client: &mut Option<Client>,
    config: &PostgresConfig,
    undo_list: &undo_list::Source,
    health: &Arc<PersistHealth>,
    request: ProducerRequest,
) -> Option<ProducerRequest> {
    let ProducerRequest::Checked {
        records,
        guard,
        reply,
    } = request
    else {
        return None;
    };
    // A caller that stopped waiting must not have its write land later.
    if reply.is_disconnected() {
        return None;
    }
    let mut sequence = undo_list
        .gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let outcome = client.as_mut().map_or_else(
        || Err(None),
        |client| insert_checked_batch(client, config, &records, &guard).map_err(Some),
    );
    match outcome {
        Ok(Ok(changes)) => {
            undo_list.records(&mut sequence, changes);
            // Checked rows never queued; the batch counter subtracts them.
            for _ in &records {
                health.record_enqueue();
            }
            health.record_success_batch(u64::try_from(records.len()).unwrap_or(u64::MAX));
            let _ = reply.send(Ok(()));
            None
        }
        Ok(Err(actual)) => {
            let _ = reply.send(Err(CheckedPersistError::Conflict { actual }));
            None
        }
        Err(error) => {
            drop(sequence);
            if let Some(error) = &error {
                let message =
                    format_pg_error("persist checked transaction", Some(&config.url), error);
                error!("{message}");
                health.record_error_no_dequeue(message);
            }
            *client = None;
            std::thread::sleep(Duration::from_secs(1));
            Some(ProducerRequest::Checked {
                records,
                guard,
                reply,
            })
        }
    }
}

/// Record each completed transaction's id range in one statement, in the
/// order the completions arrived. Returns `(tx, user, first_id)` for each
/// transaction that has events.
fn record_completions(
    client: &mut Client,
    config: &PostgresConfig,
    completes: &[(String, String)],
) -> Result<Vec<(String, String, i64)>, ::postgres::Error> {
    if completes.is_empty() {
        return Ok(Vec::new());
    }
    let completions = qi(&format!("{}_transactions", config.table));
    let table = qi(&config.table);
    let txs: Vec<&str> = completes.iter().map(|(tx, _)| tx.as_str()).collect();
    let users: Vec<&str> = completes.iter().map(|(_, user)| user.as_str()).collect();
    let rows = client.query(
        &format!(
            "WITH done AS (
                SELECT c.tx, c.user_id, c.ord, MIN(e.id) AS first_id, MAX(e.id) AS last_id
                FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS c(tx, user_id, ord)
                JOIN {table} e ON e.tx = c.tx
                GROUP BY c.tx, c.user_id, c.ord
            ), saved AS (
                INSERT INTO {completions} (tx, user_id, first_id, last_id)
                SELECT DISTINCT ON (tx) tx, user_id, first_id, last_id FROM done ORDER BY tx, ord DESC
                ON CONFLICT (tx) DO UPDATE SET user_id = EXCLUDED.user_id, first_id = EXCLUDED.first_id, last_id = EXCLUDED.last_id
                RETURNING tx
            )
            SELECT done.tx, done.user_id, done.first_id FROM done ORDER BY done.ord"
        ),
        &[&txs, &users],
    )?;
    Ok(rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

fn connect_producer_client(config: &PostgresConfig) -> Option<Client> {
    match connect_pg_client(config, "producer") {
        Ok(mut c) => match ensure_schema(&mut c, config) {
            Ok(()) => Some(c),
            Err(err) => {
                error!("{}", err.describe("ensure_schema(producer)", &config.url));
                None
            }
        },
        Err(err) => {
            error!("{err}");
            None
        }
    }
}

fn invalidate_transaction_completions(
    client: &mut Client,
    config: &PostgresConfig,
    events: &[EventRecord],
) -> Result<(), ::postgres::Error> {
    let completions = qi(&format!("{}_transactions", config.table));
    let transactions: Vec<_> = events
        .iter()
        .map(|record| record.event.tx.to_string())
        .collect();
    client.execute(
        &format!("DELETE FROM {completions} WHERE tx = ANY($1)"),
        &[&transactions],
    )?;
    Ok(())
}

/// The revision, in the log's newest row for an item, or `None` when the
/// item has no row or its newest is a delete.
fn latest_revision(
    client: &mut impl ::postgres::GenericClient,
    config: &PostgresConfig,
    entity_type: &str,
    item_id: &str,
) -> Result<Option<u64>, ::postgres::Error> {
    let table = qi(&config.table);
    let row = client.query_opt(
        &format!(
            "SELECT change_type, event->'item'->>'revision' FROM {table} \
             WHERE item_type = $1 AND item_id = $2 ORDER BY id DESC LIMIT 1"
        ),
        &[&entity_type, &item_id],
    )?;
    Ok(row.and_then(|row| {
        let change_type: String = row.get(0);
        let revision: Option<String> = row.get(1);
        (change_type == "SET")
            .then_some(revision)
            .flatten()
            .and_then(|revision| revision.parse().ok())
    }))
}

/// Insert `records` in one transaction if the log's newest row for the
/// guarded item still has the guard's revision; otherwise insert nothing and
/// return the revision found.
///
/// Writers of one item take its advisory lock first, so the revision one
/// reads is the one it commits after.
fn insert_checked_batch(
    client: &mut Client,
    config: &PostgresConfig,
    records: &[EventRecord],
    guard: &RevisionGuard,
) -> Result<Result<Vec<myko::entities::undo::UndoListChange>, Option<u64>>, ::postgres::Error> {
    let table = qi(&config.table);
    let completions = qi(&format!("{}_transactions", config.table));
    let mut txn = client.transaction()?;
    let lock_key = format!("{}:{}:{}", config.table, guard.entity_type, guard.item_id);
    txn.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&lock_key],
    )?;
    let actual = latest_revision(&mut txn, config, &guard.entity_type, &guard.item_id)?;
    if actual != guard.expected {
        return Ok(Err(actual));
    }
    let transactions: Vec<String> = records
        .iter()
        .map(|record| record.event.tx.to_string())
        .collect();
    txn.execute(
        &format!("DELETE FROM {completions} WHERE tx = ANY($1)"),
        &[&transactions],
    )?;
    let mut changes = Vec::with_capacity(records.len());
    for record in records {
        let id = insert_one(&mut txn, &table, record)?;
        changes.push(myko::entities::undo::UndoListChange::from_record(
            id, record,
        ));
    }
    txn.commit()?;
    Ok(Ok(changes))
}

fn insert_one(
    client: &mut impl ::postgres::GenericClient,
    table: &str,
    record: &EventRecord,
) -> Result<i64, ::postgres::Error> {
    let event = &record.event;
    let sql = format!(
        "INSERT INTO {table} (item_type, item_id, change_type, created_at, tx, source_id, event) VALUES ($1, $2, $3, ($4::text)::timestamptz, $5, ($6::text), ($7::text)::jsonb) RETURNING id"
    );
    let item_id = event
        .item
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let event_json = serde_json::to_string(record).unwrap_or_else(|_| "{}".to_string());
    let change_type = match event.change_type {
        MEventType::SET => "SET",
        MEventType::DEL => "DEL",
    };
    let item_type: &str = &event.item_type;
    let created_at: &str = &event.created_at;
    let tx: &str = &event.tx;
    let source_id: Option<&str> = event.source_id.as_deref();
    let row = client.query_one(
        &sql,
        &[
            &item_type,
            &item_id,
            &change_type,
            &created_at,
            &tx,
            &source_id,
            &event_json,
        ],
    )?;
    Ok(row.get(0))
}

#[allow(clippy::too_many_lines)]
fn insert_event_batch(
    client: &mut Client,
    config: &PostgresConfig,
    events: &[EventRecord],
) -> Result<Vec<myko::entities::undo::UndoListChange>, ::postgres::Error> {
    if events.is_empty() {
        return Ok(Vec::new());
    }

    let table = qi(&config.table);
    invalidate_transaction_completions(client, config, events)?;

    // NOTE(ts): Single event — skip transaction overhead.
    if events.len() == 1 {
        let Some(record) = events.first() else {
            return Ok(Vec::new());
        };
        let id = insert_one(client, &table, record)?;
        return Ok(vec![myko::entities::undo::UndoListChange::from_record(
            id, record,
        )]);
    }

    // NOTE(ts): Build a multi-row INSERT for the batch within a single transaction.
    let mut sql = format!(
        "INSERT INTO {table} (item_type, item_id, change_type, created_at, tx, source_id, event) VALUES "
    );
    let mut params: Vec<Box<dyn postgres::types::ToSql + Sync>> =
        Vec::with_capacity(events.len().saturating_mul(7));
    for (i, record) in events.iter().enumerate() {
        let event = &record.event;
        if i > 0 {
            sql.push_str(", ");
        }
        let base = i.saturating_mul(7);
        let _ = write!(
            sql,
            "(${}, ${}, ${}, (${}::text)::timestamptz, ${}, (${}::text), (${}::text)::jsonb)",
            base.saturating_add(1),
            base.saturating_add(2),
            base.saturating_add(3),
            base.saturating_add(4),
            base.saturating_add(5),
            base.saturating_add(6),
            base.saturating_add(7)
        );
        let item_id = event
            .item
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let event_json = serde_json::to_string(record).unwrap_or_else(|_| "{}".to_string());
        let change_type = match event.change_type {
            MEventType::SET => "SET",
            MEventType::DEL => "DEL",
        };
        params.push(Box::new(event.item_type.to_string()));
        params.push(Box::new(item_id));
        params.push(Box::new(change_type.to_string()));
        params.push(Box::new(event.created_at.to_string()));
        params.push(Box::new(event.tx.to_string()));
        params.push(Box::new(
            event
                .source_id
                .as_ref()
                .map(std::string::ToString::to_string),
        ));
        params.push(Box::new(event_json));
    }

    let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
        params.iter().map(std::convert::AsRef::as_ref).collect();

    sql.push_str(" RETURNING id");
    let mut txn = client.transaction()?;
    let rows = txn.query(&sql, &param_refs)?;
    txn.commit()?;

    Ok(rows
        .iter()
        .zip(events)
        .map(|(row, record)| myko::entities::undo::UndoListChange::from_record(row.get(0), record))
        .collect())
}

/// Shared status for startup catch-up.
#[derive(Debug)]
pub struct CatchUpStatus {
    caught_up: AtomicBool,
    failed: AtomicBool,
    failure_reason: std::sync::RwLock<Option<String>>,
}

impl CatchUpStatus {
    const fn new() -> Self {
        Self {
            caught_up: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            failure_reason: std::sync::RwLock::new(None),
        }
    }

    /// Check if startup catch-up completed.
    pub fn is_caught_up(&self) -> bool {
        self.caught_up.load(Ordering::SeqCst)
    }

    /// Check if catch-up has failed.
    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }

    fn fail(&self, reason: impl Into<String>) {
        let reason = reason.into();
        *self
            .failure_reason
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason);
        self.failed.store(true, Ordering::SeqCst);
        self.caught_up.store(false, Ordering::SeqCst);
    }

    /// Block until caught up or timeout.
    ///
    /// # Errors
    ///
    /// Returns an error when catch-up fails or the timeout expires.
    pub fn wait_until_caught_up(&self, timeout: Duration) -> Result<(), String> {
        self.wait_until_caught_up_configured(Some(timeout))
    }

    fn wait_until_caught_up_configured(&self, timeout: Option<Duration>) -> Result<(), String> {
        let start = std::time::Instant::now();
        while !self.is_caught_up() {
            if self.is_failed() {
                return Err(self
                    .failure_reason
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                    .unwrap_or_else(|| "Postgres catch-up failed".to_string()));
            }
            if let Some(timeout) = timeout.filter(|timeout| start.elapsed() >= *timeout) {
                return Err(format!(
                    "Postgres catch-up timed out after {}s",
                    timeout.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}

/// `PostgreSQL` consumer that replays + tails events.
pub struct PostgresConsumer {
    catch_up_status: Arc<CatchUpStatus>,
    _handle: std::thread::JoinHandle<()>,
}

impl PostgresConsumer {
    /// Start a `PostgreSQL` event consumer thread.
    ///
    /// # Errors
    ///
    /// Returns an error when configured identifiers are invalid.
    pub fn start(
        config: &PostgresConfig,
        handler_registry: Arc<HandlerRegistry>,
        ctx: MykoServerContext,
        history_replay: Arc<PostgresHistoryReplayProvider>,
    ) -> Result<Self, String> {
        Self::start_with_saga_cursor(config, handler_registry, ctx, history_replay, None)
    }

    /// [`start`](Self::start), also keeping a service's saga cursor: rows
    /// committed after it reach the sagas at startup, and it follows the tail.
    pub(crate) fn start_with_saga_cursor(
        config: &PostgresConfig,
        handler_registry: Arc<HandlerRegistry>,
        ctx: MykoServerContext,
        history_replay: Arc<PostgresHistoryReplayProvider>,
        saga_cursor: Option<SagaCursorSetup>,
    ) -> Result<Self, String> {
        validate_ident(&config.table)?;
        validate_ident(&config.channel)?;

        let catch_up_status = Arc::new(CatchUpStatus::new());
        let status = catch_up_status.clone();
        let cfg = config.clone();
        let saga_cursor = saga_cursor.map(|setup| SagaCursor::new(setup, &config.table));
        // Here, so that the snapshot knows of every item the host writes from now on. It
        // ends with the thread, and with it the host's tracking of its own rows.
        let tail = ctx.log_tail();

        let handle = std::thread::spawn(move || {
            if let Err(err) = run_consumer_loop(
                &cfg,
                &handler_registry,
                &ctx,
                tail,
                &status,
                &history_replay,
                saga_cursor,
            ) {
                let reason = format!("Postgres consumer failed: {err}");
                error!("{reason}");
                status.fail(reason);
            }
        });

        Ok(Self {
            catch_up_status,
            _handle: handle,
        })
    }

    /// Check if startup catch-up is complete.
    #[must_use]
    pub fn is_caught_up(&self) -> bool {
        self.catch_up_status.is_caught_up()
    }

    /// Wait for startup catch-up with timeout.
    ///
    /// # Errors
    ///
    /// Returns an error when catch-up fails or the timeout expires.
    pub fn wait_until_caught_up(&self, timeout: Duration) -> Result<(), String> {
        self.catch_up_status.wait_until_caught_up(timeout)
    }

    pub(crate) fn wait_until_caught_up_without_timeout(&self) -> Result<(), String> {
        self.catch_up_status.wait_until_caught_up_configured(None)
    }
}

fn load_consumer_snapshot(
    reader: &mut Client,
    config: &PostgresConfig,
    handler_registry: &Arc<HandlerRegistry>,
    ctx: &MykoServerContext,
    tail: &mut LogTail,
    mut saga_cursor: Option<&mut SagaCursor>,
) -> Result<(i64, usize, TailGaps), String> {
    info!(
        "PostgresConsumer started (table={}, channel={})",
        config.table, config.channel
    );
    let pg_error = |role: &str| {
        let url = config.url.clone();
        let role = role.to_owned();
        move |error: postgres::Error| format_pg_error(&role, Some(&url), &error)
    };
    if let Some(cursor) = saga_cursor.as_deref() {
        cursor
            .ensure_table(reader)
            .map_err(pg_error("create(saga cursor table)"))?;
    }
    // NOTE(ts): One snapshot for the high-water mark and the state read, so the state is
    // exactly the log up to high_water and catch-up resumes after it without a gap.
    let mut snapshot = reader
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(pg_error("begin(snapshot)"))?;
    let high_water: i64 = snapshot
        .query_one(
            &format!("SELECT COALESCE(MAX(id), 0) FROM {}", qi(&config.table)),
            &[],
        )
        .map_err(pg_error("query(high_water)"))?
        .get(0);
    // Rows still uncommitted at the snapshot sit below high_water and commit after it:
    // neither the snapshot nor the tail's `id > high_water` would ever see them.
    let mut gaps = TailGaps::default();
    let window_start = high_water
        .saturating_sub(SNAPSHOT_GAP_WINDOW)
        .saturating_add(1)
        .max(1);
    let now = Instant::now();
    for row in snapshot
        .query(
            &format!(
                "SELECT s.id FROM generate_series($1::bigint, $2::bigint) AS s(id) \
                 WHERE NOT EXISTS (SELECT 1 FROM {} e WHERE e.id = s.id)",
                qi(&config.table)
            ),
            &[&window_start, &high_water],
        )
        .map_err(pg_error("query(snapshot gaps)"))?
    {
        let id: i64 = row.get(0);
        gaps.open_range(id, id, now);
    }
    if let Some(cursor) = saga_cursor.as_deref_mut() {
        cursor
            .locate(&mut snapshot, high_water, &mut gaps)
            .map_err(pg_error("query(saga cursor position)"))?;
    }
    let source = SnapshotSource::of(&mut snapshot, &config.table)
        .map_err(pg_error("query(schema version)"))?;
    info!("Postgres snapshot source: {source:?}");
    let snapshot_types = snapshot_item_types(handler_registry);
    // An open id may commit as an older row of an item whose latest row is a delete, so
    // the snapshot reads deletes above the lowest one.
    let oldest_open = gaps.first();
    let keep_deletes_above = oldest_open.unwrap_or(high_water);
    // NOTE(ts): After the snapshot is taken: a row in it was handed to the log before,
    // so the host already awaits it and names it here.
    let mut loading = tail.load(oldest_open.map(log_id));
    note_sent_rows(&mut snapshot, &mut loading, &config.table, high_water)
        .map_err(pg_error("query(snapshot rows this host sent)"))?;
    let params: [&(dyn postgres::types::ToSql + Sync); 3] =
        [&high_water, &snapshot_types, &keep_deletes_above];
    let mut rows = snapshot
        .query_raw(&snapshot_sql(&config.table, source), params)
        .map_err(pg_error("query(snapshot latest events)"))?;
    let mut count = 0_usize;
    while let Some(row) = rows
        .next()
        .map_err(pg_error("stream(snapshot latest events)"))?
    {
        push_snapshot_row(&mut loading, &row);
        count = count.saturating_add(1);
    }
    drop(rows);
    push_written_deletes(
        &mut snapshot,
        &mut loading,
        &written_deletes_sql(&config.table, source),
        high_water,
        keep_deletes_above,
    )
    .map_err(pg_error("query(snapshot deletes of written items)"))?;
    // In the same snapshot, so a row it hands the sagas is one the tail will not apply again.
    if let Some(cursor) = saga_cursor.as_deref() {
        cursor
            .resume(&mut snapshot, high_water, ctx)
            .map_err(pg_error("query(saga cursor replay)"))?;
    }
    snapshot.commit().map_err(pg_error("commit(snapshot)"))?;
    if let Some(cursor) = saga_cursor {
        cursor
            .start(reader, high_water, &gaps)
            .map_err(pg_error("insert(saga cursor)"))?;
    }
    let summary = loading
        .finish()
        .map_err(|error| format!("Failed to load the snapshot: {error}"))?;
    info!("Postgres snapshot: {summary}");
    Ok((high_water, count, gaps))
}

/// Types whose events this server can parse; the snapshot only hydrates those.
fn snapshot_item_types(handler_registry: &HandlerRegistry) -> Vec<String> {
    let mut types: Vec<String> = handler_registry
        .entity_types()
        .map(ToString::to_string)
        .collect();
    types.sort();
    types
}

/// Parseable types plus their history storage aliases, which tailing observes for history feeds.
fn tailed_item_types(handler_registry: &HandlerRegistry) -> Vec<String> {
    let mut types: Vec<String> = handler_registry
        .entity_types()
        .flat_map(|kind| myko::server::history_storage_types(kind))
        .collect();
    types.sort();
    types.dedup();
    types
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapshotSource {
    /// `{table}_latest`, once its backfill migration is recorded.
    LatestTable,
    /// Loose index scan over `item_latest_idx`: each step jumps to the next item of the
    /// same type, so cost scales with this server's item count rather than the log length.
    EventsSkipScan,
}

impl SnapshotSource {
    fn of(snapshot: &mut postgres::Transaction<'_>, table: &str) -> Result<Self, postgres::Error> {
        Ok(if schema::latest_table_ready(snapshot, table)? {
            Self::LatestTable
        } else {
            Self::EventsSkipScan
        })
    }
}

/// Push the latest row of each item this host wrote and has not read back, where it is a
/// delete that [`snapshot_sql`] leaves out: the host may hold the item from a write the
/// log orders before that delete.
fn push_written_deletes(
    snapshot: &mut postgres::Transaction<'_>,
    loading: &mut LogLoad,
    sql: &str,
    high_water: i64,
    keep_deletes_above: i64,
) -> Result<(), postgres::Error> {
    let (types, ids): (Vec<String>, Vec<String>) = loading
        .written()
        .iter()
        .map(|(item_type, item_id)| (item_type.to_string(), item_id.to_string()))
        .unzip();
    if ids.is_empty() {
        return Ok(());
    }
    let params: [&(dyn postgres::types::ToSql + Sync); 4] =
        [&high_water, &types, &ids, &keep_deletes_above];
    for row in snapshot.query(sql, &params)? {
        push_snapshot_row(loading, &row);
    }
    Ok(())
}

/// Tell the load which of the rows this host still awaits are at or below `high_water`,
/// so that it does not wait for the tail to read them.
fn note_sent_rows(
    snapshot: &mut postgres::Transaction<'_>,
    loading: &mut LogLoad,
    table: &str,
    high_water: i64,
) -> Result<(), postgres::Error> {
    let sent: Vec<String> = loading.sent().iter().map(ToString::to_string).collect();
    if sent.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "SELECT id, event::text FROM {} WHERE tx = ANY($2) AND id <= $1 ORDER BY id",
        qi(table)
    );
    for row in snapshot.query(&sql, &[&high_water, &sent])? {
        let id: i64 = row.get(0);
        let event_json: String = row.get(1);
        match MEvent::from_str_trim(&event_json) {
            Ok(event) => loading.in_snapshot(&event),
            Err(error) => error!("Invalid postgres snapshot row id={id}: {error}"),
        }
    }
    Ok(())
}

/// Push a snapshot row of an id and its event's text.
fn push_snapshot_row(loading: &mut LogLoad, row: &postgres::Row) {
    let id: i64 = row.get(0);
    let event_json: String = row.get(1);
    match MEvent::from_str_trim(&event_json) {
        Ok(event) => loading.push_at(log_id(id), &event),
        Err(error) => error!("Invalid postgres snapshot row id={id}: {error}"),
    }
}

/// Latest event at or below `$1` of each item named by the type in `$2` and the id at the
/// same place in `$3`, where it is a delete at or below `$4`: [`snapshot_sql`] has those
/// above.
fn written_deletes_sql(table: &str, source: SnapshotSource) -> String {
    let events = qi(table);
    match source {
        SnapshotSource::LatestTable => format!(
            "SELECT l.last_id, l.event::text FROM {} l \
             JOIN unnest($2::text[], $3::text[]) AS written(item_type, item_id) \
             ON l.item_type = written.item_type AND l.item_id = written.item_id \
             WHERE l.change_type <> 'SET' AND l.last_id <= $1 AND l.last_id <= $4",
            qi(&format!("{table}_latest"))
        ),
        SnapshotSource::EventsSkipScan => format!(
            "SELECT latest.id, latest.event::text \
             FROM unnest($2::text[], $3::text[]) AS written(item_type, item_id) \
             CROSS JOIN LATERAL ( \
                 SELECT m.id, m.change_type, m.event FROM {events} m \
                 WHERE m.item_type = written.item_type AND m.item_id = written.item_id \
                 AND m.id <= $1 ORDER BY m.id DESC LIMIT 1 \
             ) latest \
             WHERE latest.change_type <> 'SET' AND latest.id <= $4"
        ),
    }
}

/// Latest event at or below `$1` for every item of the types in `$2`, keeping SET rows
/// and, above `$3`, deletes.
fn snapshot_sql(table: &str, source: SnapshotSource) -> String {
    let events = qi(table);
    match source {
        SnapshotSource::LatestTable => format!(
            "SELECT last_id, event::text FROM {} \
             WHERE (change_type = 'SET' OR last_id > $3) AND item_type = ANY($2) AND last_id <= $1 \
             ORDER BY last_id ASC",
            qi(&format!("{table}_latest"))
        ),
        // NOTE(ts): Select each item's latest event, deletes included, before filtering on
        // change_type; filtering first would resurrect an item from its last SET.
        SnapshotSource::EventsSkipScan => format!(
            "
            WITH RECURSIVE latest AS (
                SELECT first.item_type, first.item_id, first.id
                FROM unnest($2::text[]) AS kinds(item_type)
                CROSS JOIN LATERAL (
                    SELECT m.item_type, m.item_id, m.id FROM {events} m
                    WHERE m.item_type = kinds.item_type AND m.id <= $1
                    ORDER BY m.item_id, m.id DESC
                    LIMIT 1
                ) first
                UNION ALL
                SELECT next.item_type, next.item_id, next.id
                FROM latest
                CROSS JOIN LATERAL (
                    SELECT m.item_type, m.item_id, m.id FROM {events} m
                    WHERE m.item_type = latest.item_type AND m.item_id > latest.item_id AND m.id <= $1
                    ORDER BY m.item_id, m.id DESC
                    LIMIT 1
                ) next
            )
            SELECT e.id, e.event::text
            FROM latest
            JOIN {events} e ON e.id = latest.id
            WHERE e.change_type = 'SET' OR e.id > $3
            ORDER BY e.id ASC
            "
        ),
    }
}

struct TailSql {
    high_water: String,
    fetch: String,
    late: String,
}

impl TailSql {
    fn new(table: &str) -> Self {
        let table = qi(table);
        Self {
            high_water: format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
            // NOTE(ts): Rows of types this server cannot parse come back without their
            // event, so the tail still sees every id and can tell an absent row from a
            // foreign one.
            fetch: format!(
                "SELECT id, item_type, item_id, CASE WHEN item_type = ANY($3) THEN event::text END \
                 FROM {table} WHERE id > $1 AND id <= $2 ORDER BY id ASC LIMIT $4"
            ),
            late: format!(
                "SELECT e.id, e.item_type, e.item_id, CASE WHEN e.item_type = ANY($2) THEN e.event::text END \
                 FROM {table} e WHERE e.id = ANY($1) ORDER BY e.id ASC"
            ),
        }
    }
}

fn run_consumer_loop(
    config: &PostgresConfig,
    handler_registry: &Arc<HandlerRegistry>,
    ctx: &MykoServerContext,
    mut tail: LogTail,
    status: &Arc<CatchUpStatus>,
    history_replay: &PostgresHistoryReplayProvider,
    mut saga_cursor: Option<SagaCursor>,
) -> Result<(), String> {
    let mut reader = connect_consumer_client("reader", config)?;
    let mut listener = connect_listener_client(config)?;
    check_server_settings(&mut reader);
    let (high_water, snapshot_count, mut gaps) = load_consumer_snapshot(
        &mut reader,
        config,
        handler_registry,
        ctx,
        &mut tail,
        saga_cursor.as_mut(),
    )?;
    let TailSql {
        high_water: high_water_sql,
        fetch: fetch_sql,
        late: gap_sql,
    } = TailSql::new(&config.table);
    let tailed_types = tailed_item_types(handler_registry);
    info!(
        "Postgres snapshot loaded latest state rows={} high_water={} open_gaps={}",
        snapshot_count,
        high_water,
        gaps.ids().len()
    );

    let mut last_seen_id: i64 = high_water;
    let mut initial_done = false;
    let mut last_gap_check = Instant::now();

    loop {
        if let Some(cursor) = saga_cursor.as_mut() {
            cursor.tick(&mut reader, last_seen_id, &gaps);
        }
        // Applies a row kept back while a write of its item ran.
        tail.read(&[], gaps.first().map(log_id));
        if !gaps.is_empty() && last_gap_check.elapsed() >= PG_GAP_RECHECK {
            last_gap_check = Instant::now();
            apply_late_rows(
                &mut reader,
                config,
                &gap_sql,
                &tailed_types,
                &mut gaps,
                &mut tail,
                history_replay,
            );
        }

        // NOTE(ts): Bound each pass by the current max id so a pass reads a range it can
        // account for id by id; ids in it that did not come back are still uncommitted.
        let fetched = reader.query_one(&high_water_sql, &[]).and_then(|row| {
            let bound: i64 = row.get(0);
            reader
                .query(
                    &fetch_sql,
                    &[&last_seen_id, &bound, &tailed_types, &PG_FETCH_BATCH],
                )
                .map(|rows| (bound, rows))
        });
        let rows = match fetched {
            Ok((bound, rows)) => {
                let full = i64::try_from(rows.len()).is_ok_and(|len| len >= PG_FETCH_BATCH);
                let mut tail: Vec<TailRow> = rows.iter().map(TailRow::from_row).collect();
                let covered_to = if full {
                    complete_changes_len(&mut tail);
                    tail.last().map_or(last_seen_id, |row| row.id)
                } else {
                    bound
                };
                let ids: Vec<i64> = tail.iter().map(|row| row.id).collect();
                note_skipped_ids(&mut gaps, last_seen_id, covered_to, &ids);
                last_seen_id = last_seen_id.max(covered_to);
                tail
            }
            Err(err) => {
                warn!(
                    "{}",
                    format_pg_error("query(fetch events)", Some(&config.url), &err)
                );
                std::thread::sleep(Duration::from_millis(500));
                reader = connect_consumer_client("reader", config)?;
                continue;
            }
        };
        if !rows.is_empty() {
            apply_tail_rows(&mut tail, &gaps, history_replay, rows);
            continue;
        }

        if !initial_done {
            initial_done = true;
            status.caught_up.store(true, Ordering::SeqCst);
            info!("Postgres consumer caught up at event_id={last_seen_id}");
        }

        wait_for_notification(&mut listener, config)?;
    }
}

/// Records every id in `after..=covered_to` that no fetched row accounts for; `ids` is
/// ascending. Each is a row whose transaction has not committed yet.
fn note_skipped_ids(gaps: &mut TailGaps, after: i64, covered_to: i64, ids: &[i64]) {
    let now = Instant::now();
    let mut next = after.saturating_add(1);
    let mut dropped = 0_usize;
    for id in ids {
        dropped = dropped.saturating_add(gaps.open_range(next, id.saturating_sub(1), now));
        next = id.saturating_add(1);
    }
    dropped = dropped.saturating_add(gaps.open_range(next, covered_to, now));
    if dropped > 0 {
        warn!("Postgres tail is tracking too many missing ids; {dropped} dropped");
    }
}

/// Looks up the ids the tail passed without seeing a row and applies those that have
/// committed since. A lookup failure keeps the ids for the next pass.
fn apply_late_rows(
    reader: &mut Client,
    config: &PostgresConfig,
    gap_sql: &str,
    tailed_types: &[String],
    gaps: &mut TailGaps,
    tail: &mut LogTail,
    history_replay: &PostgresHistoryReplayProvider,
) {
    let expired = gaps.expire(Instant::now(), GAP_TTL);
    if expired > 0 {
        debug!("Postgres tail gave up on {expired} ids that never committed");
    }
    if gaps.is_empty() {
        return;
    }
    let late = match reader.query(gap_sql, &[&gaps.ids(), &tailed_types]) {
        Ok(late) => late,
        Err(err) => {
            warn!(
                "{}",
                format_pg_error("query(late events)", Some(&config.url), &err)
            );
            return;
        }
    };
    let late: Vec<TailRow> = late.iter().map(TailRow::from_row).collect();
    for row in &late {
        gaps.close(row.id);
    }
    apply_tail_rows(tail, gaps, history_replay, late);
}

/// A row the tail fetched: its id, its item, and its event when this server parses the
/// item's type. Rows of a type this server cannot parse come back without an event.
struct TailRow {
    id: i64,
    key: HistoryEntityKey,
    event: Option<MEvent>,
}

impl TailRow {
    fn from_row(row: &postgres::Row) -> Self {
        let id: i64 = row.get(0);
        let item_type: String = row.get(1);
        let item_id: String = row.get(2);
        let event_json: Option<String> = row.get(3);
        let event = event_json.and_then(|json| match MEvent::from_str_trim(&json) {
            Ok(event) => Some(event),
            Err(err) => {
                error!("Invalid postgres event row id={id}: {err}");
                None
            }
        });
        Self {
            id,
            key: HistoryEntityKey::new(item_type, item_id),
            event,
        }
    }
}

/// Cuts a full page back to the changes it holds whole. A page may end inside a change
/// (rows sharing one transaction id on the writer); those rows are dropped here and
/// fetched again with the next page, so the change applies together. A page that is one
/// change keeps all of it, or it would never advance.
fn complete_changes_len(rows: &mut Vec<TailRow>) {
    let Some(last_tx) = rows
        .iter()
        .rev()
        .find_map(|row| row.event.as_ref().map(|event| event.tx.clone()))
    else {
        return;
    };
    let held = rows
        .iter()
        .rev()
        .take_while(|row| row.event.as_ref().is_none_or(|event| event.tx == last_tx))
        .count();
    let kept = rows.len().saturating_sub(held);
    if kept > 0 {
        rows.truncate(kept);
    }
}

/// A log id as the host takes it. The table's ids start at one.
fn log_id(id: i64) -> LogId {
    LogId(u64::try_from(id).unwrap_or_default())
}

/// Hands fetched rows to the host in id order. A run of rows sharing a transaction id
/// is one change by its writer and applies as one batch, so observers never see part
/// of it.
fn apply_tail_rows(
    tail: &mut LogTail,
    gaps: &TailGaps,
    history_replay: &PostgresHistoryReplayProvider,
    rows: Vec<TailRow>,
) {
    let mut events = Vec::with_capacity(rows.len());
    let mut observed = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(event) = row.event {
            events.push(LogRow {
                id: log_id(row.id),
                event,
            });
            observed.push((row.key, row.id));
        }
    }
    tail.read(&events, gaps.first().map(log_id));
    for (key, id) in observed {
        history_replay.observe_committed(key, id);
    }
}

/// Waits up to half a second for the table's NOTIFY; a lost listener is replaced and
/// the caller polls at once.
fn wait_for_notification(listener: &mut Client, config: &PostgresConfig) -> Result<(), String> {
    let mut notified = false;
    let mut reconnect_listener = false;
    {
        let mut notifications = listener.notifications();
        let mut iter = notifications.timeout_iter(Duration::from_millis(500));
        match iter.next() {
            Ok(Some(_n)) => {
                notified = true;
            }
            Ok(None) => {}
            Err(err) => {
                warn!("Postgres LISTEN error: {err}; reconnecting listener");
                reconnect_listener = true;
            }
        }
    }
    if reconnect_listener {
        std::thread::sleep(Duration::from_millis(500));
        *listener = connect_listener_client(config)?;
        // Listener dropped; the caller runs an immediate catch-up pass before waiting again.
        return Ok(());
    }

    if !notified {
        trace!("Postgres consumer poll tick (no notification)");
    }
    Ok(())
}

fn connect_consumer_client(role: &str, config: &PostgresConfig) -> Result<Client, String> {
    let mut backoff_ms = 250u64;
    loop {
        match connect_pg_client(config, role) {
            Ok(mut client) => {
                match ensure_schema(&mut client, config) {
                    Ok(()) => {}
                    Err(err) => warn!(
                        "{}",
                        err.describe(&format!("ensure_schema({role})"), &config.url)
                    ),
                }
                return Ok(client);
            }
            Err(err) => {
                warn!("{err}");
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = backoff_ms.saturating_mul(2).min(5_000);
            }
        }
    }
}

fn connect_listener_client(config: &PostgresConfig) -> Result<Client, String> {
    let mut backoff_ms = 250u64;
    loop {
        let mut client = connect_consumer_client("listener", config)?;
        match client.batch_execute(&format!("LISTEN {};", qi(&config.channel))) {
            Ok(()) => return Ok(client),
            Err(err) => {
                warn!(
                    "{}",
                    format_pg_error("LISTEN(register)", Some(&config.url), &err)
                );
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = backoff_ms.saturating_mul(2).min(5_000);
            }
        }
    }
}

fn validate_ident(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("identifier cannot be empty".to_string());
    }
    let mut chars = name.chars();
    let first = chars
        .next()
        .ok_or_else(|| "identifier cannot be empty".to_string())?;
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return Err(format!(
            "invalid identifier `{name}`: must start with letter or underscore"
        ));
    }
    if !chars.all(|c| c == '_' || c.is_ascii_alphanumeric()) {
        return Err(format!(
            "invalid identifier `{name}`: only letters, numbers, underscore are allowed"
        ));
    }
    Ok(())
}

fn qi(name: &str) -> String {
    format!("\"{name}\"")
}

fn row_to_persisted_event(row: ::postgres::Row) -> Result<PersistedEvent, String> {
    let id: i64 = row.get(0);
    let created_at: DateTime<Utc> = row.get(1);
    let event_json: String = row.get(2);
    let event = MEvent::from_str_trim(&event_json)
        .map_err(|e| format!("invalid history event payload for id={id}: {e}"))?;
    drop(row);
    Ok(PersistedEvent {
        id,
        created_at: history_timestamp_to_wire(created_at),
        event,
    })
}

fn history_timestamp_to_wire(created_at: DateTime<Utc>) -> String {
    created_at.to_rfc3339()
}

fn redact_pg_url(url: &str) -> String {
    url.rfind('@').map_or_else(
        || url.to_string(),
        |at| {
            let after_scheme = url.find("://").map_or(0, |idx| idx.saturating_add(3));
            format!(
                "{}***{}",
                url.get(..after_scheme).unwrap_or_default(),
                url.get(at..).unwrap_or_default()
            )
        },
    )
}

fn format_pg_connect_error(role: &str, url: &str, err: &postgres::Error) -> String {
    format_pg_error(role, Some(url), err)
}

fn format_pg_error(role: &str, url: Option<&str>, err: &postgres::Error) -> String {
    let mut msg = url.map_or_else(
        || format!("{role} failed: {err}"),
        |url| format!("{role} failed (dsn={}): {}", redact_pg_url(url), err),
    );
    if let Some(db) = err.as_db_error() {
        let _ = write!(
            msg,
            " [code={} severity={} message={}]",
            db.code().code(),
            db.severity(),
            db.message()
        );
        if let Some(detail) = db.detail() {
            let _ = write!(msg, " [detail={detail}]");
        }
        if let Some(hint) = db.hint() {
            let _ = write!(msg, " [hint={hint}]");
        }
    }
    msg
}

fn connect_pg_client(config: &PostgresConfig, role: &str) -> Result<Client, String> {
    let mut client_config = parse_pg_client_config(config, role)?;

    // Avoid default 2h keepalive-idle so long-lived idle sockets are detected quickly.
    if let Some(limit) = crate::time_limits::POSTGRES_CONNECT_TIMEOUT.get() {
        client_config.connect_timeout(limit);
    }
    client_config.keepalives(true);
    client_config.keepalives_idle(Duration::from_secs(PG_KEEPALIVE_IDLE_SECS));
    client_config.keepalives_interval(Duration::from_secs(PG_KEEPALIVE_INTERVAL_SECS));
    client_config.keepalives_retries(PG_KEEPALIVE_RETRIES);
    // NOTE(ts): `TCP_USER_TIMEOUT` reaps a peer that died mid-write, which keepalives
    // (idle-only) miss: a consumer killed mid-snapshot (OOM) otherwise leaves its backend
    // in `ClientWrite` holding the events-table lock, stalling every later boot's snapshot
    // until the catch-up timeout (the lv-8c2f "boot convoy"). On a live connection the data
    // is acked normally so it never fires.
    if let Some(limit) = crate::time_limits::POSTGRES_TCP_USER_TIMEOUT.get() {
        client_config.tcp_user_timeout(limit);
    }

    client_config
        .connect(NoTls)
        .map_err(|err| format_pg_connect_error(role, &config.url, &err))
}

fn parse_pg_client_config(config: &PostgresConfig, role: &str) -> Result<PgClientConfig, String> {
    config.url.parse::<PgClientConfig>().map_err(|err| {
        format!(
            "postgres config parse failed ({role}, dsn={}): {err}",
            redact_pg_url(&config.url)
        )
    })
}

#[cfg(test)]
mod tests {
    use myko::{hyphae::Gettable, server::HistoryReplayProvider};

    use super::*;

    #[test]
    fn committed_rows_flow_through_the_history_notification_cell() {
        let provider = PostgresHistoryReplayProvider::new(PostgresConfig {
            url: "postgres://test".to_string(),
            table: "events".to_string(),
            channel: "events_notify".to_string(),
        });
        let committed = provider.committed_history_event();
        let key = HistoryEntityKey::new("TestItem", "item-1");

        assert_eq!(committed.get(), None);
        provider.observe_committed(key.clone(), 42);
        assert_eq!(
            committed.get(),
            Some(Arc::new(CommittedHistoryEvent { key, row_id: 42 }))
        );
    }

    #[test]
    fn postgres_timestamps_leave_the_adapter_as_rfc3339() {
        let timestamp = DateTime::from_timestamp(1_777_777_777, 123_456_000).unwrap_or_default();
        let wire_timestamp = history_timestamp_to_wire(timestamp);

        assert!(DateTime::parse_from_rfc3339(&wire_timestamp).is_ok());
        assert_eq!(wire_timestamp, "2026-05-03T03:09:37.123456+00:00");
    }
}

#[cfg(test)]
mod provenance_tests {
    use myko::server::OperationProvenance;

    use super::*;

    #[test]
    #[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
    #[allow(clippy::too_many_lines)]
    fn command_transaction_survives_cascades_and_durable_history() -> anyhow::Result<()> {
        use myko::{
            command::CommandContext,
            entities::{
                client::Client as ConnectedClient,
                server::{Server, ServerId},
            },
            prelude::EventPublishing,
            request::RequestContext,
            search::SearchIndex,
            server::{
                MykoServerContext, MykoServerRuntime, RelationshipManager,
                persister::PersisterRouter,
            },
        };

        let config = PostgresConfig {
            url: std::env::var("MYKO_PROVENANCE_TEST_POSTGRES")?,
            table: "transaction_test_events".into(),
            channel: "transaction_test_events".into(),
        };
        let mut client = Client::connect(&config.url, NoTls)?;
        ensure_schema(&mut client, &config)?;
        client.batch_execute("TRUNCATE transaction_test_events RESTART IDENTITY")?;
        let host_id = Uuid::new_v4();
        let producer = PostgresProducer::new(&config, host_id).map_err(anyhow::Error::msg)?;
        let mut router = PersisterRouter::default();
        router.set_default(Some(Arc::new(producer.handle())));
        let server = Arc::new(MykoServerContext::new(
            host_id,
            Arc::new(StoreRegistry::new()),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(router),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        ));
        let request = Arc::new(RequestContext::from_client(
            "originating-command-tx".into(),
            "connection".into(),
            host_id,
        ));
        let ctx = CommandContext::new("EditTree".into(), request, server);
        let parent = Server {
            id: "parent".into(),
            version: "test".into(),
            address: "test".into(),
            port: 0,
            started_at: "test".into(),
        };
        ctx.emit_set(&parent)
            .map_err(|error| anyhow::anyhow!(error.message))?;
        ctx.emit_set(&ConnectedClient {
            id: "child".into(),
            server_id: ServerId::from(Arc::<str>::from("parent")),
            address: None,
            windback: None,
        })
        .map_err(|error| anyhow::anyhow!(error.message))?;
        ctx.emit_del(&parent)
            .map_err(|error| anyhow::anyhow!(error.message))?;

        let history = PostgresHistoryStore::new(config).map_err(anyhow::Error::msg)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let records = loop {
            let records = history
                .load_records_after_id(0, 10)
                .map_err(anyhow::Error::msg)?;
            if records.len() == 4 {
                break records;
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "command events were not persisted"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        anyhow::ensure!(
            records
                .iter()
                .all(|(_, record)| record.event.tx.as_ref() == "originating-command-tx")
        );
        anyhow::ensure!(
            records
                .iter()
                .any(|(_, record)| record.event.change_type == MEventType::DEL
                    && record.event.item_type.as_ref() == "Client")
        );
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM transaction_test_events WHERE tx = $1",
                &[&"originating-command-tx"],
            )?
            .get(0);
        anyhow::ensure!(
            count == 4,
            "the indexed transaction must group every command and cascade event"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
    fn durable_envelopes_survive_single_batch_and_background_producer() -> anyhow::Result<()> {
        let url = std::env::var("MYKO_PROVENANCE_TEST_POSTGRES")?;
        let config = PostgresConfig {
            url: url.clone(),
            table: "provenance_test_events".into(),
            channel: "provenance_test_events".into(),
        };
        let mut client = Client::connect(&url, NoTls)?;
        ensure_schema(&mut client, &config)?;
        client.batch_execute("TRUNCATE provenance_test_events RESTART IDENTITY")?;
        let make = |id: &str| -> anyhow::Result<EventRecord> {
            Ok(EventRecord {
                event: serde_json::from_value(serde_json::json!({
                    "item": {"id": id}, "itemType": "TestEntity", "changeType": "SET",
                    "createdAt": "2026-11-05T00:00:00Z", "tx": "legacy-event-tx", "sourceId": null
                }))?,
                provenance: Some(OperationProvenance {
                    request_tx: "untrusted-request-label".into(),
                    actor_user_id: None,
                    undo_of_tx: None,
                    unverified_client_id: Some("connection-only".into()),
                    command_id: "EditTree".into(),
                    lineage: vec!["client".into()],
                }),
            })
        };
        let single = make("single")?;
        insert_event_batch(&mut client, &config, std::slice::from_ref(&single))?;
        let batch = vec![
            make("batch-one")?,
            EventRecord {
                event: make("legacy")?.event,
                provenance: None,
            },
        ];
        insert_event_batch(&mut client, &config, &batch)?;
        let producer =
            PostgresProducer::new(&config, Uuid::new_v4()).map_err(anyhow::Error::msg)?;
        let handle = producer.handle();
        anyhow::ensure!(handle.supports_provenance());
        let mut invalid = make("invalid")?;
        if let Some(provenance) = &mut invalid.provenance {
            provenance.request_tx = "untrusted\0label".into();
        }
        anyhow::ensure!(
            handle.persist_record(invalid).is_err(),
            "invalid metadata must fail before enqueue, without poisoning subsequent writes"
        );
        handle.persist_record(make("worker")?)?;
        let history = PostgresHistoryStore::new(config.clone()).map_err(anyhow::Error::msg)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let rows = loop {
            let rows = history
                .load_records_after_id(0, 10)
                .map_err(anyhow::Error::msg)?;
            if rows.len() == 4 {
                break rows;
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "producer did not persist the record"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        anyhow::ensure!(rows.first().map(|(_, record)| record) == Some(&single));
        anyhow::ensure!(rows.iter().any(|(_, record)| {
            record
                .event
                .item
                .get("id")
                .and_then(serde_json::Value::as_str)
                == Some("legacy")
                && record.provenance.is_none()
        }));
        anyhow::ensure!(rows.iter().any(|(_, record)| {
            record
                .event
                .item
                .get("id")
                .and_then(serde_json::Value::as_str)
                == Some("worker")
                && record.provenance == single.provenance
                && record.event.source_id.is_some()
        }));
        let old_rows = history.load_after_id(0, 10).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            old_rows.len() == rows.len(),
            "legacy history reader still accepts envelopes"
        );
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM provenance_test_events WHERE tx = 'legacy-event-tx'",
                &[],
            )?
            .get(0);
        anyhow::ensure!(count == 4, "indexed tx column agrees with envelope");
        Ok(())
    }

    fn guarded_record(revision: u64, change_type: &str) -> anyhow::Result<EventRecord> {
        Ok(EventRecord {
            event: serde_json::from_value(serde_json::json!({
                "item": {"id": "authority", "revision": revision},
                "itemType": "GuardedEntity", "changeType": change_type,
                "createdAt": "2026-11-05T00:00:00Z", "tx": format!("guarded-tx-{revision}"),
                "sourceId": null
            }))?,
            provenance: None,
        })
    }

    /// Two hosts write one item at the revision both last read: the log keeps
    /// one of them, and the one it keeps is in the table when its call returns.
    #[test]
    #[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
    #[allow(clippy::needless_collect)]
    fn a_checked_write_lands_for_one_of_two_hosts_at_one_revision() -> anyhow::Result<()> {
        let url = std::env::var("MYKO_PROVENANCE_TEST_POSTGRES")?;
        let config = PostgresConfig {
            url: url.clone(),
            table: "checked_write_test_events".into(),
            channel: "checked_write_test_events".into(),
        };
        let mut client = Client::connect(&url, NoTls)?;
        ensure_schema(&mut client, &config)?;
        client.batch_execute("TRUNCATE checked_write_test_events RESTART IDENTITY")?;
        let hosts: Vec<_> = (0..2)
            .map(|_| PostgresProducer::new(&config, Uuid::new_v4()).map(|p| p.handle()))
            .collect::<Result<_, _>>()
            .map_err(anyhow::Error::msg)?;
        let [first, second]: [PostgresProducerHandle; 2] =
            hosts.try_into().map_err(|_| anyhow::anyhow!("two hosts"))?;
        let hosts = [&first, &second];
        let guard = |expected| RevisionGuard {
            entity_type: "GuardedEntity".into(),
            item_id: "authority".into(),
            expected,
        };
        let count = |client: &mut Client, revision: u64| -> anyhow::Result<i64> {
            Ok(client
                .query_one(
                    "SELECT COUNT(*) FROM checked_write_test_events \
                     WHERE (event->'item'->>'revision')::bigint = $1",
                    &[&i64::try_from(revision)?],
                )?
                .get(0))
        };

        first
            .persist_checked(vec![guarded_record(1, "SET")?], &guard(None))
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        anyhow::ensure!(
            count(&mut client, 1)? == 1,
            "committed when the call returned"
        );
        anyhow::ensure!(
            matches!(
                second.persist_checked(vec![guarded_record(1, "SET")?], &guard(None)),
                Err(CheckedPersistError::Conflict { actual: Some(1) })
            ),
            "a host that read no row is refused once one exists"
        );

        for revision in 1..=20_u64 {
            let outcomes: Vec<_> = std::thread::scope(|scope| {
                let writers: Vec<_> = hosts
                    .iter()
                    .map(|host| {
                        scope.spawn(move || {
                            host.persist_checked(
                                vec![
                                    guarded_record(revision + 1, "SET")?,
                                    guarded_record(revision + 1, "SET")?,
                                ],
                                &guard(Some(revision)),
                            )
                            .map_err(|error| anyhow::anyhow!("{error:?}"))
                        })
                    })
                    .collect();
                writers
                    .into_iter()
                    .map(std::thread::ScopedJoinHandle::join)
                    .collect()
            });
            let landed = outcomes
                .iter()
                .filter(|outcome| matches!(outcome, Ok(Ok(()))))
                .count();
            anyhow::ensure!(landed == 1, "revision {revision}: {landed} writers landed");
            anyhow::ensure!(
                count(&mut client, revision + 1)? == 2,
                "revision {revision}: the winner's two rows, and none of the loser's"
            );
        }

        first
            .persist_checked(vec![guarded_record(22, "DEL")?], &guard(Some(21)))
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        second
            .persist_checked(vec![guarded_record(1, "SET")?], &guard(None))
            .map_err(|error| {
                anyhow::anyhow!("a deleted item has no revision to conflict with: {error:?}")
            })?;
        Ok(())
    }
}
