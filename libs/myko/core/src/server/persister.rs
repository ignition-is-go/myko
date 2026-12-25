//! Trait for persisting events to a durable store.
//!
//! Implementations may be sync (in-memory/no-op) or internally async.
//! The `persist` call is fire-and-forget — the implementation handles delivery.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::wire::MEvent;

/// Error returned when event persistence fails.
#[derive(Debug, Clone)]
pub struct PersistError {
    pub entity_type: std::sync::Arc<str>,
    pub message: String,
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "persist failed for {}: {}",
            self.entity_type, self.message
        )
    }
}

impl std::error::Error for PersistError {}

/// Duration of the sliding rate window for `writes_per_second` calculation.
const RATE_WINDOW_SECS: f64 = 1.0;

/// Shared health state for a persister, readable from any thread.
#[derive(Debug)]
pub struct PersistHealth {
    /// Events queued but not yet written to the durable store.
    pub queued: AtomicU64,
    /// Lifetime count of successfully persisted events.
    pub total_persisted: AtomicU64,
    /// Lifetime count of failed persist attempts.
    pub total_errors: AtomicU64,
    /// Consecutive failures since last success (resets to 0 on success).
    pub consecutive_errors: AtomicU64,
    /// Most recent error message, if any.
    pub last_error: std::sync::RwLock<Option<String>>,
    /// How long writes may wait with none stored before [`Self::stalled`]
    /// says so. `None` sets no limit.
    stall_limit: Option<Duration>,
    /// Since when writes wait with none stored. `None` while none waits, and
    /// for a persister that does not report it.
    waiting_since: std::sync::RwLock<Option<Instant>>,
    /// Since when the oldest write waits, or a moment later. `None` as for
    /// `waiting_since`.
    oldest_since: std::sync::RwLock<Option<Instant>>,
    /// What the store cannot do for as long as it is open.
    limited: std::sync::RwLock<Option<String>>,
    /// Persisted count at the start of the current rate window.
    rate_window_count: AtomicU64,
    /// Start of the current rate window.
    rate_window_start: std::sync::RwLock<Instant>,
}

impl Default for PersistHealth {
    fn default() -> Self {
        Self {
            queued: AtomicU64::new(0),
            total_persisted: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            consecutive_errors: AtomicU64::new(0),
            last_error: std::sync::RwLock::new(None),
            stall_limit: None,
            waiting_since: std::sync::RwLock::new(None),
            oldest_since: std::sync::RwLock::new(None),
            limited: std::sync::RwLock::new(None),
            rate_window_count: AtomicU64::new(0),
            rate_window_start: std::sync::RwLock::new(Instant::now()),
        }
    }
}

impl PersistHealth {
    /// Health that also turns bad when writes wait for longer than `limit`
    /// with none stored, as on a disk that hangs and returns no error. The
    /// persister reports each change with [`Self::set_waiting_since`].
    #[must_use]
    pub fn with_stall_limit(limit: Option<Duration>) -> Self {
        Self {
            stall_limit: limit,
            ..Self::default()
        }
    }

    /// Sets since when writes wait with none stored. `None` when none waits.
    pub fn set_waiting_since(&self, since: Option<Instant>) {
        *self
            .waiting_since
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = since;
    }

    /// Sets since when the oldest write waits. `None` when none waits. While
    /// writes arrive faster than they are stored, each commit moves
    /// [`Self::set_waiting_since`], and this falls further and further behind.
    pub fn set_oldest_since(&self, since: Option<Instant>) {
        *self
            .oldest_since
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = since;
    }

    /// Sets what the store cannot do for as long as it is open, such as rows
    /// it holds back. The health is bad while this is set.
    pub fn set_limited(&self, why: Option<String>) {
        *self
            .limited
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = why;
    }

    /// Why the store is behind: it takes writes in, and one has waited for
    /// longer than the limit all the same. `None` while it keeps up.
    pub fn behind(&self) -> Option<String> {
        let limit = self.stall_limit?;
        let since = (*self
            .oldest_since
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner))?;
        (since.elapsed() >= limit).then(|| {
            format!(
                "{} write(s) wait, one of them for more than {limit:?}: they arrive faster than \
                 they are stored",
                self.queued.load(Ordering::Relaxed)
            )
        })
    }

    /// Everything that makes the store unhealthy besides an error that a
    /// write returned: it is stalled, it is behind, or it cannot do all it is
    /// asked to.
    pub fn trouble(&self) -> Option<String> {
        let limited = self
            .limited
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let all: Vec<_> = self
            .stalled()
            .or_else(|| self.behind())
            .into_iter()
            .chain(limited)
            .collect();
        (!all.is_empty()).then(|| all.join("; "))
    }

    /// Why the store counts as stalled: writes wait, and none was stored for
    /// longer than the limit. `None` while it works. It reads the clock, so
    /// it says so also while every thread of the persister hangs.
    pub fn stalled(&self) -> Option<String> {
        let limit = self.stall_limit?;
        let since = (*self
            .waiting_since
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner))?;
        (since.elapsed() > limit)
            .then(|| format!("writes wait, and the store took none in for more than {limit:?}"))
    }

    pub fn record_enqueue(&self) {
        self.queued.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_success(&self) {
        self.queued.fetch_sub(1, Ordering::Relaxed);
        self.total_persisted.fetch_add(1, Ordering::Relaxed);
        if self.consecutive_errors.swap(0, Ordering::Relaxed) > 0 {
            *self
                .last_error
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// Record a batch of successful writes, decrementing queued by `count`.
    pub fn record_success_batch(&self, count: u64) {
        self.queued.fetch_sub(count, Ordering::Relaxed);
        self.total_persisted.fetch_add(count, Ordering::Relaxed);
        if self.consecutive_errors.swap(0, Ordering::Relaxed) > 0 {
            *self
                .last_error
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    pub fn record_error(&self, msg: String) {
        self.queued.fetch_sub(1, Ordering::Relaxed);
        self.total_errors.fetch_add(1, Ordering::Relaxed);
        self.consecutive_errors.fetch_add(1, Ordering::Relaxed);
        *self
            .last_error
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
    }

    pub fn record_dropped(&self, msg: String) {
        self.total_errors.fetch_add(1, Ordering::Relaxed);
        self.consecutive_errors.fetch_add(1, Ordering::Relaxed);
        *self
            .last_error
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
    }

    /// Record an error without decrementing queued (event will be retried).
    pub fn record_error_no_dequeue(&self, msg: String) {
        self.total_errors.fetch_add(1, Ordering::Relaxed);
        self.consecutive_errors.fetch_add(1, Ordering::Relaxed);
        *self
            .last_error
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
    }

    /// Compute writes per second over a sliding window.
    ///
    /// Each call checks whether the window has elapsed. If so, it rotates the
    /// window and returns the rate from the completed window. Otherwise it
    /// returns the instantaneous rate within the current window.
    pub fn writes_per_second(&self) -> f64 {
        let current_total = self.total_persisted.load(Ordering::Relaxed);
        let elapsed = self
            .rate_window_start
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .elapsed()
            .as_secs_f64();

        if elapsed >= RATE_WINDOW_SECS {
            let mut start = self
                .rate_window_start
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let elapsed = start.elapsed().as_secs_f64();
            let window_count = self
                .rate_window_count
                .swap(current_total, Ordering::Relaxed);
            let delta = current_total.saturating_sub(window_count);
            *start = Instant::now();
            drop(start);
            num_traits::ToPrimitive::to_f64(&delta).unwrap_or(0.0) / elapsed
        } else if elapsed > 0.0 {
            let window_count = self.rate_window_count.load(Ordering::Relaxed);
            let delta = current_total.saturating_sub(window_count);
            num_traits::ToPrimitive::to_f64(&delta).unwrap_or(0.0) / elapsed
        } else {
            0.0
        }
    }
}

/// A precondition on a shared log: the newest event of one item must carry
/// this `revision` for the write guarded by it to land.
///
/// `expected` is `None` when the item must have no event yet, or when its
/// newest event is a delete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevisionGuard {
    pub entity_type: Arc<str>,
    pub item_id: Arc<str>,
    pub expected: Option<u64>,
}

/// Why a [`Persister::persist_checked`] write did not land.
#[derive(Clone, Debug)]
pub enum CheckedPersistError {
    /// Another writer's newer event is in the log. `actual` is the revision
    /// of the item's newest event there, or `None` if it has none.
    Conflict { actual: Option<u64> },
    /// The log could not be written.
    Failed(PersistError),
}

/// One write of a group that [`Persister::persist_whole`] takes.
pub struct GroupedWrite {
    pub record: super::EventRecord,
    /// As [`Persister::persist_record_with_preview`] takes it.
    pub preview: Option<Arc<crate::entities::undo::UndoPreviewInput>>,
}

/// Trait for persisting events to a durable store.
pub trait Persister: Send + Sync + 'static {
    /// Persist a single event.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn persist(&self, event: MEvent) -> Result<(), PersistError>;

    /// Persist an event with optional operation metadata. Legacy implementations
    /// keep receiving unchanged `MEvent` values, but discard the sidecar.
    /// Override this and `supports_provenance` together to retain provenance.
    ///
    /// # Errors
    /// Returns an error when persistence cannot be queued.
    fn persist_record(&self, record: super::EventRecord) -> Result<(), PersistError> {
        self.persist(record.event)
    }

    /// Whether this backend consumes transient field-diff previews.
    fn wants_undo_preview(&self) -> bool {
        false
    }

    /// Queue display-only data alongside an event; never persist the preview.
    /// # Errors
    /// Returns the same queue errors as `persist_record`.
    fn persist_record_with_preview(
        &self,
        record: super::EventRecord,
        _preview: Option<Arc<crate::entities::undo::UndoPreviewInput>>,
    ) -> Result<(), PersistError> {
        self.persist_record(record)
    }

    /// Opaque identity of the durable history this backend writes. It must
    /// match the configured history provider before checked undo is allowed.
    fn history_identity(&self) -> Option<String> {
        None
    }

    /// Whether `persist_record` retains its metadata. False means history through
    /// this backend cannot support provenance-based selection.
    fn supports_provenance(&self) -> bool {
        false
    }

    /// Record that the local causal transaction has no active commands or saga deliveries.
    /// Enqueue synchronously without reentering command execution; this orders
    /// completion before any subsequent reuse of the same tx.
    /// # Errors
    /// Returns an error if completion records are unsupported or cannot be queued.
    fn complete_transaction(
        &self,
        _tx: &str,
        _user: &crate::identity::UserId,
    ) -> Result<(), String> {
        Err("transaction completion is unsupported".into())
    }

    /// Wait until every previously enqueued event is durably committed.
    /// Unsupported backends must fail rather than promise read-after-write safety.
    /// # Errors
    /// Returns an error when durable acknowledgement is unavailable or fails.
    fn flush(&self) -> Result<(), String> {
        Err("durable persistence acknowledgement is unsupported".into())
    }

    /// Wait until the history holds every write that `rests_on` names, also of
    /// an operation that still runs, and every one that waits for nobody.
    /// Returns what others wrote before this and the history still lacks.
    /// Waits for no operation for longer than the time limit of the store
    /// after `since`. The caller holds no lock that such an operation needs.
    /// What the operation of this thread wrote itself is not waited for.
    /// # Errors
    /// Returns an error when durable acknowledgement is unavailable or fails,
    /// when an operation it waits for does not end in time, or when `rests_on`
    /// names a row that the operation of this thread wrote.
    fn settle(
        &self,
        rests_on: &crate::store::RestsOn,
        since: std::time::Instant,
    ) -> Result<crate::store::RestsOn, String> {
        let _ = (rests_on, since);
        self.flush().map(|()| crate::store::RestsOn::default())
    }

    /// The operation of this thread changes the row of `record` now, and hands
    /// the change over later, as a part of a group. Whoever sees the row before
    /// that rests on it.
    fn announce(&self, record: &super::EventRecord) {
        let _ = record;
    }

    /// Take a group of records. Returns before they are durable: an operation
    /// waits for its store, and for a store that joins none the caller calls
    /// [`Self::flush`] once it holds no lock. `finished` names the transaction and the user that the group is all of, and says
    /// that the transaction is at its end.
    ///
    /// A backend that can must store all of it in one step, so that a crash
    /// leaves the whole group or none of it. This default writes one record
    /// after the other, and leaves the end to [`Self::complete_transaction`].
    ///
    /// # Errors
    /// Returns an error when a record is refused.
    fn persist_whole(
        &self,
        writes: Vec<GroupedWrite>,
        _finished: Option<(&str, &crate::identity::UserId)>,
    ) -> Result<(), String> {
        for write in writes {
            self.persist_record_with_preview(write.record, write.preview)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Write `records` together, durably, only if `guard` still holds in the
    /// shared log, and return once they are committed.
    ///
    /// A backend with a log other hosts also write must check the guard and
    /// insert in one atomic step. The default has no such log, so nothing
    /// can have raced it: it queues the records and returns.
    ///
    /// # Errors
    ///
    /// Returns [`CheckedPersistError::Conflict`] when the guard no longer
    /// holds, and nothing is written.
    fn persist_checked(
        &self,
        records: Vec<super::EventRecord>,
        _guard: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        for record in records {
            self.persist_record(record)
                .map_err(CheckedPersistError::Failed)?;
        }
        Ok(())
    }

    /// The store that answers wait for, see [`Operation`](super::Operation).
    /// `None` for a backend that makes nobody wait.
    fn operations(&self) -> Option<Arc<dyn super::StoresOperations>> {
        None
    }

    /// Whether the host later reads back, as logged events, the rows it
    /// writes here. The host then tracks its own unseen rows so a row written
    /// out of order by another host cannot leave the two hosts disagreeing.
    fn tails_own_rows(&self) -> bool {
        false
    }

    /// Whether events written here survive a restart. Hosts use it to refuse
    /// to keep state such as sign-in sessions on a backend that drops it.
    fn durable(&self) -> bool {
        true
    }

    /// Whether the backend was closed on purpose and takes no more writes, as
    /// when a server stops. A write refused then is no fault.
    fn closed(&self) -> bool {
        false
    }

    /// Startup healthcheck hook.
    ///
    /// Persisters can override this to fail server startup when dependencies
    /// (broker, credentials, etc.) are not healthy.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn startup_healthcheck(&self) -> Result<(), String> {
        Ok(())
    }

    /// Why the backend cannot store rows of `entity_type`. A server asks for
    /// each type it registers when it starts, and does not start on a refusal,
    /// which is better than one at the first write.
    fn refuses_type(&self, _entity_type: &str) -> Option<String> {
        None
    }

    /// Health counters for monitoring persist throughput and errors.
    fn health(&self) -> Arc<PersistHealth> {
        // Default: always-healthy, zero counters
        static HEALTHY: std::sync::OnceLock<Arc<PersistHealth>> = std::sync::OnceLock::new();
        HEALTHY
            .get_or_init(|| Arc::new(PersistHealth::default()))
            .clone()
    }
}

/// No-op persister for in-memory-only operation (dev mode).
pub struct NullPersister;

impl Persister for NullPersister {
    fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
        Ok(())
    }

    fn durable(&self) -> bool {
        false
    }
}

/// No-op persister that intentionally drops all events for selected entity types.
pub struct BlackholePersister;

impl Persister for BlackholePersister {
    fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
        Ok(())
    }

    fn durable(&self) -> bool {
        false
    }
}

/// Resolves persisters by entity type using:
/// 1) per-entity override
/// 2) default persister
#[derive(Default, Clone)]
pub struct PersisterRouter {
    default: Option<Arc<dyn Persister>>,
    overrides: HashMap<String, Arc<dyn Persister>>,
}

impl PersisterRouter {
    /// Set the default persister used when no per-entity override exists.
    pub fn set_default(&mut self, persister: Option<Arc<dyn Persister>>) {
        self.default = persister;
    }

    /// Set a persister override for an entity type name (e.g. "Pulse").
    pub fn set_override(&mut self, entity_type: impl Into<String>, persister: Arc<dyn Persister>) {
        self.overrides.insert(entity_type.into(), persister);
    }

    /// Resolve the persister for an entity type.
    #[must_use]
    pub fn resolve(&self, entity_type: &str) -> Option<Arc<dyn Persister>> {
        self.overrides
            .get(entity_type)
            .cloned()
            .or_else(|| self.default.clone())
    }

    /// The stores that an answer waits for.
    pub(crate) fn operations(&self) -> impl Iterator<Item = Arc<dyn super::StoresOperations>> {
        self.default
            .iter()
            .chain(self.overrides.values())
            .filter_map(|persister| persister.operations())
    }

    /// The stores that keep a history, each once.
    fn histories(&self) -> impl Iterator<Item = &Arc<dyn Persister>> {
        let mut seen = std::collections::HashSet::new();
        self.default
            .iter()
            .chain(self.overrides.values())
            .filter(move |persister| {
                persister.supports_provenance()
                    && seen.insert(Arc::as_ptr(persister).cast::<()>().addr())
            })
    }

    /// As [`Persister::settle`], of every store that keeps a history. The
    /// answer to a command waits for every store, see
    /// [`Operation`](super::Operation).
    pub(crate) fn settle_all(
        &self,
        rests_on: &crate::store::RestsOn,
        since: std::time::Instant,
    ) -> Result<crate::store::RestsOn, String> {
        let mut lacks = crate::store::RestsOn::default();
        for persister in self.histories() {
            lacks.add(persister.settle(rests_on, since)?);
        }
        Ok(lacks)
    }

    pub(crate) fn flush_what_no_answer_waits_for(&self) -> Result<(), String> {
        self.histories()
            .filter(|persister| persister.operations().is_none())
            .try_for_each(|persister| persister.flush())
    }

    /// Get the shared health state from the default persister.
    ///
    /// Returns live atomic counters — callers can poll these to read
    /// current values. Returns a static zero-health if no default persister
    /// is configured.
    #[must_use]
    pub fn default_health(&self) -> Arc<PersistHealth> {
        self.default.as_ref().map_or_else(
            || {
                static HEALTHY: std::sync::OnceLock<Arc<PersistHealth>> =
                    std::sync::OnceLock::new();
                HEALTHY
                    .get_or_init(|| Arc::new(PersistHealth::default()))
                    .clone()
            },
            |p| p.health(),
        )
    }

    /// Checks that the persister of each entity type can store its rows.
    ///
    /// # Errors
    ///
    /// Names every type that is refused, and why.
    pub fn check_types(&self, entity_types: &[&str]) -> Result<(), String> {
        let refused: Vec<_> = entity_types
            .iter()
            .filter_map(|entity_type| {
                let why = self.resolve(entity_type)?.refuses_type(entity_type)?;
                Some(format!("{entity_type}: {why}"))
            })
            .collect();
        if refused.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "entity types that cannot be stored: {}",
                refused.join("; ")
            ))
        }
    }

    /// Run startup healthchecks for all resolved persisters across known entity types.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn startup_healthcheck(&self, entity_types: &[&str]) -> Result<(), String> {
        for entity_type in entity_types {
            if let Some(persister) = self.resolve(entity_type) {
                persister.startup_healthcheck().map_err(|reason| {
                    format!(
                        "Persister startup healthcheck failed for entity type `{entity_type}`: {reason}"
                    )
                })?;
            }
        }
        Ok(())
    }
}
