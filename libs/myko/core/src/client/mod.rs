use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
};

mod cbor_json;
#[cfg(not(target_arch = "wasm32"))]
mod durable_handler;
#[cfg(not(target_arch = "wasm32"))]
pub mod entity_sync;
mod lifecycle;
mod map_response;
mod query_map;
mod view_map;

pub use autosocket::SocketConnectionStatus as ConnectionStatus;
use autosocket::{CallbackGuard, SocketTransport, WsFrame};
use dashmap::DashMap;
#[cfg(not(target_arch = "wasm32"))]
pub use durable_handler::{
    HandlerClientError, HandlerConnection, HandlerConnector, HandlerFrame, NodeHandlerSubscription,
    ReactiveHandlerSubscription, ReactiveViewSubscription,
};
use hyphae::{
    Cell, CellImmutable, CellMap, CellMutable, CellValue, Gettable, JoinExt, MapExt, Materialize,
    Mutable, SubscriptionGuard, Watchable, WeakCellMap, flat,
};
pub use lifecycle::CommandLifecycle;
pub use query_map::QueryMapWatch;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tracing::{debug, error, info, trace, warn};
use url::Url;
pub use view_map::ViewMapWatch;

use crate::{
    command::{CommandId, CommandRequest, WrappedCommand},
    common::with_id::WithId,
    core::item::Eventable,
    entities::server::{GetPeerServers, Server},
    query::{QueryParams, QueryRequest},
    report::{ReportIdStatic, ReportParams, ReportRequest},
    view::{ViewParams, ViewRequest},
    wire::{
        MEvent, MykoMessage, PingData, QueryCursorWindow, QueryCursorWindowUpdate, QueryWindow,
        QueryWindowUpdate, WrappedQuery, WrappedReport, WrappedView, wrap_command_request,
        wrap_view,
    },
};

const MAX_DISCONNECTED_SENDS: usize = 1_024;

fn enqueue_disconnected_frame(
    pending: &mut VecDeque<WsFrame>,
    frame: WsFrame,
) -> Result<usize, String> {
    if pending.len() >= MAX_DISCONNECTED_SENDS {
        return Err(format!(
            "disconnected send queue reached its {MAX_DISCONNECTED_SENDS}-frame limit"
        ));
    }
    pending.push_back(frame);
    Ok(pending.len())
}

/// Wire protocol for encoding messages.
/// Defaults to JSON; clients opt into CBOR by calling `set_protocol`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, crate::TS)]
#[ts(export)]
pub enum MykoProtocol {
    JSON = 0,
    CBOR = 1,
}

impl From<u8> for MykoProtocol {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::JSON,
            _ => Self::CBOR,
        }
    }
}

impl From<MykoProtocol> for u8 {
    fn from(protocol: MykoProtocol) -> Self {
        match protocol {
            MykoProtocol::JSON => 0,
            MykoProtocol::CBOR => 1,
        }
    }
}

/// A live collection and the authoritative readiness of its current epoch.
///
/// `ready` is false until a valid sequence-zero snapshot arrives, resets on
/// disconnect, and becomes true even when the authoritative result is empty.
/// Existing list-only APIs remain available through [`Self::into_items`].
#[derive(Clone)]
pub struct ListWatch<T: CellValue> {
    items: Cell<Vec<T>, CellImmutable>,
    ready: Cell<bool, CellImmutable>,
    error: Cell<Option<String>, CellImmutable>,
    trace: Option<Cell<Option<QueryTrace>, CellImmutable>>,
}

impl<T: CellValue> ListWatch<T> {
    /// Latest server rejection for this subscription; data retains its existing shape.
    #[must_use]
    pub const fn error(&self) -> &Cell<Option<String>, CellImmutable> {
        &self.error
    }

    #[must_use]
    pub const fn items(&self) -> &Cell<Vec<T>, CellImmutable> {
        &self.items
    }

    #[must_use]
    pub const fn ready(&self) -> &Cell<bool, CellImmutable> {
        &self.ready
    }

    /// Metadata for a query watch, when the watch was created by `watch_query_state`.
    #[must_use]
    pub const fn query_trace(&self) -> Option<&Cell<Option<QueryTrace>, CellImmutable>> {
        self.trace.as_ref()
    }

    #[must_use]
    pub fn into_items(self) -> Cell<Vec<T>, CellImmutable> {
        self.items
    }
}

/// A bounded metadata observation from one query-watch transaction.
///
/// This type never retains a response payload or error string. A query watch
/// replaces its current value at each diagnostic boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryTrace {
    pub query_id: Arc<str>,
    pub tx: Arc<str>,
    pub epoch: u64,
    pub phase: QueryTracePhase,
    pub sequence: Option<u64>,
    pub row_count: Option<usize>,
    /// Milliseconds since this watch was created; it does not reset on reconnect.
    pub watch_elapsed_ms: u64,
    pub error_kind: Option<QueryTraceErrorKind>,
}

/// The last diagnostic boundary reached by a query-watch transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryTracePhase {
    SendAccepted,
    SendFailed,
    ResponseReceived,
    EnvelopeRejected,
    ItemRejected,
    SequenceRejected,
    SnapshotInstalled,
}

/// A payload-free classification of a rejected query-watch response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryTraceErrorKind {
    Send,
    Envelope,
    Item,
    Sequence,
}

#[derive(Clone)]
struct QueryTraceEmitter {
    trace: hyphae::cell::WeakCell<Option<QueryTrace>, CellMutable>,
    query_id: Arc<str>,
    tx: Arc<str>,
    epoch: Arc<AtomicU64>,
    seen_phases: Arc<Mutex<QueryTraceSeenPhases>>,
    started_at_ms: i64,
}

#[derive(Default)]
struct QueryTraceSeenPhases {
    epoch: u64,
    seen: u8,
}

impl QueryTraceEmitter {
    const fn phase_bit(phase: QueryTracePhase) -> u8 {
        match phase {
            QueryTracePhase::SendAccepted => 1,
            QueryTracePhase::SendFailed => 1 << 1,
            QueryTracePhase::ResponseReceived => 1 << 2,
            QueryTracePhase::EnvelopeRejected => 1 << 3,
            QueryTracePhase::ItemRejected => 1 << 4,
            QueryTracePhase::SequenceRejected => 1 << 5,
            QueryTracePhase::SnapshotInstalled => 1 << 6,
        }
    }

    fn reset_seen_phases(&self, epoch: u64) {
        let mut seen_phases = self
            .seen_phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.epoch.load(Ordering::Relaxed) != epoch {
            return;
        }
        seen_phases.epoch = epoch;
        seen_phases.seen = 0;
    }

    fn emit_once(
        &self,
        epoch: u64,
        phase: QueryTracePhase,
        sequence: Option<u64>,
        row_count: Option<usize>,
        error_kind: Option<QueryTraceErrorKind>,
    ) {
        let bit = Self::phase_bit(phase);
        {
            let mut seen_phases = self
                .seen_phases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if seen_phases.epoch != epoch || seen_phases.seen & bit != 0 {
                return;
            }
            seen_phases.seen |= bit;
        }
        self.emit_for_epoch(epoch, phase, sequence, row_count, error_kind);
    }

    fn emit_for_epoch(
        &self,
        epoch: u64,
        phase: QueryTracePhase,
        sequence: Option<u64>,
        row_count: Option<usize>,
        error_kind: Option<QueryTraceErrorKind>,
    ) {
        if self.epoch.load(Ordering::Relaxed) != epoch {
            return;
        }
        let Some(trace) = self.trace.upgrade() else {
            return;
        };
        let watch_elapsed_ms = chrono::Utc::now()
            .timestamp_millis()
            .saturating_sub(self.started_at_ms)
            .try_into()
            .unwrap_or_default();
        trace.set(Some(QueryTrace {
            query_id: self.query_id.clone(),
            tx: self.tx.clone(),
            epoch,
            phase,
            sequence,
            row_count,
            watch_elapsed_ms,
            error_kind,
        }));
    }
}

/// A query list watch with authoritative response readiness.
pub type QueryWatch<T> = ListWatch<Arc<T>>;
/// A view list watch with authoritative response readiness.
pub type ViewWatch<T> = ListWatch<T>;
/// A keyset-paginated query watch. Cursor controls are available on
/// [`WindowedQueryWatch`] without introducing another subscription type.
pub type CursorQueryWatch<T> = WindowedQueryWatch<T>;

/// A coherent snapshot of a live windowed query for direct UI consumption.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct WindowedQueryState<T: CellValue> {
    pub items: Vec<Arc<T>>,
    pub ready: bool,
    pub total_count: Option<usize>,
    pub window: Option<QueryWindow>,
    /// Zero-based page index when the acknowledged window has a non-zero limit.
    pub page_index: Option<usize>,
    /// Total number of pages when both the count and a non-zero limit are known.
    pub page_count: Option<usize>,
    pub has_previous_page: bool,
    pub has_next_page: bool,
}

impl<T: CellValue> WindowedQueryState<T> {
    fn new(
        items: Vec<Arc<T>>,
        ready: bool,
        total_count: Option<usize>,
        window: Option<QueryWindow>,
    ) -> Self {
        let page_index = window
            .as_ref()
            .and_then(|window| window.offset.checked_div(window.limit));
        let page_count = total_count
            .zip(window.as_ref())
            .and_then(|(total, window)| (window.limit > 0).then(|| total.div_ceil(window.limit)));
        let has_previous_page = ready
            && window
                .as_ref()
                .is_some_and(|window| window.limit > 0 && window.offset > 0);
        let has_next_page = ready
            && total_count
                .zip(window.as_ref())
                .is_some_and(|(total, window)| {
                    window.limit > 0 && window.offset.saturating_add(window.limit) < total
                });
        Self {
            items,
            ready,
            total_count,
            window,
            page_index,
            page_count,
            has_previous_page,
            has_next_page,
        }
    }
}

/// A live ordered query page with authoritative pagination metadata.
#[derive(Clone)]
pub struct WindowedQueryWatch<T: CellValue> {
    items: Cell<Vec<Arc<T>>, CellImmutable>,
    ready: Cell<bool, CellImmutable>,
    total_count: Cell<Option<usize>, CellImmutable>,
    window: Cell<Option<QueryWindow>, CellImmutable>,
    state: Cell<WindowedQueryState<T>, CellImmutable>,
    cursor_window: Arc<std::sync::Mutex<Option<QueryCursorWindow>>>,
    tx: Arc<str>,
    client: MykoClient,
    error: Cell<Option<String>, CellImmutable>,
}

impl<T: CellValue> WindowedQueryWatch<T> {
    /// Latest server rejection for this subscription; data retains its existing shape.
    #[must_use]
    pub const fn error(&self) -> &Cell<Option<String>, CellImmutable> {
        &self.error
    }

    #[must_use]
    pub const fn items(&self) -> &Cell<Vec<Arc<T>>, CellImmutable> {
        &self.items
    }

    #[must_use]
    pub const fn ready(&self) -> &Cell<bool, CellImmutable> {
        &self.ready
    }

    #[must_use]
    pub const fn total_count(&self) -> &Cell<Option<usize>, CellImmutable> {
        &self.total_count
    }

    #[must_use]
    pub const fn window(&self) -> &Cell<Option<QueryWindow>, CellImmutable> {
        &self.window
    }

    /// One coherent reactive value for rendering the page and its controls.
    #[must_use]
    pub const fn state(&self) -> &Cell<WindowedQueryState<T>, CellImmutable> {
        &self.state
    }

    /// Move this live subscription to another window without resubscribing.
    ///
    /// # Errors
    ///
    /// Returns an error if the control message cannot be encoded.
    pub fn set_window(&self, window: Option<QueryWindow>) -> Result<(), String> {
        let message = MykoMessage::QueryWindow(QueryWindowUpdate {
            tx: self.tx.to_string(),
            window,
        });
        let frame = self.client.encode_message(&message)?;
        *self
            .cursor_window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.client.send_or_queue(frame)
    }

    /// Move this live subscription to an exclusive ID-keyset page.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid cursor or when encoding fails.
    pub fn set_cursor_window(&self, window: QueryCursorWindow) -> Result<(), String> {
        window.validate()?;
        let message = MykoMessage::QueryCursorWindow(QueryCursorWindowUpdate {
            tx: self.tx.to_string(),
            window: window.clone(),
        });
        let frame = self.client.encode_message(&message)?;
        *self
            .cursor_window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(window);
        self.client.send_or_queue(frame)
    }

    /// Request the first keyset page.
    ///
    /// # Errors
    ///
    /// Returns an error when encoding the control message fails.
    pub fn first_cursor_page(&self, limit: usize) -> Result<(), String> {
        self.set_cursor_window(QueryCursorWindow::first(limit))
    }

    /// Request the keyset page immediately after the last visible item.
    ///
    /// # Errors
    ///
    /// Returns an error when encoding the control message fails.
    pub fn next_cursor_page(&self, limit: usize) -> Result<bool, String>
    where
        T: WithId,
    {
        let Some(cursor) = self.items.get().last().map(|item| item.id()) else {
            return Ok(false);
        };
        self.set_cursor_window(QueryCursorWindow::after(cursor, limit))?;
        Ok(true)
    }

    /// Request the keyset page immediately before the first visible item.
    ///
    /// # Errors
    ///
    /// Returns an error when encoding the control message fails.
    pub fn previous_cursor_page(&self, limit: usize) -> Result<bool, String>
    where
        T: WithId,
    {
        let Some(cursor) = self.items.get().first().map(|item| item.id()) else {
            return Ok(false);
        };
        self.set_cursor_window(QueryCursorWindow::before(cursor, limit))?;
        Ok(true)
    }

    /// Select a page using an absolute offset and limit.
    ///
    /// # Errors
    ///
    /// Returns an error if the control message cannot be encoded.
    pub fn set_page(&self, offset: usize, limit: usize) -> Result<(), String> {
        self.set_window(Some(QueryWindow { offset, limit }))
    }

    /// Request the next page when the acknowledged window has more rows.
    ///
    /// Returns `Ok(false)` when pagination metadata is not ready or the watch
    /// is already on its final page.
    ///
    /// # Errors
    ///
    /// Returns an error if the control message cannot be encoded.
    pub fn next_page(&self) -> Result<bool, String> {
        let state = self.state.get();
        let Some(window) = state.window else {
            return Ok(false);
        };
        if !state.has_next_page {
            return Ok(false);
        }
        let next_offset = window.offset.saturating_add(window.limit);
        self.set_page(next_offset, window.limit)?;
        Ok(true)
    }

    /// Request the previous page when the acknowledged window is not first.
    ///
    /// # Errors
    ///
    /// Returns an error if the control message cannot be encoded.
    pub fn previous_page(&self) -> Result<bool, String> {
        let state = self.state.get();
        let Some(window) = state.window else {
            return Ok(false);
        };
        if !state.has_previous_page {
            return Ok(false);
        }
        self.set_page(window.offset.saturating_sub(window.limit), window.limit)?;
        Ok(true)
    }

    /// Request the first page when the acknowledged window is not first.
    ///
    /// # Errors
    ///
    /// Returns an error if the control message cannot be encoded.
    pub fn first_page(&self) -> Result<bool, String> {
        let state = self.state.get();
        let Some(window) = state.window else {
            return Ok(false);
        };
        if !state.has_previous_page {
            return Ok(false);
        }
        self.set_page(0, window.limit)?;
        Ok(true)
    }

    /// Request a zero-based page index when it is within the known result set.
    ///
    /// # Errors
    ///
    /// Returns an error if the control message cannot be encoded.
    pub fn set_page_index(&self, page_index: usize) -> Result<bool, String> {
        let state = self.state.get();
        if !state.ready {
            return Ok(false);
        }
        let Some(window) = state.window.as_ref() else {
            return Ok(false);
        };
        let Some(page_count) = state.page_count else {
            return Ok(false);
        };
        if window.limit == 0 || page_index >= page_count || state.page_index == Some(page_index) {
            return Ok(false);
        }
        let Some(offset) = page_index.checked_mul(window.limit) else {
            return Ok(false);
        };
        self.set_page(offset, window.limit)?;
        Ok(true)
    }

    /// Request the final page when its position is known and not already active.
    ///
    /// # Errors
    ///
    /// Returns an error if the control message cannot be encoded.
    pub fn last_page(&self) -> Result<bool, String> {
        let state = self.state.get();
        let Some(page_count) = state.page_count else {
            return Ok(false);
        };
        let Some(last_page) = page_count.checked_sub(1) else {
            return Ok(false);
        };
        self.set_page_index(last_page)
    }
}

/// Response handler for incoming command responses (one-shot).
type CommandResponseHandler = Box<dyn FnOnce(Result<Value, String>) + Send>;

/// A registered response handler plus the command id, captured only when a
/// lifecycle observer existed at send time.
type PendingCommandResponse = (Option<Arc<str>>, CommandResponseHandler);

/// Handler for incoming query responses.
type QueryHandler = Arc<dyn Fn(Value) + Send + Sync>;

/// Handler for incoming report responses.
type ReportHandler = Arc<dyn Fn(Value) + Send + Sync>;
type ReportResultHandler = Arc<dyn Fn(Result<Value, String>) + Send + Sync>;

/// Handler for incoming command requests (from server).
type CommandRequestHandler = Arc<dyn Fn(Value, CommandResponder) + Send + Sync>;

fn clone_handler<H: ?Sized>(
    handlers: &DashMap<Arc<str>, Arc<H>>,
    key: &Arc<str>,
) -> Option<Arc<H>> {
    // Callbacks may cancel or replace their own registration. Return only an
    // owned handler so every caller releases the DashMap guard before invoking it.
    handlers.get(key).map(|entry| Arc::clone(entry.value()))
}

fn dispatch_query_response(
    handlers: &DashMap<Arc<str>, QueryHandler>,
    tx: &Arc<str>,
    response: Value,
) {
    if let Some(handler) = clone_handler(handlers, tx) {
        handler(response);
    }
}

fn dispatch_report_response(
    handlers: &DashMap<Arc<str>, ReportHandler>,
    tx: &Arc<str>,
    response: Value,
) {
    if let Some(handler) = clone_handler(handlers, tx) {
        handler(response);
    }
}

fn dispatch_report_result(inner: &MykoClientInner, tx: &Arc<str>, response: Result<Value, String>) {
    if let Some(handler) = clone_handler(&inner.report_result_handlers, tx) {
        handler(response);
    } else if let Ok(value) = response {
        dispatch_report_response(&inner.report_handlers, tx, value);
    }
}

fn dispatch_command_request(
    handlers: &DashMap<Arc<str>, CommandRequestHandler>,
    command_id: &Arc<str>,
    command: Value,
    responder: CommandResponder,
) {
    if let Some(handler) = clone_handler(handlers, command_id) {
        handler(command, responder);
    }
}

type QueryState<T> = Arc<Mutex<HashMap<Arc<str>, Arc<T>>>>;
type SharedMapWatchParts<T> = (
    CellMap<Arc<str>, Arc<T>, CellImmutable>,
    Cell<bool, CellImmutable>,
    Cell<Option<String>, CellImmutable>,
    Option<Arc<view_map::ViewSamplingControl>>,
);

// ─────────────────────────────────────────────────────────────────────────────
// CommandResponder — allows sync command handlers to send responses
// ─────────────────────────────────────────────────────────────────────────────

/// Allows a command handler to send a response back to the server.
pub struct CommandResponder {
    socket: Arc<dyn SocketTransport>,
    protocol: Arc<AtomicU8>,
    tx: String,
    command_id: Arc<str>,
}

impl CommandResponder {
    /// Send a successful response.
    pub fn respond_ok(&self, response: Value) {
        let resp = crate::command::CommandResponse {
            tx: self.tx.clone(),
            response,
        };
        let msg = MykoMessage::CommandResponse(resp);
        if let Some(frame) = encode_protocol(&self.protocol, &msg) {
            let _ = self.socket.send(frame);
        }
    }

    /// Send an error response.
    pub fn respond_err(&self, message: String) {
        let err = crate::command::CommandError::new(
            self.tx.clone(),
            self.command_id.to_string(),
            message,
        );
        let msg = MykoMessage::CommandError(err);
        if let Some(frame) = encode_protocol(&self.protocol, &msg) {
            let _ = self.socket.send(frame);
        }
    }
}

fn encode_protocol(protocol: &AtomicU8, msg: &MykoMessage) -> Option<WsFrame> {
    match MykoProtocol::from(protocol.load(Ordering::SeqCst)) {
        MykoProtocol::JSON => serde_json::to_string(msg).ok().map(WsFrame::Text),
        MykoProtocol::CBOR => {
            let mut bytes = Vec::new();
            ciborium::ser::into_writer(msg, &mut bytes).ok()?;
            Some(WsFrame::Binary(bytes))
        }
    }
}

fn next_subscription_tx() -> Arc<str> {
    uuid::Uuid::new_v4().to_string().into()
}

// ─────────────────────────────────────────────────────────────────────────────
// Subscription cancel helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Create a guard that sends a cancel message and removes the handler on drop.
fn query_cancel_guard(tx: Arc<str>, inner: Arc<MykoClientInner>) -> SubscriptionGuard {
    let tx_for_log = tx.clone();
    debug!("query_cancel_guard: created for tx={}", tx_for_log);
    SubscriptionGuard::from_callback(move || {
        info!("query_cancel_guard: cancelling tx={}", tx);
        inner.query_handlers.remove(&tx);
        inner.subscription_errors.remove(&tx);
        let msg = MykoMessage::QueryCancel(crate::wire::CancelSubscription { tx: tx.to_string() });
        if let Some(frame) = encode_protocol(&inner.protocol, &msg) {
            match inner.socket.send(frame) {
                Ok(()) => debug!("query_cancel_guard: sent QueryCancel tx={}", tx),
                Err(e) => warn!(
                    "query_cancel_guard: failed to send QueryCancel tx={}: {}",
                    tx, e
                ),
            }
        }
    })
}

/// Cancel guard for views. View responses share the `query_handlers`
/// dispatch table on the client, but the server requires a `ViewCancel`
/// to release the view subscription (not a `QueryCancel`).
fn view_cancel_guard(tx: Arc<str>, inner: Arc<MykoClientInner>) -> SubscriptionGuard {
    let tx_for_log = tx.clone();
    debug!("view_cancel_guard: created for tx={}", tx_for_log);
    SubscriptionGuard::from_callback(move || {
        info!("view_cancel_guard: cancelling tx={}", tx);
        inner.query_handlers.remove(&tx);
        inner.subscription_errors.remove(&tx);
        let msg = MykoMessage::ViewCancel(crate::wire::CancelSubscription { tx: tx.to_string() });
        if let Some(frame) = encode_protocol(&inner.protocol, &msg) {
            match inner.socket.send(frame) {
                Ok(()) => debug!("view_cancel_guard: sent ViewCancel tx={}", tx),
                Err(e) => warn!(
                    "view_cancel_guard: failed to send ViewCancel tx={}: {}",
                    tx, e
                ),
            }
        }
    })
}

fn report_cancel_guard(tx: Arc<str>, inner: Arc<MykoClientInner>) -> SubscriptionGuard {
    let tx_for_log = tx.clone();
    debug!("report_cancel_guard: created for tx={}", tx_for_log);
    SubscriptionGuard::from_callback(move || {
        info!("report_cancel_guard: cancelling tx={}", tx);
        inner.report_handlers.remove(&tx);
        inner.report_result_handlers.remove(&tx);
        let msg = MykoMessage::ReportCancel(crate::wire::CancelSubscription { tx: tx.to_string() });
        if let Some(frame) = encode_protocol(&inner.protocol, &msg) {
            match inner.socket.send(frame) {
                Ok(()) => debug!("report_cancel_guard: sent ReportCancel tx={}", tx),
                Err(e) => warn!(
                    "report_cancel_guard: failed to send ReportCancel tx={}: {}",
                    tx, e
                ),
            }
        }
    })
}

fn list_watch_cache_guard(
    cache_key: String,
    tx: Arc<str>,
    inner: Arc<MykoClientInner>,
) -> SubscriptionGuard {
    SubscriptionGuard::from_callback(move || {
        let _gate = inner
            .list_watch_cache_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remove = inner
            .list_watch_cache
            .get(&cache_key)
            .is_some_and(|entry| entry.tx() == tx.as_ref());
        if remove {
            inner.list_watch_cache.remove(&cache_key);
        }
    })
}

fn map_watch_cache_guard(
    cache_key: String,
    tx: Arc<str>,
    inner: Arc<MykoClientInner>,
) -> SubscriptionGuard {
    SubscriptionGuard::from_callback(move || {
        let _gate = inner
            .map_watch_cache_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remove = inner
            .map_watch_cache
            .get(&cache_key)
            .is_some_and(|entry| entry.tx() == tx.as_ref());
        if remove {
            inner.map_watch_cache.remove(&cache_key);
        }
    })
}

fn retain_cell_guard<T: CellValue>(cell: Cell<T, CellImmutable>) -> SubscriptionGuard {
    SubscriptionGuard::from_callback(move || {
        let _ = &cell;
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Report cache — deduplicate identical report subscriptions over the wire
// ─────────────────────────────────────────────────────────────────────────────

trait ClientReportCacheEntryDyn: Any + Send + Sync {
    fn as_any(&self) -> &dyn Any;
}

struct ClientReportCacheEntry<T> {
    weak: hyphae::cell::WeakCell<T, CellImmutable>,
}

impl<T: Clone + Send + Sync + 'static> ClientReportCacheEntry<T> {
    fn new(cell: &Cell<T, CellImmutable>) -> Self {
        Self {
            weak: cell.downgrade(),
        }
    }

    fn get(&self) -> Option<Cell<T, CellImmutable>> {
        self.weak.upgrade()
    }
}

impl<T: Clone + Send + Sync + 'static> ClientReportCacheEntryDyn for ClientReportCacheEntry<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

// Query/view list watches cache both cells so readiness and data share one
// server subscription. Entries are weak and are removed by the final watch's
// ownership guard.
trait ClientListWatchCacheEntryDyn: Any + Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn tx(&self) -> &str;
}

struct ClientListWatchCacheEntry<T: CellValue> {
    tx: Arc<str>,
    items: hyphae::cell::WeakCell<Vec<T>, CellImmutable>,
    ready: hyphae::cell::WeakCell<bool, CellImmutable>,
    error: hyphae::cell::WeakCell<Option<String>, CellImmutable>,
    trace: Option<hyphae::cell::WeakCell<Option<QueryTrace>, CellImmutable>>,
}

impl<T: CellValue> ClientListWatchCacheEntry<T> {
    fn new(tx: Arc<str>, watch: &ListWatch<T>) -> Self {
        Self {
            tx,
            items: watch.items.downgrade(),
            ready: watch.ready.downgrade(),
            error: watch.error.downgrade(),
            trace: watch.trace.as_ref().map(Cell::downgrade),
        }
    }

    fn get(&self) -> Option<ListWatch<T>> {
        Some(ListWatch {
            items: self.items.upgrade()?,
            ready: self.ready.upgrade()?,
            error: self.error.upgrade()?,
            trace: match self.trace.as_ref() {
                Some(trace) => Some(trace.upgrade()?),
                None => None,
            },
        })
    }
}

impl<T: CellValue> ClientListWatchCacheEntryDyn for ClientListWatchCacheEntry<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn tx(&self) -> &str {
        &self.tx
    }
}

struct ClientWindowWatchCacheEntry<T: CellValue> {
    tx: Arc<str>,
    items: hyphae::cell::WeakCell<Vec<Arc<T>>, CellImmutable>,
    ready: hyphae::cell::WeakCell<bool, CellImmutable>,
    total_count: hyphae::cell::WeakCell<Option<usize>, CellImmutable>,
    window: hyphae::cell::WeakCell<Option<QueryWindow>, CellImmutable>,
    state: hyphae::cell::WeakCell<WindowedQueryState<T>, CellImmutable>,
    cursor_window: Arc<std::sync::Mutex<Option<QueryCursorWindow>>>,
    error: hyphae::cell::WeakCell<Option<String>, CellImmutable>,
}

impl<T: CellValue> ClientWindowWatchCacheEntry<T> {
    fn new(watch: &WindowedQueryWatch<T>) -> Self {
        Self {
            tx: watch.tx.clone(),
            items: watch.items.downgrade(),
            ready: watch.ready.downgrade(),
            error: watch.error.downgrade(),
            total_count: watch.total_count.downgrade(),
            window: watch.window.downgrade(),
            state: watch.state.downgrade(),
            cursor_window: watch.cursor_window.clone(),
        }
    }

    fn get(&self, client: MykoClient) -> Option<WindowedQueryWatch<T>> {
        Some(WindowedQueryWatch {
            items: self.items.upgrade()?,
            ready: self.ready.upgrade()?,
            error: self.error.upgrade()?,
            total_count: self.total_count.upgrade()?,
            window: self.window.upgrade()?,
            state: self.state.upgrade()?,
            cursor_window: self.cursor_window.clone(),
            tx: self.tx.clone(),
            client,
        })
    }
}

impl<T: CellValue> ClientListWatchCacheEntryDyn for ClientWindowWatchCacheEntry<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn tx(&self) -> &str {
        &self.tx
    }
}

trait ClientMapWatchCacheEntryDyn: Any + Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn tx(&self) -> &str;
}

struct ClientMapWatchCacheEntry<T: CellValue> {
    tx: Arc<str>,
    map: WeakCellMap<Arc<str>, Arc<T>>,
    ready: hyphae::cell::WeakCell<bool, CellImmutable>,
    sampling: Option<Arc<view_map::ViewSamplingControl>>,
}

impl<T: CellValue> ClientMapWatchCacheEntry<T> {
    fn new(
        tx: Arc<str>,
        map: &CellMap<Arc<str>, Arc<T>, CellImmutable>,
        ready: &Cell<bool, CellImmutable>,
        sampling: Option<Arc<view_map::ViewSamplingControl>>,
    ) -> Self {
        Self {
            tx,
            map: map.downgrade(),
            ready: ready.downgrade(),
            sampling,
        }
    }

    fn get(&self, error: Cell<Option<String>, CellImmutable>) -> Option<SharedMapWatchParts<T>> {
        Some((
            self.map.upgrade()?.lock(),
            self.ready.upgrade()?,
            error,
            self.sampling.clone(),
        ))
    }
}

impl<T: CellValue> ClientMapWatchCacheEntryDyn for ClientMapWatchCacheEntry<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn tx(&self) -> &str {
        &self.tx
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// MykoClient
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct MykoClient {
    inner: Arc<MykoClientInner>,
    #[cfg(not(target_arch = "wasm32"))]
    handler_connector: Option<Arc<dyn HandlerConnector>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MykoClientOptions {
    pub auto_reconnect: bool,
    pub peer_failover: bool,
    pub app_ping: bool,
}

impl Default for MykoClientOptions {
    fn default() -> Self {
        Self {
            auto_reconnect: true,
            peer_failover: false,
            app_ping: true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingFlushPhase {
    Idle,
    Requested,
    Draining,
    DrainingWithRequest,
}

impl PendingFlushPhase {
    const fn request(&mut self) {
        *self = match self {
            Self::Idle | Self::Requested => Self::Requested,
            Self::Draining | Self::DrainingWithRequest => Self::DrainingWithRequest,
        };
    }
}

struct ConnectionReadiness {
    ready: bool,
    flush: PendingFlushPhase,
}

struct MykoClientInner {
    socket: Arc<dyn SocketTransport>,
    protocol: Arc<AtomicU8>,
    last_message: Cell<Option<Value>, CellMutable>,
    capture_last_message: AtomicBool,
    ping_ms: Cell<Option<u64>, CellMutable>,
    peer_failover_enabled: bool,
    known_servers: Mutex<Vec<String>>,
    current_address: Mutex<Option<String>>,
    peer_failover_status_guard: Mutex<Option<SubscriptionGuard>>,
    peer_discovery_guard: Mutex<Option<SubscriptionGuard>>,

    // Dispatch maps keyed by tx
    subscription_errors: DashMap<Arc<str>, Cell<Option<String>, CellMutable>>,
    query_handlers: DashMap<Arc<str>, QueryHandler>,
    report_handlers: DashMap<Arc<str>, ReportHandler>,
    report_result_handlers: DashMap<Arc<str>, ReportResultHandler>,
    command_response_handlers: Mutex<HashMap<String, PendingCommandResponse>>,
    command_request_handlers: DashMap<Arc<str>, CommandRequestHandler>,
    command_observers: lifecycle::CommandObservers,

    // Report subscription cache — keyed by report_id:params_hash
    report_cache: DashMap<String, Box<dyn ClientReportCacheEntryDyn>>,

    // Query/view list subscription cache — keyed by kind:id:item:params_hash.
    list_watch_cache: DashMap<String, Box<dyn ClientListWatchCacheEntryDyn>>,
    list_watch_cache_gate: Mutex<()>,

    // Fine-grained map watches use a separate representation/cache namespace.
    map_watch_cache: DashMap<String, Box<dyn ClientMapWatchCacheEntryDyn>>,
    map_watch_cache_gate: Mutex<()>,

    // Lossless frames queued while disconnected, capped at an explicit
    // admission boundary.
    pending_sends: Mutex<VecDeque<WsFrame>>,
    readiness: Mutex<ConnectionReadiness>,

    // One pending report outcome per subscription. A capacity-one wake channel
    // coalesces bursts without allowing response memory to grow per frame.
    report_dispatch_pending: Mutex<HashMap<Arc<str>, Result<serde_json::Value, String>>>,
    report_dispatch_tx: flume::Sender<()>,

    // Guards that keep subscriptions alive
    _read_guard: CallbackGuard,
    _report_dispatch_guard: CallbackGuard,
    _status_guard: SubscriptionGuard,
    _intended_guard: SubscriptionGuard,
}

impl Default for MykoClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MykoClient {
    fn subscription_error(&self, tx: &str) -> Cell<Option<String>, CellImmutable> {
        self.inner
            .subscription_errors
            .entry(Arc::from(tx))
            .or_insert_with(|| Cell::new(None))
            .clone()
            .lock()
    }

    fn try_register_query_handler(&self, tx: Arc<str>, handler: QueryHandler) -> bool {
        let error = self
            .inner
            .subscription_errors
            .entry(tx.clone())
            .or_insert_with(|| Cell::new(None))
            .clone();
        let handler: QueryHandler = Arc::new(move |response| {
            if let Some(message) = response.get("error").and_then(Value::as_str) {
                error.set(Some(message.to_string()));
                return;
            }
            if error.get().is_some() {
                error.set(None);
            }
            handler(response);
        });
        match self.inner.query_handlers.entry(tx) {
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(handler);
                true
            }
            dashmap::mapref::entry::Entry::Occupied(_) => false,
        }
    }

    fn cached_list_watch<T: CellValue>(&self, cache_key: &str) -> Option<ListWatch<T>> {
        let existing = self.inner.list_watch_cache.get(cache_key)?;
        existing
            .as_any()
            .downcast_ref::<ClientListWatchCacheEntry<T>>()?
            .get()
    }

    fn cache_list_watch<T: CellValue>(
        &self,
        cache_key: String,
        tx: Arc<str>,
        watch: &ListWatch<T>,
    ) {
        self.inner.list_watch_cache.insert(
            cache_key,
            Box::new(ClientListWatchCacheEntry::new(tx, watch)),
        );
    }

    fn cached_window_watch<T: CellValue>(&self, cache_key: &str) -> Option<WindowedQueryWatch<T>> {
        let existing = self.inner.list_watch_cache.get(cache_key)?;
        existing
            .as_any()
            .downcast_ref::<ClientWindowWatchCacheEntry<T>>()?
            .get(self.clone())
    }

    fn cache_window_watch<T: CellValue>(&self, cache_key: String, watch: &WindowedQueryWatch<T>) {
        self.inner
            .list_watch_cache
            .insert(cache_key, Box::new(ClientWindowWatchCacheEntry::new(watch)));
    }

    fn cached_map_watch<T: CellValue>(&self, cache_key: &str) -> Option<SharedMapWatchParts<T>> {
        let existing = self.inner.map_watch_cache.get(cache_key)?;
        existing
            .as_any()
            .downcast_ref::<ClientMapWatchCacheEntry<T>>()?
            .get(self.subscription_error(existing.tx()))
    }

    fn cache_map_watch<T: CellValue>(
        &self,
        cache_key: String,
        tx: Arc<str>,
        map: &CellMap<Arc<str>, Arc<T>, CellImmutable>,
        ready: &Cell<bool, CellImmutable>,
        sampling: Option<Arc<view_map::ViewSamplingControl>>,
    ) {
        self.inner.map_watch_cache.insert(
            cache_key,
            Box::new(ClientMapWatchCacheEntry::new(tx, map, ready, sampling)),
        );
    }

    /// Create a new `MykoClient` with the platform-default transport.
    ///
    /// On native: uses `AutoReconnectSocket` (tokio-tungstenite).
    /// On WASM: uses `WasmSocket` (web-sys WebSocket).
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(MykoClientOptions::default())
    }

    /// Create a client with peer failover enabled.
    #[must_use]
    pub fn with_failover() -> Self {
        Self::with_options(MykoClientOptions {
            auto_reconnect: true,
            peer_failover: true,
            app_ping: true,
        })
    }

    /// Create a new `MykoClient` with configurable transport auto-reconnect behavior.
    #[must_use]
    pub fn new_with_auto_reconnect(auto_reconnect: bool) -> Self {
        Self::with_options(MykoClientOptions {
            auto_reconnect,
            peer_failover: false,
            app_ping: true,
        })
    }

    /// Create a new `MykoClient` with explicit options.
    #[must_use]
    pub fn with_options(options: MykoClientOptions) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let socket: Arc<dyn SocketTransport> = Arc::new(
            autosocket::AutoReconnectSocket::with_auto_reconnect_and_limits(
                options.auto_reconnect,
                crate::WS_MAX_MESSAGE_SIZE_BYTES,
                crate::WS_MAX_FRAME_SIZE_BYTES,
            ),
        );

        #[cfg(target_arch = "wasm32")]
        let socket: Arc<dyn SocketTransport> = Arc::new(
            autosocket::WasmSocket::with_auto_reconnect(options.auto_reconnect),
        );

        Self::with_transport_and_options(&socket, options)
    }

    /// Create a `MykoClient` with a custom transport implementation.
    pub fn with_transport(transport: Arc<dyn SocketTransport>) -> Self {
        let client = Self::with_transport_and_options(&transport, MykoClientOptions::default());
        drop(transport);
        client
    }

    fn build_read_guard(
        weak: &std::sync::Weak<MykoClientInner>,
        transport: &Arc<dyn SocketTransport>,
    ) -> CallbackGuard {
        let weak = weak.clone();
        let rx = transport.read_rx();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (cancel_tx, cancel_rx) = flume::bounded(1);
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_cancelled = Arc::clone(&cancelled);
            let handle = std::thread::spawn(move || {
                loop {
                    let selected = flume::Selector::new()
                        .recv(&cancel_rx, |_| None)
                        .recv(&rx, Some)
                        .wait();
                    if worker_cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    match selected {
                        Some(Ok(frame)) => {
                            let Some(inner) = weak.upgrade() else { break };
                            Self::handle_frame(&inner, &frame);
                        }
                        Some(Err(_)) | None => break,
                    }
                }
            });
            CallbackGuard::new(move || {
                cancelled.store(true, Ordering::Release);
                let _ = cancel_tx.send(());
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            let weak_for_callback = weak.clone();
            if let Some(guard) = transport.set_frame_callback(Arc::new(move |frame| {
                let Some(inner) = weak_for_callback.upgrade() else {
                    return;
                };
                Self::handle_frame(&inner, &frame);
            })) {
                return guard;
            }

            // Custom transports may only implement the channel API. Keep
            // draining it on WASM rather than silently dropping every frame.
            let cancelled = Arc::new(AtomicBool::new(false));
            let cancelled_for_task = Arc::clone(&cancelled);
            wasm_bindgen_futures::spawn_local(async move {
                loop {
                    while let Ok(frame) = rx.try_recv() {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        Self::handle_frame(&inner, &frame);
                    }
                    if cancelled_for_task.load(Ordering::SeqCst) || rx.is_disconnected() {
                        break;
                    }
                    gloo_timers::future::TimeoutFuture::new(8).await;
                }
            });
            CallbackGuard::new(move || cancelled.store(true, Ordering::SeqCst))
        }
    }

    fn build_report_dispatch_guard(
        weak: &std::sync::Weak<MykoClientInner>,
        receiver: &flume::Receiver<()>,
    ) -> CallbackGuard {
        let weak = weak.clone();
        let rx = receiver.clone();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (cancel_tx, cancel_rx) = flume::bounded(1);
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_cancelled = Arc::clone(&cancelled);
            let handle = std::thread::spawn(move || {
                loop {
                    let selected = flume::Selector::new()
                        .recv(&cancel_rx, |_| None)
                        .recv(&rx, Some)
                        .wait();
                    if worker_cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    match selected {
                        Some(Ok(())) => {
                            let Some(inner) = weak.upgrade() else { break };
                            Self::dispatch_pending_reports(&inner);
                        }
                        Some(Err(_)) | None => break,
                    }
                }
            });
            CallbackGuard::new(move || {
                cancelled.store(true, Ordering::Release);
                let _ = cancel_tx.send(());
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                loop {
                    while let Ok(()) = rx.try_recv() {
                        let Some(inner) = weak.upgrade() else { return };
                        Self::dispatch_pending_reports(&inner);
                    }
                    if rx.is_disconnected() {
                        break;
                    }
                    gloo_timers::future::TimeoutFuture::new(8).await;
                }
            });
            CallbackGuard::noop()
        }
    }

    fn dispatch_pending_reports(inner: &MykoClientInner) {
        let pending = {
            let mut pending = inner
                .report_dispatch_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *pending)
        };
        for (tx, response) in pending {
            dispatch_report_result(inner, &tx, response);
        }
    }

    fn with_transport_and_options(
        transport: &Arc<dyn SocketTransport>,
        options: MykoClientOptions,
    ) -> Self {
        let protocol = Arc::new(AtomicU8::new(MykoProtocol::JSON.into()));
        let last_message = Cell::new(None).with_name("last_message");
        let ping_ms = Cell::new(None).with_name("ping_ms");

        let query_handlers: DashMap<Arc<str>, QueryHandler> = DashMap::new();
        let report_handlers: DashMap<Arc<str>, ReportHandler> = DashMap::new();
        let command_response_handlers: Mutex<HashMap<String, PendingCommandResponse>> =
            Mutex::new(HashMap::new());
        let command_request_handlers: DashMap<Arc<str>, CommandRequestHandler> = DashMap::new();
        let pending_sends = Mutex::new(VecDeque::with_capacity(MAX_DISCONNECTED_SENDS));

        let report_dispatch_pending = Mutex::new(HashMap::new());
        let (report_dispatch_tx, report_dispatch_rx) = flume::bounded::<()>(1);

        // We need to set up the callbacks, but they reference the inner struct.
        // Use a two-step initialization: create with noop guards, then replace.
        let inner = Arc::new_cyclic(|weak| {
            let read_guard = Self::build_read_guard(weak, transport);

            // Dedicated worker for report-response payloads. Drains the
            // channel FIFO and calls each registered handler synchronously
            // — so the order of handler invocations is identical to the
            // order of incoming frames. The WS read thread enqueues and
            // returns immediately.
            let report_dispatch_guard =
                Self::build_report_dispatch_guard(weak, &report_dispatch_rx);

            let weak_for_status = weak.clone();
            let status_guard = transport
                .actual_connection_state()
                .subscribe(move |signal| {
                    let Some(inner) = weak_for_status.upgrade() else {
                        return;
                    };
                    let hyphae::Signal::Value(status) = signal else {
                        return;
                    };
                    let conn_status = (**status).clone();
                    let errors: Vec<_> = inner
                        .subscription_errors
                        .iter()
                        .map(|entry| entry.value().clone())
                        .collect();
                    for error in errors {
                        error.set(None);
                    }

                    if !matches!(conn_status, ConnectionStatus::Connected(_)) {
                        inner.ping_ms.set(None);
                    }

                    update_connection_readiness(&inner);
                });
            let weak_for_intended = weak.clone();
            let intended_guard = transport
                .intended_connection_state()
                .subscribe(move |signal| {
                    if signal.value_ref().is_some()
                        && let Some(inner) = weak_for_intended.upgrade()
                    {
                        update_connection_readiness(&inner);
                    }
                });

            MykoClientInner {
                socket: transport.clone(),
                protocol: protocol.clone(),
                last_message,
                capture_last_message: AtomicBool::new(true),
                ping_ms,
                peer_failover_enabled: options.peer_failover,
                known_servers: Mutex::new(Vec::new()),
                current_address: Mutex::new(None),
                peer_failover_status_guard: Mutex::new(None),
                peer_discovery_guard: Mutex::new(None),
                subscription_errors: DashMap::new(),
                query_handlers,
                report_handlers,
                report_result_handlers: DashMap::new(),
                command_response_handlers,
                command_request_handlers,
                command_observers: lifecycle::CommandObservers::default(),
                report_cache: DashMap::new(),
                list_watch_cache: DashMap::new(),
                list_watch_cache_gate: Mutex::new(()),
                map_watch_cache: DashMap::new(),
                map_watch_cache_gate: Mutex::new(()),
                pending_sends,
                report_dispatch_pending,
                readiness: Mutex::new(ConnectionReadiness {
                    ready: false,
                    flush: PendingFlushPhase::Idle,
                }),
                report_dispatch_tx,
                _read_guard: read_guard,
                _report_dispatch_guard: report_dispatch_guard,
                _status_guard: status_guard,
                _intended_guard: intended_guard,
            }
        });

        let client = Self {
            inner,
            #[cfg(not(target_arch = "wasm32"))]
            handler_connector: None,
        };
        update_connection_readiness(&client.inner);

        if options.app_ping {
            Self::spawn_ping_loop(Arc::downgrade(&client.inner));
        }

        if client.inner.peer_failover_enabled {
            client.setup_peer_failover();
        }

        client
    }

    fn setup_peer_failover(&self) {
        let this = self.clone();
        let status_guard = self
            .inner
            .socket
            .actual_connection_state()
            .subscribe(move |signal| {
                if let hyphae::Signal::Value(status) = signal
                    && matches!(&**status, ConnectionStatus::Disconnected)
                {
                    this.try_failover();
                }
            });
        *self
            .inner
            .peer_failover_status_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(status_guard);

        let discovery = self.watch_query(GetPeerServers {});
        let this = self.clone();
        let discovery_guard = discovery.subscribe(move |signal| {
            if let hyphae::Signal::Value(servers) = signal {
                this.update_known_servers_from_peers(servers.as_ref());
            }
        });
        *self
            .inner
            .peer_discovery_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(discovery_guard);
    }

    fn update_known_servers_from_peers(&self, peers: &[Arc<Server>]) {
        let current = self
            .inner
            .current_address
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let use_wss = current.as_ref().is_some_and(|a| a.starts_with("wss://"));

        let mut next = Vec::new();
        if let Some(current) = current {
            next.push(current);
        }

        for server in peers {
            let addr = if use_wss {
                format!("wss://{}:{}/myko", server.address, server.port)
            } else {
                format!("ws://{}:{}/myko", server.address, server.port)
            };
            if !next.iter().any(|x| x == &addr) {
                next.push(addr);
            }
        }

        *self
            .inner
            .known_servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    }

    fn try_failover(&self) {
        if !self.inner.peer_failover_enabled {
            return;
        }

        let current = self
            .inner
            .current_address
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let servers = self
            .inner
            .known_servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if servers.is_empty() {
            return;
        }

        let start_idx = current
            .as_ref()
            .and_then(|c| servers.iter().position(|s| s == c))
            .unwrap_or(0);

        for candidate in servers
            .iter()
            .cycle()
            .skip(start_idx.saturating_add(1))
            .take(servers.len())
            .cloned()
        {
            if current.as_ref() == Some(&candidate) {
                continue;
            }
            info!("MykoClient failover attempting {}", candidate);
            self.set_address(Some(candidate));
            return;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_ping_loop(inner: std::sync::Weak<MykoClientInner>) {
        std::thread::spawn(move || {
            loop {
                let Some(inner) = inner.upgrade() else {
                    break;
                };

                if matches!(
                    inner.socket.actual_connection_state().get(),
                    ConnectionStatus::Connected(_)
                ) {
                    let msg = MykoMessage::Ping(PingData {
                        id: uuid::Uuid::new_v4().to_string(),
                        timestamp: chrono::Utc::now().timestamp_millis(),
                    });
                    if let Some(frame) = encode_protocol(&inner.protocol, &msg) {
                        let _ = inner.socket.send(frame);
                    }
                }

                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
    }

    #[cfg(target_arch = "wasm32")]
    fn spawn_ping_loop(inner: std::sync::Weak<MykoClientInner>) {
        wasm_bindgen_futures::spawn_local(async move {
            loop {
                let Some(inner) = inner.upgrade() else {
                    break;
                };

                if matches!(
                    inner.socket.actual_connection_state().get(),
                    ConnectionStatus::Connected(_)
                ) {
                    let msg = MykoMessage::Ping(PingData {
                        id: uuid::Uuid::new_v4().to_string(),
                        timestamp: chrono::Utc::now().timestamp_millis(),
                    });
                    if let Some(frame) = encode_protocol(&inner.protocol, &msg) {
                        let _ = inner.socket.send(frame);
                    }
                }

                gloo_timers::future::TimeoutFuture::new(1_000).await;
            }
        });
    }

    /// Handle an incoming WebSocket frame by dispatching to registered handlers.
    fn handle_frame(inner: &MykoClientInner, frame: &WsFrame) {
        let Some(mut value) = Self::decode_message(frame) else {
            return;
        };

        // NOTE(ts): Retaining the raw message requires a deep Value clone. High-rate
        // clients that do not inspect `messages()` can disable it and let dispatch
        // move the data payload instead.
        if inner.capture_last_message.load(Ordering::Relaxed) {
            inner.last_message.set(Some(value.clone()));
        }

        // Fast-path: extract the event tag and take data from the raw Value to avoid
        // both a deep clone and deserializing QueryResponse/ViewResponse through
        // MykoMessage (which would round-trip Arc<dyn AnyItem> through serde).
        let event_tag = value
            .get("event")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();

        let mut data = || {
            value
                .get_mut("data")
                .map_or(serde_json::Value::Null, std::mem::take)
        };

        match event_tag.as_str() {
            "ws:m:query-response" | "ws:m:view-response" => {
                let data_val = data();
                let tx_str = data_val.get("tx").and_then(|v| v.as_str()).unwrap_or("");
                let tx: Arc<str> = Arc::from(tx_str);
                dispatch_query_response(&inner.query_handlers, &tx, data_val);
            }
            "ws:m:query-error" | "ws:m:view-error" => {
                Self::handle_subscription_error(inner, &data());
            }
            "ws:m:report-response" => {
                if let Ok(response) = serde_json::from_value::<crate::wire::ReportResponse>(data())
                {
                    let tx: Arc<str> = response.tx.clone().into();
                    queue_report_delivery(inner, tx, Ok(response.response));
                }
            }
            "ws:m:report-error" => {
                if let Ok(error) = serde_json::from_value::<crate::wire::ReportError>(data()) {
                    queue_report_delivery(inner, error.tx.into(), Err(error.message));
                }
            }
            "ws:m:command-response" => {
                if let Ok(response) = serde_json::from_value::<crate::wire::CommandResponse>(data())
                {
                    Self::resolve_command(inner, &response.tx, Ok(response.response));
                }
            }
            "ws:m:command-error" => {
                if let Ok(err) = serde_json::from_value::<crate::wire::CommandError>(data()) {
                    Self::resolve_command(inner, &err.tx, Err(err.message));
                }
            }
            "ws:m:command" => {
                if let Ok(wrapped) = serde_json::from_value::<crate::wire::WrappedCommand>(data()) {
                    let command_id: Arc<str> = wrapped.command_id.clone().into();
                    let tx = wrapped
                        .command
                        .get("tx")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if tx.is_empty() {
                        return;
                    }
                    let responder = CommandResponder {
                        socket: inner.socket.clone(),
                        protocol: inner.protocol.clone(),
                        tx,
                        command_id: command_id.clone(),
                    };
                    dispatch_command_request(
                        &inner.command_request_handlers,
                        &command_id,
                        wrapped.command,
                        responder,
                    );
                }
            }
            "ws:m:ping" => {
                if let Ok(ping) = serde_json::from_value::<PingData>(data()) {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let ping_ms = u64::try_from(now_ms.saturating_sub(ping.timestamp)).unwrap_or(0);
                    inner.ping_ms.set(Some(ping_ms));
                }
            }
            _ => {}
        }
    }

    fn handle_subscription_error(inner: &MykoClientInner, payload: &Value) {
        if let (Some(tx), Some(message)) = (
            payload.get("tx").and_then(Value::as_str),
            payload.get("message").and_then(Value::as_str),
        ) {
            dispatch_query_response(
                &inner.query_handlers,
                &Arc::from(tx),
                serde_json::json!({"tx": tx, "error": message}),
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Protocol and encoding
    // ─────────────────────────────────────────────────────────────────────────

    /// Set the wire protocol (JSON or CBOR). Default is JSON.
    pub fn set_protocol(&self, protocol: MykoProtocol) {
        self.inner.protocol.store(protocol.into(), Ordering::SeqCst);
    }

    /// Get the current wire protocol.
    #[must_use]
    pub fn protocol(&self) -> MykoProtocol {
        MykoProtocol::from(self.inner.protocol.load(Ordering::SeqCst))
    }

    /// Encode a message according to the current protocol.
    fn encode_message<T: Serialize>(&self, msg: &T) -> Result<WsFrame, String> {
        match self.protocol() {
            MykoProtocol::JSON => {
                let json = serde_json::to_string(msg).map_err(|e| e.to_string())?;
                Ok(WsFrame::Text(json))
            }
            MykoProtocol::CBOR => {
                let mut bytes = Vec::new();
                ciborium::ser::into_writer(msg, &mut bytes).map_err(|e| e.to_string())?;
                Ok(WsFrame::Binary(bytes))
            }
        }
    }

    /// Decode a WebSocket frame according to its type.
    /// Run the one-shot handler for `tx`, then report its resolution.
    fn resolve_command(inner: &MykoClientInner, tx: &str, result: Result<Value, String>) {
        // Release the lock BEFORE invoking the one-shot handler. The handler runs
        // app callbacks synchronously (cell.set → hyphae subscribers), which may
        // re-enter `send_command` and re-lock this same mutex → recursive-lock panic
        // (WASM abort). `tx` is a unique per-request id, so remove-then-call loses
        // no atomicity.
        let pending = inner
            .command_response_handlers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(tx);
        let Some((command_id, handler)) = pending else {
            return;
        };
        let outcome = command_id.as_ref().map(|_| {
            result
                .as_ref()
                .map(|_| ())
                .map_err(|message| Arc::<str>::from(message.as_str()))
        });
        handler(result);
        if let Some(outcome) = outcome {
            Self::emit_resolved(inner, tx, command_id, outcome);
        }
    }

    fn decode_message(frame: &WsFrame) -> Option<Value> {
        match frame {
            WsFrame::Text(content) => serde_json::from_str::<Value>(content).ok(),
            WsFrame::Binary(bytes) => match cbor_json::from_slice(bytes) {
                Ok(v) => Some(v),
                Err(e) => {
                    warn!("CBOR decode failed ({} bytes): {}", bytes.len(), e);
                    None
                }
            },
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Connection
    // ─────────────────────────────────────────────────────────────────────────

    /// Get a reactive cell of the connection status.
    #[must_use]
    pub fn connection_status(&self) -> Cell<ConnectionStatus, CellImmutable> {
        self.inner.socket.actual_connection_state()
    }

    /// Get the current connection status synchronously.
    #[must_use]
    pub fn connection_status_sync(&self) -> ConnectionStatus {
        self.inner.socket.actual_connection_state().get()
    }

    /// Get a reactive cell of live ping in milliseconds (None when unavailable).
    #[must_use]
    pub fn ping_ms(&self) -> &Cell<Option<u64>, CellMutable> {
        &self.inner.ping_ms
    }

    /// Get the latest raw incoming message.
    #[must_use]
    pub fn messages(&self) -> Cell<Option<Value>, CellImmutable> {
        self.inner.last_message.clone().lock()
    }

    /// Enable or disable retention of the latest raw incoming message.
    ///
    /// Retention is enabled by default for backwards compatibility. Disabling it
    /// avoids a deep [`serde_json::Value`] clone for every received frame and clears
    /// the previously retained message. Typed query, view, report, and command
    /// dispatch is unaffected.
    pub fn set_last_message_capture(&self, enabled: bool) {
        self.inner
            .capture_last_message
            .store(enabled, Ordering::Relaxed);
        if !enabled {
            self.inner.last_message.set(None);
        }
    }

    /// Whether the latest raw incoming message is retained.
    #[must_use]
    pub fn is_last_message_capture_enabled(&self) -> bool {
        self.inner.capture_last_message.load(Ordering::Relaxed)
    }

    /// Get the current ping synchronously.
    #[must_use]
    pub fn ping_ms_sync(&self) -> Option<u64> {
        self.inner.ping_ms.get()
    }

    /// Connect to an endpoint, using the scheme default port when none is supplied.
    pub fn set_address(&self, addr: Option<String>) {
        let Some(addr) = addr else {
            let current = self
                .inner
                .current_address
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if current.is_none() {
                debug!("set_address(None) ignored; already disconnected");
                return;
            }
            debug!("Setting address to None, disconnecting socket");
            self.inner.socket.set_addr(None);
            *self
                .inner
                .current_address
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return;
        };
        let parsed_addr = match normalize_myko_address(&addr) {
            Ok(address) => address,
            Err(error) => {
                warn!("Could not parse url: {error:?}");
                self.inner.socket.set_addr(None);
                return;
            }
        };
        let current = self
            .inner
            .current_address
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if current.as_ref() == Some(&parsed_addr) {
            debug!("set_address({parsed_addr}) ignored; address unchanged");
            return;
        }

        info!("MykoClient connecting to {}", parsed_addr);
        self.inner.socket.set_addr(Some(parsed_addr.clone()));
        *self
            .inner
            .current_address
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(parsed_addr.clone());
        if self.inner.peer_failover_enabled {
            let mut servers = self
                .inner
                .known_servers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pos) = servers.iter().position(|s| s == &parsed_addr) {
                servers.remove(pos);
            }
            servers.insert(0, parsed_addr);
        }
    }

    /// Replace the provider used before every connection attempt and reconnect.
    ///
    /// # Errors
    /// Returns an error when an injected transport does not support credentials.
    pub fn set_credential_provider(
        &self,
        provider: Option<Arc<dyn myko_auth::CredentialProvider>>,
    ) -> Result<(), String> {
        self.inner.socket.set_credential_provider(provider)
    }

    /// Set a bearer token whose renewal is managed by the application.
    ///
    /// # Errors
    /// Returns an error when an injected transport does not support credentials.
    pub fn set_bearer_token(&self, token: String) -> Result<(), String> {
        self.set_credential_provider(Some(Arc::new(autosocket::StaticCredentialProvider::new(
            token,
        ))))
    }

    /// Disconnect the client and stop any reconnection attempts.
    pub fn disconnect(&self) {
        debug!("Disconnecting MykoClient");
        self.inner.socket.close();
    }

    /// Close the client and stop any reconnection attempts.
    pub fn close(&self) {
        debug!("Closing MykoClient");
        self.inner.socket.close();
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Send helpers
    // ─────────────────────────────────────────────────────────────────────────

    /// Send a frame, or queue it if disconnected.
    fn send_or_queue(&self, frame: WsFrame) -> Result<(), String> {
        let admission = admit_send(&self.inner.pending_sends, frame, || {
            connection_matches_intent(&self.inner)
        })?;
        match admission {
            SendAdmission::Send(frame) => self.inner.socket.send(frame),
            SendAdmission::Queued(len) => {
                if connection_matches_intent(&self.inner) {
                    flush_pending_sends(&self.inner);
                } else if len == 1 {
                    warn!(
                        "MykoClient queued frame while disconnected; pending_sends={}",
                        len
                    );
                }
                Ok(())
            }
        }
    }

    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn send_event(&self, event: MEvent) -> Result<(), String> {
        let myko_msg = MykoMessage::Event(event);
        let frame = self.encode_message(&myko_msg)?;
        self.send_or_queue(frame)
    }

    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn send_event_batch(&self, events: Vec<MEvent>) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let myko_msg = MykoMessage::EventBatch(events);
        let frame = self.encode_message(&myko_msg)?;
        self.send_or_queue(frame)
    }

    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn send_query(&self, query: WrappedQuery) -> Result<(), String> {
        let myko_msg = MykoMessage::Query(query);
        let frame = self.encode_message(&myko_msg)?;
        self.send_or_queue(frame)
    }

    /// Send a raw wrapped command (for federation forwarding)
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn send_command_raw(&self, command: crate::command::WrappedCommand) -> Result<(), String> {
        let myko_msg = MykoMessage::Command(command);
        let frame = self.encode_message(&myko_msg)?;
        self.send_or_queue(frame)
    }

    /// Send a raw wrapped report (for federation forwarding)
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn send_report_raw(&self, report: crate::report::WrappedReport) -> Result<(), String> {
        let myko_msg = MykoMessage::Report(report);
        let frame = self.encode_message(&myko_msg)?;
        self.send_or_queue(frame)
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Watch Query — Cell-based
    // ─────────────────────────────────────────────────────────────────────────

    /// Watch a query and receive updates as a reactive Cell.
    ///
    /// Returns a Cell containing the current list of matching items.
    /// The Cell updates whenever the server pushes query diffs.
    /// On reconnect, the query is automatically re-subscribed.
    /// Identical query parameters share one decoded state and wire subscription.
    pub fn watch_query<Q>(
        &self,
        query: impl Into<QueryRequest<Q>>,
    ) -> Cell<Vec<Arc<Q::Item>>, CellImmutable>
    where
        Q: QueryParams + Clone,
        Q::Item: Eventable + WithId + DeserializeOwned + Clone + std::fmt::Debug + 'static,
    {
        self.watch_query_state(query).into_items()
    }

    /// Watch a query together with authoritative initial-response readiness.
    ///
    /// Unlike observing the locally seeded empty list, `ready` distinguishes a
    /// pending subscription from a successful empty server response and resets
    /// when a reconnect starts a new response-sequence epoch.
    #[allow(clippy::too_many_lines)]
    pub fn watch_query_state<Q>(&self, query: impl Into<QueryRequest<Q>>) -> QueryWatch<Q::Item>
    where
        Q: QueryParams + Clone,
        Q::Item: Eventable + WithId + DeserializeOwned + Clone + std::fmt::Debug + 'static,
    {
        let supplied: QueryRequest<Q> = query.into();
        let query_id = supplied.query.query_id();
        let query_item_type = Q::query_item_type_static();
        let cache_key = format!(
            "query-list:{query_id}:{query_item_type}:{}:{:016x}",
            std::any::type_name::<Q>(),
            supplied.query.cache_key_hash()
        );
        let _cache_gate = self
            .inner
            .list_watch_cache_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(shared) = self.cached_list_watch(&cache_key) {
            debug!("watch_query_state: cache hit for {cache_key}");
            return shared;
        }
        self.inner.list_watch_cache.remove(&cache_key);

        let query = QueryRequest::with_tx(supplied.query, next_subscription_tx());
        let tx: Arc<str> = query.tx.clone();

        let cell = Cell::new(vec![]).with_name(query_id.as_ref());
        let cell_weak = cell.downgrade();
        let ready =
            Cell::<bool, CellMutable>::new(false).with_name(format!("query_ready:{query_id}"));
        let ready_weak = ready.downgrade();
        let ready_read = ready.clone().lock();
        let trace = Cell::<Option<QueryTrace>, CellMutable>::new(None)
            .with_name(format!("query_trace:{query_id}"))
            .no_coalesce();
        let trace_read = trace.clone().lock();
        let epoch = Arc::new(AtomicU64::new(0));
        let trace_emitter = QueryTraceEmitter {
            trace: trace.downgrade(),
            query_id: query_id.clone(),
            tx: tx.clone(),
            epoch: epoch.clone(),
            seen_phases: Arc::new(Mutex::new(QueryTraceSeenPhases::default())),
            started_at_ms: chrono::Utc::now().timestamp_millis(),
        };

        let Ok(query_value) = serde_json::to_value(&query) else {
            error!("Could not serialize query request for {query_id}");
            return QueryWatch {
                items: cell.lock(),
                ready: ready_read,
                error: self.subscription_error(&tx),
                trace: Some(trace_read),
            };
        };

        let wrapped = WrappedQuery {
            service_id: Q::SERVICE_ID.map(Into::into),
            query: query_value,
            query_id: query_id.clone(),
            query_item_type,
            window: None,
        };

        // State for accumulating query diffs
        let state: QueryState<Q::Item> = Arc::default();
        let sequences = Arc::new(map_response::MapSequence::new());
        let sequences_for_handler = Arc::clone(&sequences);

        let tx_for_handler = tx.clone();
        let query_id_for_handler = query_id.clone();
        let trace_for_handler = trace_emitter.clone();

        // Register handler for query responses matching this tx
        let handler: QueryHandler = Arc::new(move |response_value: Value| {
            let response_epoch = trace_for_handler.epoch.load(Ordering::Relaxed);
            let Some(cell_writer) = cell_weak.upgrade() else {
                warn!(
                    "watch_query: weak cell dead for query={} tx={}",
                    query_id_for_handler, tx_for_handler
                );
                return;
            };

            let response =
                match serde_json::from_value::<crate::wire::ClientQueryResponse>(response_value) {
                    Ok(response) => response,
                    Err(error) => {
                        error!(
                            "Rejected query '{query_id_for_handler}' malformed response: {error}"
                        );
                        trace_for_handler.emit_once(
                            response_epoch,
                            QueryTracePhase::EnvelopeRejected,
                            None,
                            None,
                            Some(QueryTraceErrorKind::Envelope),
                        );
                        return;
                    }
                };

            if response.tx != tx_for_handler {
                return;
            }

            if response.sequence == 0 {
                trace_for_handler.emit_once(
                    response_epoch,
                    QueryTracePhase::ResponseReceived,
                    Some(0),
                    None,
                    None,
                );
                // The direct trace callback may synchronously reconnect or cancel this
                // watch. Never apply a response from the superseded attempt.
                if trace_for_handler.epoch.load(Ordering::Relaxed) != response_epoch {
                    return;
                }
            }

            let upserts = match map_response::decode_map_upserts::<Q::Item, _>(
                response.upserts,
                WithId::id,
            ) {
                Ok(upserts) => upserts,
                Err(error) => {
                    error!(
                        "Rejected query '{}' response: invalid {} upsert: {}",
                        query_id_for_handler,
                        std::any::type_name::<Q::Item>(),
                        error
                    );
                    trace_for_handler.emit_once(
                        response_epoch,
                        QueryTracePhase::ItemRejected,
                        Some(response.sequence),
                        None,
                        Some(QueryTraceErrorKind::Item),
                    );
                    return;
                }
            };
            if !sequences_for_handler.accept(response.sequence) {
                error!(
                    "Rejected query '{}' out-of-order sequence {}",
                    query_id_for_handler, response.sequence
                );
                trace_for_handler.emit_once(
                    response_epoch,
                    QueryTracePhase::SequenceRejected,
                    Some(response.sequence),
                    None,
                    Some(QueryTraceErrorKind::Sequence),
                );
                return;
            }

            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let is_initial_response = response.sequence == 0;
            if is_initial_response {
                trace!("Sequence reset: Clearing {} state", query_id_for_handler);
                state.clear();
            }

            for del in response.deletes {
                state.remove(&del);
            }
            for (id, item) in upserts {
                state.insert(id, item);
            }

            let row_count = state.len();
            cell_writer.set(state.values().cloned().collect());
            drop(state);
            if is_initial_response && let Some(ready_writer) = ready_weak.upgrade() {
                ready_writer.set(true);
                trace_for_handler.emit_once(
                    response_epoch,
                    QueryTracePhase::SnapshotInstalled,
                    Some(0),
                    Some(row_count),
                    None,
                );
            }
        });
        if !self.try_register_query_handler(tx.clone(), handler) {
            error!("Refusing duplicate query transaction {tx}");
            return QueryWatch {
                items: cell.lock(),
                ready: ready_read,
                error: self.subscription_error(&tx),
                trace: Some(trace_read),
            };
        }

        // Build the frame to send (and re-send on reconnect)
        let msg = MykoMessage::Query(wrapped);
        let Ok(frame) = self.encode_message(&msg) else {
            error!("Could not encode query request for {query_id}");
            self.inner.query_handlers.remove(&tx);
            self.inner.subscription_errors.remove(&tx);
            return QueryWatch {
                items: cell.lock(),
                ready: ready_read,
                error: self.subscription_error(&tx),
                trace: Some(trace_read),
            };
        };

        // Subscribe to connection status to re-send on reconnect
        let socket = self.inner.socket.clone();
        let ready_for_status = ready.downgrade();
        let sequences_for_status = sequences;
        let epoch_for_status = epoch;
        let trace_for_status = trace_emitter;
        let status_cell = self.connection_status();
        let send_query_id = query_id;
        let frame_to_send = frame;
        let status_guard = status_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(status) = signal {
                // A status delivery starts a distinct transport attempt even when it
                // is a disconnect. This runs before either ready or trace callbacks.
                let epoch = epoch_for_status
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                trace_for_status.reset_seen_phases(epoch);
                sequences_for_status.reset_epoch();
                if let Some(ready_writer) = ready_for_status.upgrade() {
                    ready_writer.set(false);
                }
                if let ConnectionStatus::Connected(_) = &**status {
                    match socket.send(frame_to_send.clone()) {
                        Ok(()) => {
                            debug!("Watching query {send_query_id}");
                            trace_for_status.emit_once(
                                epoch,
                                QueryTracePhase::SendAccepted,
                                None,
                                None,
                                None,
                            );
                        }
                        Err(e) => {
                            error!("Could not send query: {e:?}");
                            trace_for_status.emit_once(
                                epoch,
                                QueryTracePhase::SendFailed,
                                None,
                                None,
                                Some(QueryTraceErrorKind::Send),
                            );
                        }
                    }
                } else {
                    debug!("Query {send_query_id} disconnected");
                }
            }
        });

        cell.own(status_guard);
        cell.own(query_cancel_guard(tx.clone(), self.inner.clone()));
        cell.own(retain_cell_guard(ready_read.clone()));
        cell.own(retain_cell_guard(trace_read.clone()));
        cell.own(list_watch_cache_guard(
            cache_key.clone(),
            tx.clone(),
            self.inner.clone(),
        ));

        let watch = QueryWatch {
            items: cell.lock(),
            ready: ready_read,
            error: self.subscription_error(&tx),
            trace: Some(trace_read),
        };
        self.cache_list_watch(cache_key, tx, &watch);
        watch
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Watch Report — Cell-based
    // ─────────────────────────────────────────────────────────────────────────

    /// Watch a report and receive updates as a reactive Cell.
    ///
    /// Returns a Cell containing the latest report value (None until first response).
    /// On reconnect, the report is automatically re-subscribed.
    pub fn watch_report<R, O>(
        &self,
        report: impl Into<ReportRequest<R>>,
    ) -> Cell<Option<O>, CellImmutable>
    where
        R: ReportParams + ReportIdStatic + Clone,
        O: DeserializeOwned + Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
    {
        let report: ReportRequest<R> = report.into();
        let report_id: Arc<str> = R::report_id_static().into();

        let cache_key = format!(
            "{}:{report_id}:{:016x}",
            std::any::type_name::<R>(),
            report.report.cache_key_hash()
        );

        // Cache hit: if the cell is still alive (has subscribers), reuse it.
        if let Some(existing) = self.inner.report_cache.get(&cache_key) {
            if let Some(entry) = existing
                .value()
                .as_any()
                .downcast_ref::<ClientReportCacheEntry<Option<O>>>()
                && let Some(shared) = entry.get()
            {
                debug!("watch_report: cache hit for {cache_key}");
                return shared;
            }
            drop(existing);
            self.inner.report_cache.remove(&cache_key);
        }

        let tx: Arc<str> = report.tx.clone();
        let cell = Cell::new(None).with_name(report_id.as_ref());
        let cell_weak = cell.downgrade();

        let Ok(report_value) = serde_json::to_value(&report) else {
            error!("Could not serialize report request for {report_id}");
            return cell.lock();
        };
        let wrapped = WrappedReport {
            service_id: R::SERVICE_ID.map(Into::into),
            report: report_value,
            report_id: report_id.to_string(),
        };

        let msg = MykoMessage::Report(wrapped);
        let Ok(frame) = self.encode_message(&msg) else {
            error!("Could not encode report request for {report_id}");
            return cell.lock();
        };

        // Register handler for report responses matching this tx
        let report_id_for_handler = report_id.clone();
        let tx_for_handler = tx.clone();
        self.inner.report_handlers.insert(
            tx.clone(),
            Arc::new(move |response: Value| {
                let Some(cell_writer) = cell_weak.upgrade() else {
                    warn!(
                        "watch_report: weak cell dead for report={} tx={}",
                        report_id_for_handler, tx_for_handler
                    );
                    return;
                };
                match serde_json::from_value::<O>(response) {
                    Ok(data) => cell_writer.set(Some(data)),
                    Err(e) => error!("Could not parse report value: {e:?}"),
                }
            }),
        );

        // Subscribe to connection status to re-send on reconnect
        let socket = self.inner.socket.clone();
        let status_cell = self.connection_status();
        let send_report_id = report_id;
        let frame_to_send = frame;
        let status_guard = status_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(status) = signal
                && let ConnectionStatus::Connected(_) = &**status
            {
                match socket.send(frame_to_send.clone()) {
                    Ok(()) => debug!("Watching report {send_report_id}"),
                    Err(e) => error!("Could not send report: {e:?}"),
                }
            }
        });

        cell.own(status_guard);
        cell.own(report_cancel_guard(tx, self.inner.clone()));

        let locked = cell.lock();

        // Store weak ref in cache — dies when all subscribers drop.
        self.inner
            .report_cache
            .insert(cache_key, Box::new(ClientReportCacheEntry::new(&locked)));

        locked
    }

    /// Watch report values and errors, clearing prior data on every connection transition.
    /// Each connection uses a new transaction ID so late responses cannot cross sessions.
    pub fn watch_report_result<R, O>(
        &self,
        report: impl Into<ReportRequest<R>>,
    ) -> Cell<Option<Result<O, String>>, CellImmutable>
    where
        R: ReportParams + ReportIdStatic + Clone,
        O: DeserializeOwned + Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
    {
        let report = report.into().report;
        let epoch = Cell::new(Arc::<str>::from(uuid::Uuid::new_v4().to_string()));
        let responses = Cell::new(None::<(Arc<str>, Result<O, String>)>);
        let output = epoch
            .clone()
            .join(responses.clone())
            .map(flat!(|current, response| {
                response
                    .as_ref()
                    .and_then(|(received, result)| (current == received).then(|| result.clone()))
            }))
            .materialize();
        let response_writer = responses.downgrade();
        let active = Arc::new(Mutex::new(None::<SubscriptionGuard>));
        let status_active = active.clone();
        let inner = Arc::downgrade(&self.inner);
        let status_guard = self.connection_status().subscribe(move |signal| {
            let hyphae::Signal::Value(status) = signal else {
                return;
            };
            let tx: Arc<str> = uuid::Uuid::new_v4().to_string().into();
            epoch.set(tx.clone());
            let previous = status_active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(previous);
            let ConnectionStatus::Connected(_) = &**status else {
                return;
            };
            let Some(inner) = inner.upgrade() else { return };
            let writer = response_writer.clone();
            let response_tx = tx.clone();
            let response_epoch = epoch.clone();
            inner.report_result_handlers.insert(
                tx.clone(),
                Arc::new(move |result| {
                    if response_epoch.get() != response_tx {
                        return;
                    }
                    if let Some(writer) = writer.upgrade() {
                        let parsed = result.and_then(|value| {
                            serde_json::from_value(value).map_err(|error| error.to_string())
                        });
                        writer.set(Some((response_tx.clone(), parsed)));
                    }
                }),
            );
            let cancellation = report_cancel_guard(tx.clone(), inner.clone());
            *status_active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancellation);
            let message = serde_json::to_value(ReportRequest::with_tx(report.clone(), tx.clone()))
                .map(|report| {
                    MykoMessage::Report(WrappedReport {
                        report,
                        report_id: R::report_id_static().into(),
                        service_id: R::SERVICE_ID.map(Into::into),
                    })
                })
                .map_err(|error| error.to_string())
                .and_then(|message| {
                    encode_protocol(&inner.protocol, &message)
                        .ok_or_else(|| "Could not encode report request".into())
                })
                .and_then(|frame| inner.socket.send(frame));
            if let Err(error) = message {
                dispatch_report_result(&inner, &tx, Err(error));
            }
        });
        output.own(status_guard);
        output.own(SubscriptionGuard::from_callback(move || {
            let previous = active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(previous);
        }));
        output
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Watch View — Cell-based
    // ─────────────────────────────────────────────────────────────────────────

    /// Watch a view and receive updates as a reactive Cell.
    ///
    /// Returns a Cell containing the current list of items in the view.
    /// The Cell updates whenever the server pushes view diffs.
    /// On reconnect, the view is automatically re-subscribed.
    /// Identical view parameters share one decoded state and wire subscription.
    pub fn watch_view<V>(
        &self,
        view: impl Into<ViewRequest<V>>,
    ) -> Cell<Vec<V::Item>, CellImmutable>
    where
        V: ViewParams + Clone,
        V::Item: Eventable + WithId + DeserializeOwned + Clone + std::fmt::Debug + 'static,
    {
        self.watch_view_state(view).into_items()
    }

    /// Watch a view together with authoritative initial-response readiness.
    #[allow(clippy::too_many_lines)]
    pub fn watch_view_state<V>(&self, view: impl Into<ViewRequest<V>>) -> ViewWatch<V::Item>
    where
        V: ViewParams + Clone,
        V::Item: Eventable + WithId + DeserializeOwned + Clone + std::fmt::Debug + 'static,
    {
        let supplied: ViewRequest<V> = view.into();
        let view_id = supplied.view.view_id();
        let cache_key = format!(
            "view-list:{view_id}:{}:{:016x}:{:?}",
            std::any::type_name::<V>(),
            supplied.view.cache_key_hash(),
            supplied.sample_rate
        );
        let _cache_gate = self
            .inner
            .list_watch_cache_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(shared) = self.cached_list_watch(&cache_key) {
            debug!("watch_view_state: cache hit for {cache_key}");
            return shared;
        }
        self.inner.list_watch_cache.remove(&cache_key);

        let view = ViewRequest::with_tx(supplied.view, next_subscription_tx());
        let tx: Arc<str> = view.tx.clone();
        let cell = Cell::new(vec![]).with_name(view_id.as_ref());
        let cell_weak = cell.downgrade();
        let ready =
            Cell::<bool, CellMutable>::new(false).with_name(format!("view_ready:{view_id}"));
        let ready_weak = ready.downgrade();
        let ready_read = ready.clone().lock();

        let Ok(mut wrapped) = wrap_view(tx.clone(), &view.view) else {
            error!("Could not serialize view request for {view_id}");
            return ViewWatch {
                items: cell.lock(),
                ready: ready_read,
                error: self.subscription_error(&tx),
                trace: None,
            };
        };

        wrapped.sample_rate = supplied.sample_rate;
        let msg = MykoMessage::View(wrapped);
        let Ok(frame) = self.encode_message(&msg) else {
            error!("Could not encode view request for {view_id}");
            return ViewWatch {
                items: cell.lock(),
                ready: ready_read,
                error: self.subscription_error(&tx),
                trace: None,
            };
        };

        let state: Arc<Mutex<HashMap<Arc<str>, V::Item>>> = Arc::default();
        let sequences = Arc::new(map_response::MapSequence::new());
        let sequences_for_handler = Arc::clone(&sequences);
        let tx_for_handler = tx.clone();
        let view_id_for_handler = view_id.clone();

        let handler: QueryHandler = Arc::new(move |response_value: Value| {
            let Some(cell_writer) = cell_weak.upgrade() else {
                return;
            };

            let response =
                match serde_json::from_value::<crate::wire::ClientQueryResponse>(response_value) {
                    Ok(response) => response,
                    Err(error) => {
                        error!("Rejected view '{view_id_for_handler}' malformed response: {error}");
                        return;
                    }
                };

            if response.tx != tx_for_handler {
                return;
            }

            let upserts = response
                .upserts
                .into_iter()
                .map(|wrapped| {
                    let item = serde_json::from_value::<V::Item>(wrapped.item)?;
                    Ok((item.id(), item))
                })
                .collect::<Result<Vec<_>, serde_json::Error>>();
            let upserts = match upserts {
                Ok(upserts) => upserts,
                Err(error) => {
                    error!(
                        "Rejected view '{}' response: invalid {} upsert: {}",
                        view_id_for_handler,
                        std::any::type_name::<V::Item>(),
                        error
                    );
                    return;
                }
            };
            if !sequences_for_handler.accept(response.sequence) {
                error!(
                    "Rejected view '{}' out-of-order sequence {}",
                    view_id_for_handler, response.sequence
                );
                return;
            }

            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let is_initial_response = response.sequence == 0;
            if is_initial_response {
                trace!("Sequence reset: Clearing {} state", view_id_for_handler);
                state.clear();
            }

            for del in response.deletes {
                state.remove(&del);
            }
            for (id, item) in upserts {
                state.insert(id, item);
            }

            cell_writer.set(state.values().cloned().collect());
            drop(state);
            if is_initial_response && let Some(ready_writer) = ready_weak.upgrade() {
                ready_writer.set(true);
            }
        });
        if !self.try_register_query_handler(tx.clone(), handler) {
            error!("Refusing duplicate view transaction {tx}");
            return ViewWatch {
                items: cell.lock(),
                ready: ready_read,
                error: self.subscription_error(&tx),
                trace: None,
            };
        }

        let socket = self.inner.socket.clone();
        let ready_for_status = ready.downgrade();
        let sequences_for_status = sequences;
        let status_cell = self.connection_status();
        let send_view_id = view_id;
        let frame_to_send = frame;
        let status_guard = status_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(status) = signal {
                sequences_for_status.reset_epoch();
                if let Some(ready_writer) = ready_for_status.upgrade() {
                    ready_writer.set(false);
                }
                if let ConnectionStatus::Connected(_) = &**status {
                    match socket.send(frame_to_send.clone()) {
                        Ok(()) => debug!("Watching view {send_view_id}"),
                        Err(e) => error!("Could not send view: {e:?}"),
                    }
                } else {
                    debug!("View {send_view_id} disconnected");
                }
            }
        });

        cell.own(status_guard);
        cell.own(view_cancel_guard(tx.clone(), self.inner.clone()));
        cell.own(retain_cell_guard(ready_read.clone()));
        cell.own(list_watch_cache_guard(
            cache_key.clone(),
            tx.clone(),
            self.inner.clone(),
        ));

        let watch = ViewWatch {
            items: cell.lock(),
            ready: ready_read,
            error: self.subscription_error(&tx),
            trace: None,
        };
        self.cache_list_watch(cache_key, tx, &watch);
        watch
    }

    /// Watch a report and receive updates as a reactive Cell with an initial value.
    ///
    /// Like `watch_report`, but starts with a concrete initial value instead of None.
    pub fn watch_report_cell<R, O>(
        &self,
        report: impl Into<ReportRequest<R>>,
        initial: O,
    ) -> Cell<O, CellImmutable>
    where
        R: ReportParams + ReportIdStatic + Clone,
        O: DeserializeOwned + Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
    {
        let cell = self.watch_report::<R, O>(report);
        // Map Option<O> -> O using the initial value as default
        cell.map(move |opt| opt.as_ref().map_or_else(|| initial.clone(), Clone::clone))
            .materialize()
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Send Command — Cell-based
    // ─────────────────────────────────────────────────────────────────────────

    /// Send a command and get the result as a Cell.
    ///
    /// Returns a Cell<Option<Result<R, String>>> that starts as None
    /// and becomes Some when the server responds.
    pub fn send_command<C, R>(&self, command: &C) -> Cell<Option<Result<R, String>>, CellImmutable>
    where
        C: Serialize + Clone + CommandId,
        R: DeserializeOwned + Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
    {
        let request = CommandRequest::new(command.clone());
        let tx = request.tx.to_string();
        let observed_id = self
            .inner
            .command_observers
            .is_observed()
            .then(|| command.command_id());

        let frame = match wrap_command_request(&request)
            .map_err(|e| e.to_string())
            .and_then(|wrapped| self.encode_message(&MykoMessage::Command(wrapped)))
        {
            Ok(f) => f,
            Err(e) => {
                if let Some(command_id) = observed_id {
                    self.emit_local_failure(&tx, command_id, &e);
                }
                let cell = Cell::new(Some(Err(e)));
                return cell.lock();
            }
        };

        let cell = Cell::new(None).with_name(format!("cmd:{}", command.command_id()).as_str());
        let cell_writer = cell.clone();

        // Register one-shot handler
        {
            let mut handlers = self
                .inner
                .command_response_handlers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            handlers.insert(
                tx.clone(),
                (
                    observed_id.clone(),
                    Box::new(move |result: Result<Value, String>| {
                        let mapped = result.and_then(|value| {
                            serde_json::from_value::<R>(value).map_err(|e| e.to_string())
                        });
                        cell_writer.set(Some(mapped));
                    }),
                ),
            );
        }

        if let Some(command_id) = observed_id.clone() {
            self.emit_sent(&tx, command_id);
        }
        if let Err(error) = self.send_or_queue(frame) {
            self.fail_rejected_command(&tx, observed_id, &error);
            cell.set(Some(Err(error)));
        }

        cell.lock()
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Handle Command — callback-based
    // ─────────────────────────────────────────────────────────────────────────

    /// Observe every command this client sends, from any call site.
    ///
    /// The observer sees [`CommandLifecycle::Sent`] once the response handler is
    /// registered and [`CommandLifecycle::Resolved`] after the per-command result
    /// has been delivered. Commands sent before the observer was registered are
    /// not reported. Observers run synchronously on the sending or WS read thread,
    /// outside client locks, so they may send commands themselves; keep them cheap.
    ///
    /// Returns a `CallbackGuard` — drop it to unregister the observer. With no
    /// observers registered, sending a command costs one atomic load extra.
    pub fn on_command_lifecycle<F>(&self, observer: F) -> CallbackGuard
    where
        F: Fn(&CommandLifecycle) + Send + Sync + 'static,
    {
        let id = self.inner.command_observers.add(Arc::new(observer));
        let inner = self.inner.clone();
        CallbackGuard::new(move || inner.command_observers.remove(id))
    }

    fn emit_sent(&self, tx: &str, command_id: Arc<str>) {
        self.inner.command_observers.emit(&CommandLifecycle::Sent {
            tx: tx.into(),
            command_id,
        });
    }

    // The send queue refused the frame, so no response will ever retire the handler.
    fn fail_rejected_command(&self, tx: &str, command_id: Option<Arc<str>>, message: &str) {
        self.inner
            .command_response_handlers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(tx);
        Self::emit_resolved(&self.inner, tx, command_id, Err(message.into()));
    }

    fn emit_local_failure(&self, tx: &str, command_id: Arc<str>, message: &str) {
        self.emit_sent(tx, command_id.clone());
        Self::emit_resolved(&self.inner, tx, Some(command_id), Err(message.into()));
    }

    fn emit_resolved(
        inner: &MykoClientInner,
        tx: &str,
        command_id: Option<Arc<str>>,
        result: Result<(), Arc<str>>,
    ) {
        if let Some(command_id) = command_id {
            inner.command_observers.emit(&CommandLifecycle::Resolved {
                tx: tx.into(),
                command_id,
                result,
            });
        }
    }

    /// Register a handler for incoming commands of a specific type.
    ///
    /// The handler receives the deserialized command and a `CommandResponder`
    /// that can be used to send back a response.
    ///
    /// Returns a `CallbackGuard` — drop it to unregister the handler.
    pub fn on_command<C, F>(&self, handler: F) -> CallbackGuard
    where
        C: DeserializeOwned
            + Clone
            + Send
            + crate::command::CommandId
            + crate::command::CommandIdStatic
            + 'static,
        F: Fn(C, CommandResponder) + Send + Sync + 'static,
    {
        let command_id: Arc<str> = C::COMMAND_ID.into();

        self.inner.command_request_handlers.insert(
            command_id.clone(),
            Arc::new(move |value: Value, responder: CommandResponder| {
                if let Ok(cmd) = serde_json::from_value::<C>(value) {
                    handler(cmd, responder);
                }
            }),
        );

        let inner = self.inner.clone();
        let id = command_id;
        CallbackGuard::new(move || {
            inner.command_request_handlers.remove(&id);
        })
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Dynamic Cell APIs
    // =========================================================================

    /// Dynamic/raw query watch for runtimes that only know wrapped query data.
    #[must_use]
    pub fn watch_query_raw(&self, query: WrappedQuery) -> Cell<Vec<Value>, CellImmutable> {
        self.watch_query_raw_state(query).into_items()
    }

    /// Dynamic subscription data, readiness, and a separate reactive error.
    #[must_use]
    pub fn watch_query_raw_state(&self, mut query: WrappedQuery) -> ListWatch<Value> {
        let tx = next_subscription_tx();
        let Some(request) = query.query.as_object_mut() else {
            error!("Could not assign transaction ID to raw query request");
            return ListWatch {
                items: Cell::new(Vec::<Value>::new()).lock(),
                ready: Cell::new(false).lock(),
                error: Cell::new(Some("request must be an object".into())).lock(),
                trace: None,
            };
        };
        request.insert("tx".to_owned(), Value::String(tx.to_string()));

        let state: Arc<Mutex<HashMap<Arc<str>, Value>>> = Arc::default();
        let cell = Cell::new(Vec::<Value>::new()).with_name(query.query_id.as_ref());
        let cell_weak = cell.downgrade();
        let ready = Cell::new(false);
        let ready_weak = ready.downgrade();
        let state_clone = state;
        let tx_clone = tx.clone();

        let msg = MykoMessage::Query(query);
        let Ok(frame) = self.encode_message(&msg) else {
            error!("Could not encode raw query request");
            return ListWatch {
                items: cell.lock(),
                ready: ready.lock(),
                error: Cell::new(Some("could not encode request".into())).lock(),
                trace: None,
            };
        };

        self.try_register_query_handler(
            tx.clone(),
            Arc::new(move |response_value: Value| {
                let Some(cell_writer) = cell_weak.upgrade() else {
                    return;
                };

                let Ok(response) =
                    serde_json::from_value::<crate::wire::ClientQueryResponse>(response_value)
                else {
                    return;
                };

                if response.tx != tx_clone {
                    return;
                }

                let items = {
                    let mut state = state_clone
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if response.sequence == 0 {
                        state.clear();
                    }
                    for wrapped_item in response.upserts {
                        if let Some(id) = wrapped_item.item.get("id").and_then(|v| v.as_str()) {
                            state.insert(id.into(), wrapped_item.item);
                        }
                    }
                    for id in response.deletes {
                        state.remove(&id);
                    }
                    state.values().cloned().collect::<Vec<Value>>()
                };
                cell_writer.set(items);
                if response.sequence == 0
                    && let Some(ready) = ready_weak.upgrade()
                {
                    ready.set(true);
                }
            }),
        );

        let socket = self.inner.socket.clone();
        let status_cell = self.connection_status();
        let frame_to_send = frame;
        let ready_for_status = ready.downgrade();
        let status_guard = status_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(status) = signal {
                if let Some(ready) = ready_for_status.upgrade() {
                    ready.set(false);
                }
                if let ConnectionStatus::Connected(_) = &**status {
                    let _ = socket.send(frame_to_send.clone());
                }
            }
        });

        cell.own(status_guard);
        cell.own(query_cancel_guard(tx.clone(), self.inner.clone()));
        cell.own(retain_cell_guard(ready.clone().lock()));

        ListWatch {
            items: cell.lock(),
            ready: ready.lock(),
            error: self.subscription_error(&tx),
            trace: None,
        }
    }

    /// Dynamic/raw view watch for runtimes that only know wrapped view data.
    ///
    /// Mirrors [`watch_query_raw`](Self::watch_query_raw) but sends a
    /// `View` message and cancels with a `ViewCancel` on drop. View
    /// responses share the same `ws:m:view-response` event tag handling
    /// path as queries on the wire, so the same `query_handlers` slot
    /// stores the dispatch closure.
    #[must_use]
    pub fn watch_view_raw(&self, view: WrappedView) -> Cell<Vec<Value>, CellImmutable> {
        self.watch_view_raw_state(view).into_items()
    }

    /// Dynamic subscription data, readiness, and a separate reactive error.
    #[must_use]
    pub fn watch_view_raw_state(&self, mut view: WrappedView) -> ListWatch<Value> {
        let tx = next_subscription_tx();
        let Some(request) = view.view.as_object_mut() else {
            error!("Could not assign transaction ID to raw view request");
            return ListWatch {
                items: Cell::new(Vec::<Value>::new()).lock(),
                ready: Cell::new(false).lock(),
                error: Cell::new(Some("request must be an object".into())).lock(),
                trace: None,
            };
        };
        request.insert("tx".to_owned(), Value::String(tx.to_string()));

        let state: Arc<Mutex<HashMap<Arc<str>, Value>>> = Arc::default();
        let cell = Cell::new(Vec::<Value>::new()).with_name(view.view_id.as_ref());
        let cell_weak = cell.downgrade();
        let ready = Cell::new(false);
        let ready_weak = ready.downgrade();
        let state_clone = state;
        let tx_clone = tx.clone();

        let msg = MykoMessage::View(view);
        let Ok(frame) = self.encode_message(&msg) else {
            error!("Could not encode raw view request");
            return ListWatch {
                items: cell.lock(),
                ready: ready.lock(),
                error: Cell::new(Some("could not encode request".into())).lock(),
                trace: None,
            };
        };

        self.try_register_query_handler(
            tx.clone(),
            Arc::new(move |response_value: Value| {
                let Some(cell_writer) = cell_weak.upgrade() else {
                    return;
                };

                let Ok(response) =
                    serde_json::from_value::<crate::wire::ClientQueryResponse>(response_value)
                else {
                    return;
                };

                if response.tx != tx_clone {
                    return;
                }

                let items = {
                    let mut state = state_clone
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if response.sequence == 0 {
                        state.clear();
                    }
                    for wrapped_item in response.upserts {
                        if let Some(id) = wrapped_item.item.get("id").and_then(|v| v.as_str()) {
                            state.insert(id.into(), wrapped_item.item);
                        }
                    }
                    for id in response.deletes {
                        state.remove(&id);
                    }
                    state.values().cloned().collect::<Vec<Value>>()
                };
                cell_writer.set(items);
                if response.sequence == 0
                    && let Some(ready) = ready_weak.upgrade()
                {
                    ready.set(true);
                }
            }),
        );

        let socket = self.inner.socket.clone();
        let status_cell = self.connection_status();
        let frame_to_send = frame;
        let ready_for_status = ready.downgrade();
        let status_guard = status_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(status) = signal {
                if let Some(ready) = ready_for_status.upgrade() {
                    ready.set(false);
                }
                if let ConnectionStatus::Connected(_) = &**status {
                    let _ = socket.send(frame_to_send.clone());
                }
            }
        });

        cell.own(status_guard);
        cell.own(view_cancel_guard(tx.clone(), self.inner.clone()));
        cell.own(retain_cell_guard(ready.clone().lock()));

        ListWatch {
            items: cell.lock(),
            ready: ready.lock(),
            error: self.subscription_error(&tx),
            trace: None,
        }
    }

    /// Dynamic/raw report watch for runtimes that only know wrapped report data.
    #[must_use]
    pub fn watch_report_raw(
        &self,
        report: crate::report::WrappedReport,
    ) -> Cell<Option<Value>, CellImmutable> {
        let tx: Arc<str> = report
            .report
            .get("tx")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .into();

        let cell = Cell::new(None).with_name(report.report_id.as_str());
        let cell_weak = cell.downgrade();

        let msg = MykoMessage::Report(report);
        let Ok(frame) = self.encode_message(&msg) else {
            error!("Could not encode raw report request");
            return cell.lock();
        };

        self.inner.report_handlers.insert(
            tx.clone(),
            Arc::new(move |response: Value| {
                let Some(cell_writer) = cell_weak.upgrade() else {
                    return;
                };
                cell_writer.set(Some(response));
            }),
        );

        let socket = self.inner.socket.clone();
        let status_cell = self.connection_status();
        let frame_to_send = frame;
        let status_guard = status_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(status) = signal
                && let ConnectionStatus::Connected(_) = &**status
            {
                let _ = socket.send(frame_to_send.clone());
            }
        });

        cell.own(status_guard);
        cell.own(report_cancel_guard(tx, self.inner.clone()));

        cell.lock()
    }

    /// Send a raw wrapped command and receive result as a reactive cell.
    pub fn send_command_raw_result(
        &self,
        command: WrappedCommand,
    ) -> Cell<Option<Result<Value, String>>, CellImmutable> {
        let tx = command
            .command
            .get("tx")
            .and_then(|v| v.as_str())
            .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);

        let observed_id: Option<Arc<str>> = self
            .inner
            .command_observers
            .is_observed()
            .then(|| command.command_id.as_str().into());
        let cell = Cell::new(None).with_name(format!("cmd:{}", command.command_id).as_str());
        let cell_writer = cell.clone();

        {
            let mut handlers = self
                .inner
                .command_response_handlers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            handlers.insert(
                tx.clone(),
                (
                    observed_id.clone(),
                    Box::new(move |result: Result<Value, String>| {
                        cell_writer.set(Some(result));
                    }),
                ),
            );
        }

        if let Ok(frame) = self.encode_message(&MykoMessage::Command(command)) {
            if let Some(command_id) = observed_id.clone() {
                self.emit_sent(&tx, command_id);
            }
            if let Err(error) = self.send_or_queue(frame) {
                self.fail_rejected_command(&tx, observed_id, &error);
                cell.set(Some(Err(error)));
            }
        } else {
            // The frame never left, so no response will ever retire the handler.
            self.inner
                .command_response_handlers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&tx);
            let message = "Could not serialize command";
            if let Some(command_id) = observed_id {
                self.emit_local_failure(&tx, command_id, message);
            }
            cell.set(Some(Err(message.to_string())));
        }

        cell.lock()
    }
}

fn normalize_myko_address(addr: &str) -> Result<String, url::ParseError> {
    let mut parsed = match Url::parse(addr) {
        Ok(url) if url.scheme() == "ws" || url.scheme() == "wss" => url,
        _ => Url::parse(&format!("ws://{addr}"))?,
    };

    if parsed.path().is_empty() || parsed.path() == "/" {
        parsed.set_path("/myko");
    }

    Ok(parsed.to_string())
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod query_trace_tests {
    use std::sync::{Arc, Mutex, atomic::AtomicU64};

    use autosocket::{SocketConnectionStatus, SocketTransport, WsFrame};
    use hyphae::{Cell, CellImmutable, CellMutable, Gettable, Mutable, Watchable};

    use super::{
        ConnectionStatus, MykoClient, QueryTrace, QueryTraceEmitter, QueryTraceErrorKind,
        QueryTracePhase, QueryTraceSeenPhases, QueryWatch,
    };
    use crate::entities::client::{Client, GetAllClients};

    struct MockTransport {
        status: Cell<SocketConnectionStatus, CellMutable>,
        sent: Mutex<Vec<WsFrame>>,
        incoming_rx: flume::Receiver<WsFrame>,
    }

    impl MockTransport {
        fn new() -> Self {
            let (_incoming_tx, incoming_rx) = flume::unbounded();
            Self {
                status: Cell::new(SocketConnectionStatus::Idle),
                sent: Mutex::new(Vec::new()),
                incoming_rx,
            }
        }

        fn connect(&self, address: &str) {
            self.status
                .set(SocketConnectionStatus::Connected(address.to_owned()));
        }

        fn query_send_count(&self) -> usize {
            self.sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|frame| matches!(frame, WsFrame::Text(text) if text.contains("ws:m:query")))
                .count()
        }
    }

    impl SocketTransport for MockTransport {
        fn set_addr(&self, _addr: Option<String>) {}

        fn close(&self) {
            self.status.set(SocketConnectionStatus::Idle);
        }

        fn intended_connection_state(&self) -> Cell<SocketConnectionStatus, CellImmutable> {
            self.status.clone().lock()
        }

        fn actual_connection_state(&self) -> Cell<SocketConnectionStatus, CellImmutable> {
            self.status.clone().lock()
        }

        fn send(&self, frame: WsFrame) -> Result<(), String> {
            self.sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(frame);
            Ok(())
        }

        fn read_rx(&self) -> flume::Receiver<WsFrame> {
            self.incoming_rx.clone()
        }
    }

    fn trace(watch: &QueryWatch<Client>) -> QueryTrace {
        let Some(trace) = watch.query_trace().and_then(Gettable::get) else {
            panic!("query watch exposes its latest trace");
        };
        trace
    }

    fn query_response(tx: &str, sequence: u64, upserts: &serde_json::Value) -> WsFrame {
        WsFrame::Text(
            serde_json::json!({
                "event": "ws:m:query-response",
                "data": {"tx": tx, "sequence": sequence, "deletes": [], "upserts": upserts}
            })
            .to_string(),
        )
    }

    fn malformed_response(tx: &str) -> WsFrame {
        WsFrame::Text(
            serde_json::json!({
                "event": "ws:m:query-response",
                "data": {"tx": tx, "sequence": "not-a-number"}
            })
            .to_string(),
        )
    }

    #[test]
    fn cache_hit_and_reconnect_share_one_trace_transaction() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let first = client.watch_query_state(GetAllClients {});
        let second = client.watch_query_state(GetAllClients {});

        transport.connect("ws://first");
        let first_trace = trace(&first);
        assert_eq!(first_trace.phase, QueryTracePhase::SendAccepted);
        assert_eq!(trace(&second), first_trace);
        assert_eq!(transport.query_send_count(), 1);

        transport.connect("ws://reconnected");
        assert!(trace(&first).epoch > first_trace.epoch);
        assert_eq!(trace(&second).tx, first_trace.tx);
        assert_eq!(transport.query_send_count(), 2);
    }

    #[test]
    fn rejected_responses_publish_metadata_without_payloads() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let watch = client.watch_query_state(GetAllClients {});
        transport.connect("ws://test");
        let tx = trace(&watch).tx;

        let malformed = malformed_response(&tx);
        MykoClient::handle_frame(&client.inner, &malformed);
        assert_eq!(trace(&watch).phase, QueryTracePhase::EnvelopeRejected);
        assert_eq!(
            trace(&watch).error_kind,
            Some(QueryTraceErrorKind::Envelope)
        );

        MykoClient::handle_frame(
            &client.inner,
            &query_response(
                &tx,
                0,
                &serde_json::json!([{"item": {"id": "missing-fields"}, "itemType": "client"}]),
            ),
        );
        assert_eq!(trace(&watch).phase, QueryTracePhase::ItemRejected);
        assert_eq!(trace(&watch).error_kind, Some(QueryTraceErrorKind::Item));

        MykoClient::handle_frame(
            &client.inner,
            &query_response(&tx, 0, &serde_json::json!([])),
        );
        MykoClient::handle_frame(
            &client.inner,
            &query_response(&tx, 2, &serde_json::json!([])),
        );
        assert_eq!(trace(&watch).phase, QueryTracePhase::SequenceRejected);
        assert_eq!(trace(&watch).sequence, Some(2));
        assert_eq!(
            trace(&watch).error_kind,
            Some(QueryTraceErrorKind::Sequence)
        );
    }

    #[test]
    fn rejection_trace_emits_once_per_kind_and_attempt() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let watch = client.watch_query_state(GetAllClients {});
        let Some(trace_cell) = watch.query_trace() else {
            panic!("query trace cell");
        };
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let emitted_for_callback = emitted.clone();
        let _trace_guard = trace_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(event) = signal
                && let Some(event) = event.as_ref()
            {
                emitted_for_callback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event.clone());
            }
        });

        transport.connect("ws://first");
        let tx = trace(&watch).tx;
        for _ in 0..100 {
            MykoClient::handle_frame(&client.inner, &malformed_response(&tx));
            MykoClient::handle_frame(
                &client.inner,
                &query_response(
                    &tx,
                    0,
                    &serde_json::json!([{"item": {"id": "missing-fields"}, "itemType": "client"}]),
                ),
            );
        }
        MykoClient::handle_frame(
            &client.inner,
            &query_response(&tx, 0, &serde_json::json!([])),
        );
        for _ in 0..100 {
            MykoClient::handle_frame(
                &client.inner,
                &query_response(&tx, 2, &serde_json::json!([])),
            );
        }

        let count = |phase| {
            emitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|event| event.phase == phase)
                .count()
        };
        assert_eq!(count(QueryTracePhase::EnvelopeRejected), 1);
        assert_eq!(count(QueryTracePhase::ItemRejected), 1);
        assert_eq!(count(QueryTracePhase::SequenceRejected), 1);
        assert_eq!(count(QueryTracePhase::ResponseReceived), 1);
        assert_eq!(count(QueryTracePhase::SnapshotInstalled), 1);

        transport.connect("ws://reconnected");
        MykoClient::handle_frame(&client.inner, &malformed_response(&tx));
        assert_eq!(count(QueryTracePhase::EnvelopeRejected), 2);
    }

    #[test]
    fn stale_epoch_reset_cannot_clear_the_current_phase_mask() {
        let trace = Cell::<Option<QueryTrace>, CellMutable>::new(None);
        let trace_read = trace.clone().lock();
        let epoch = Arc::new(AtomicU64::new(3));
        let seen_phases = Arc::new(Mutex::new(QueryTraceSeenPhases {
            epoch: 3,
            seen: QueryTraceEmitter::phase_bit(QueryTracePhase::ResponseReceived),
        }));
        let emitter = QueryTraceEmitter {
            trace: trace.downgrade(),
            query_id: "catalogue".into(),
            tx: "transaction".into(),
            epoch,
            seen_phases: seen_phases.clone(),
            started_at_ms: chrono::Utc::now().timestamp_millis(),
        };

        emitter.reset_seen_phases(2);
        let state = seen_phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(state.epoch, 3);
        assert_eq!(
            state.seen,
            QueryTraceEmitter::phase_bit(QueryTracePhase::ResponseReceived)
        );
        drop(state);

        emitter.emit_once(
            3,
            QueryTracePhase::SnapshotInstalled,
            Some(0),
            Some(0),
            None,
        );
        let Some(event) = trace_read.get() else {
            panic!("an unseen current-epoch phase emits");
        };
        assert_eq!(event.phase, QueryTracePhase::SnapshotInstalled);
    }

    #[test]
    fn initial_snapshot_is_traced_once_and_healthy_diffs_do_not_replace_it() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let watch = client.watch_query_state(GetAllClients {});
        transport.connect("ws://test");
        let tx = trace(&watch).tx;

        MykoClient::handle_frame(
            &client.inner,
            &query_response(&tx, 0, &serde_json::json!([])),
        );
        let snapshot = trace(&watch);
        assert_eq!(snapshot.phase, QueryTracePhase::SnapshotInstalled);
        assert_eq!(snapshot.sequence, Some(0));
        assert_eq!(snapshot.row_count, Some(0));
        assert!(watch.ready().get());

        MykoClient::handle_frame(
            &client.inner,
            &query_response(&tx, 1, &serde_json::json!([])),
        );
        assert_eq!(trace(&watch), snapshot);
    }

    #[test]
    fn trace_callback_reconnect_does_not_relabel_an_old_snapshot() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let watch = client.watch_query_state(GetAllClients {});
        let Some(trace_cell) = watch.query_trace() else {
            panic!("query trace cell");
        };
        let reconnect_transport = transport.clone();
        let _trace_guard = trace_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(event) = signal
                && let Some(event) = event.as_ref()
                && event.phase == QueryTracePhase::ResponseReceived
            {
                reconnect_transport.connect("ws://reconnected");
            }
        });

        transport.connect("ws://first");
        let tx = trace(&watch).tx;
        MykoClient::handle_frame(
            &client.inner,
            &query_response(&tx, 0, &serde_json::json!([])),
        );

        let current = trace(&watch);
        assert_eq!(current.phase, QueryTracePhase::SendAccepted);
        assert!(current.epoch > 0);
        assert_eq!(transport.query_send_count(), 2);
        assert!(!watch.ready().get());
        assert!(watch.items().get().is_empty());
    }

    #[test]
    fn trace_callback_disconnect_does_not_install_an_old_snapshot() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let watch = client.watch_query_state(GetAllClients {});
        let Some(trace_cell) = watch.query_trace() else {
            panic!("query trace cell");
        };
        let disconnect_transport = transport.clone();
        let _trace_guard = trace_cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(event) = signal
                && let Some(event) = event.as_ref()
                && event.phase == QueryTracePhase::ResponseReceived
            {
                disconnect_transport.close();
            }
        });
        transport.connect("ws://first");
        let tx = trace(&watch).tx;
        let attempt = trace(&watch).epoch;

        MykoClient::handle_frame(
            &client.inner,
            &query_response(
                &tx,
                0,
                &serde_json::json!([{
                    "item": {
                        "id": "client-from-old-attempt",
                        "serverId": "server-1",
                        "address": null,
                        "windback": null
                    },
                    "itemType": "client"
                }]),
            ),
        );

        assert!(!watch.ready().get());
        assert!(watch.items().get().is_empty());
        assert_eq!(trace(&watch).phase, QueryTracePhase::ResponseReceived);
        assert_eq!(trace(&watch).epoch, attempt);
        assert!(!matches!(
            client.connection_status_sync(),
            ConnectionStatus::Connected(_)
        ));
    }

    #[test]
    fn snapshot_trace_preserves_each_boundary_inside_a_batch() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let watch = client.watch_query_state(GetAllClients {});
        transport.connect("ws://first");
        let tx = trace(&watch).tx;
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let observed = emitted.clone();
        let guard = watch
            .query_trace()
            .expect("query trace")
            .subscribe(move |signal| {
                if let hyphae::Signal::Value(value) = signal
                    && let Some(event) = value.as_ref()
                {
                    observed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(event.phase);
                }
            });
        emitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        hyphae::batch(|| {
            MykoClient::handle_frame(
                &client.inner,
                &query_response(&tx, 0, &serde_json::json!([])),
            );
        });
        assert_eq!(
            *emitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![
                QueryTracePhase::ResponseReceived,
                QueryTracePhase::SnapshotInstalled
            ]
        );
        drop(guard);
    }

    #[test]
    fn denied_query_error_clears_on_reconnect_with_trace_alive() {
        let transport = Arc::new(MockTransport::new());
        let client = MykoClient::with_transport(transport.clone());
        let watch = client.watch_query_state(GetAllClients {});
        let cached = client.watch_query_state(GetAllClients {});
        transport.connect("ws://first");
        let sent = trace(&watch);
        let frame = serde_json::json!({
            "event": "ws:m:query-error",
            "data": {"tx": sent.tx, "queryId": "GetAllClients", "message": "permission denied"}
        });
        MykoClient::handle_frame(&client.inner, &WsFrame::Text(frame.to_string()));
        assert_eq!(watch.error().get().as_deref(), Some("permission denied"));
        assert_eq!(cached.error().get(), watch.error().get());
        assert!(!watch.ready().get());
        assert!(watch.items().get().is_empty());
        assert_eq!(trace(&watch), sent);

        transport.close();
        assert_eq!(watch.error().get(), None);
        transport.connect("ws://second");
        assert_eq!(cached.error().get(), None);
        assert!(!watch.ready().get());
        let retry = trace(&watch);
        assert!(retry.epoch > sent.epoch);
        assert_eq!(retry.tx, sent.tx);
        assert_eq!(retry.phase, QueryTracePhase::SendAccepted);
        assert_eq!(transport.query_send_count(), 2);
        MykoClient::handle_frame(
            &client.inner,
            &query_response(&retry.tx, 0, &serde_json::json!([])),
        );
        assert!(watch.ready().get());
        assert!(cached.ready().get());
        assert_eq!(trace(&watch).phase, QueryTracePhase::SnapshotInstalled);
        assert_eq!(watch.error().get(), None);
    }

    #[test]
    fn serialized_trace_contains_metadata_only() {
        let Ok(value) = serde_json::to_value(QueryTrace {
            query_id: "catalogue".into(),
            tx: "transaction".into(),
            epoch: 1,
            phase: QueryTracePhase::SnapshotInstalled,
            sequence: Some(0),
            row_count: Some(0),
            watch_elapsed_ms: 7,
            error_kind: None,
        }) else {
            panic!("trace serializes");
        };
        assert_eq!(
            value.as_object().map(serde_json::Map::len),
            Some(8),
            "trace serialization does not add a payload or error message"
        );
        assert_eq!(
            value.get("phase"),
            Some(&serde_json::json!("snapshot_installed"))
        );
    }
}

#[cfg(test)]
mod report_dispatch_tests {
    use super::{MykoClient, ReportHandler, dispatch_report_response};
    use dashmap::DashMap;
    use serde_json::Value;
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    #[test]
    fn report_callback_can_cancel_itself_without_deadlocking_dispatch() {
        let handlers: Arc<DashMap<Arc<str>, ReportHandler>> = Arc::new(DashMap::new());
        let tx: Arc<str> = "retiring-report".into();
        let callback_handlers = Arc::clone(&handlers);
        let callback_tx = Arc::clone(&tx);
        handlers.insert(
            Arc::clone(&tx),
            Arc::new(move |_| {
                // This is the same removal performed by report_cancel_guard when
                // a response callback drops the last Cell during lease renewal.
                callback_handlers.remove(&callback_tx);
            }),
        );
        let (done, completed) = mpsc::channel();
        let dispatch_handlers = Arc::clone(&handlers);
        let worker = std::thread::spawn(move || {
            dispatch_report_response(&dispatch_handlers, &tx, Value::Null);
            let _ = done.send(());
        });
        assert!(
            completed.recv_timeout(Duration::from_secs(2)).is_ok(),
            "report dispatch deadlocked while its callback cancelled the subscription"
        );
        assert!(worker.join().is_ok());
        assert!(handlers.is_empty());
    }

    #[test]
    fn cancelled_report_responses_are_ignored() {
        let handlers = DashMap::new();
        dispatch_report_response(&handlers, &Arc::from("already-cancelled"), Value::Null);
        assert!(handlers.is_empty());
    }

    #[test]
    fn retiring_report_during_response_does_not_block_subsequent_reports() {
        let client = MykoClient::new_with_auto_reconnect(false);
        let tx: Arc<str> = "renewal-race".into();
        let report = client.watch_report_raw(crate::report::WrappedReport {
            service_id: None,
            report_id: "RegressionReport".into(),
            report: serde_json::json!({"tx": tx.as_ref(), "report": {}}),
        });
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let callback_entered = Arc::clone(&entered);
        let callback_release = Arc::clone(&release);
        let weak_report = report.downgrade();
        client.inner.report_handlers.insert(
            Arc::clone(&tx),
            Arc::new(move |_| {
                // Mirror watch_report's weak upgrade, with barriers at the point
                // where the callback owns the report and renewal can retire it.
                let last_writer = weak_report.upgrade();
                assert!(last_writer.is_some());
                callback_entered.wait();
                callback_release.wait();
                drop(last_writer);
            }),
        );
        let inner = Arc::clone(&client.inner);
        let dispatch_tx = Arc::clone(&tx);
        let (done, completed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            dispatch_report_response(&inner.report_handlers, &dispatch_tx, Value::Bool(true));
            let _ = done.send(());
        });
        entered.wait();
        // The response handler now owns the last writer. Releasing it must run
        // the real report_cancel_guard without deadlocking the dispatcher.
        drop(report);
        release.wait();
        assert!(
            completed.recv_timeout(Duration::from_secs(2)).is_ok(),
            "retiring a report deadlocked its response callback"
        );
        assert!(worker.join().is_ok());
        assert!(!client.inner.report_handlers.contains_key(&tx));
        // Prove the same dispatcher can subsequently deliver a new report.
        let next_tx: Arc<str> = "next-report".into();
        let (sent, received) = mpsc::channel();
        client.inner.report_handlers.insert(
            Arc::clone(&next_tx),
            Arc::new(move |_| {
                let _ = sent.send(());
            }),
        );
        dispatch_report_response(&client.inner.report_handlers, &next_tx, Value::Null);
        assert!(received.recv_timeout(Duration::from_secs(2)).is_ok());
        client.inner.report_handlers.remove(&next_tx);
    }
}

#[cfg(test)]
mod callback_dispatch_tests {
    use super::{
        Cell, CellImmutable, CommandRequestHandler, CommandResponder, MykoClient, QueryHandler,
        dispatch_command_request, dispatch_query_response,
    };
    use dashmap::DashMap;
    use serde_json::Value;
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    fn registered_query_tx(client: &MykoClient) -> Result<Arc<str>, &'static str> {
        client
            .inner
            .query_handlers
            .iter()
            .next()
            .map(|entry| Arc::clone(entry.key()))
            .ok_or("raw watch did not register a response handler")
    }

    fn assert_subscription_retirement_does_not_deadlock(
        client: &MykoClient,
        tx: &Arc<str>,
        subscription: Cell<Vec<Value>, CellImmutable>,
        kind: &str,
    ) {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let callback_entered = Arc::clone(&entered);
        let callback_release = Arc::clone(&release);
        let weak_subscription = subscription.downgrade();
        let handler: QueryHandler = Arc::new(move |_| {
            let last_writer = weak_subscription.upgrade();
            assert!(last_writer.is_some());
            callback_entered.wait();
            callback_release.wait();
            drop(last_writer);
        });
        client.inner.query_handlers.insert(Arc::clone(tx), handler);

        let inner = Arc::clone(&client.inner);
        let dispatch_tx = Arc::clone(tx);
        let (done, completed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            dispatch_query_response(&inner.query_handlers, &dispatch_tx, Value::Null);
            let _ = done.send(());
        });
        entered.wait();
        drop(subscription);
        release.wait();
        assert!(
            completed.recv_timeout(Duration::from_secs(2)).is_ok(),
            "retiring a {kind} subscription deadlocked its response callback"
        );
        assert!(worker.join().is_ok());
        assert!(!client.inner.query_handlers.contains_key(tx));
    }

    #[test]
    fn retiring_query_during_response_does_not_deadlock_dispatch() -> Result<(), &'static str> {
        let client = MykoClient::new_with_auto_reconnect(false);
        let subscription = client.watch_query_raw(crate::wire::WrappedQuery {
            service_id: None,
            query: serde_json::json!({}),
            query_id: "RegressionQuery".into(),
            query_item_type: "RegressionItem".into(),
            window: None,
        });
        let tx = registered_query_tx(&client)?;
        assert_subscription_retirement_does_not_deadlock(&client, &tx, subscription, "query");
        Ok(())
    }

    #[test]
    fn retiring_view_during_response_does_not_deadlock_dispatch() -> Result<(), &'static str> {
        let client = MykoClient::new_with_auto_reconnect(false);
        let subscription = client.watch_view_raw(crate::wire::WrappedView {
            service_id: None,
            view: serde_json::json!({}),
            view_id: "RegressionView".into(),
            view_item_type: "RegressionItem".into(),
            window: None,
            sample_rate: None,
        });
        let tx = registered_query_tx(&client)?;
        assert_subscription_retirement_does_not_deadlock(&client, &tx, subscription, "view");
        Ok(())
    }

    #[test]
    fn command_callback_can_cancel_itself_without_deadlocking_dispatch() {
        let client = MykoClient::new_with_auto_reconnect(false);
        let handlers: Arc<DashMap<Arc<str>, CommandRequestHandler>> = Arc::new(DashMap::new());
        let command_id: Arc<str> = "RegressionCommand".into();
        let callback_handlers = Arc::clone(&handlers);
        let callback_command_id = Arc::clone(&command_id);
        handlers.insert(
            Arc::clone(&command_id),
            Arc::new(move |_, _| {
                callback_handlers.remove(&callback_command_id);
            }),
        );
        let responder = CommandResponder {
            socket: client.inner.socket.clone(),
            protocol: client.inner.protocol.clone(),
            tx: "regression-command-tx".to_owned(),
            command_id: Arc::clone(&command_id),
        };
        let (done, completed) = mpsc::channel();
        let dispatch_handlers = Arc::clone(&handlers);
        let worker = std::thread::spawn(move || {
            dispatch_command_request(&dispatch_handlers, &command_id, Value::Null, responder);
            let _ = done.send(());
        });
        assert!(
            completed.recv_timeout(Duration::from_secs(2)).is_ok(),
            "command dispatch deadlocked while its callback cancelled the registration"
        );
        assert!(worker.join().is_ok());
        assert!(handlers.is_empty());
    }
}

#[cfg(test)]
mod message_capture_tests {
    use std::{collections::VecDeque, time::Instant};

    use hyphae::{Gettable, Mutable};

    use super::{MAX_DISCONNECTED_SENDS, MykoClient, WsFrame, enqueue_disconnected_frame};
    use crate::wire::{MykoMessage, PingData};

    fn ping_frame(id: &str) -> Result<WsFrame, serde_json::Error> {
        let message = MykoMessage::Ping(PingData {
            id: id.to_owned(),
            timestamp: chrono::Utc::now().timestamp_millis(),
        });
        serde_json::to_string(&message).map(WsFrame::Text)
    }

    fn wait_for_dispatch_state(client: &MykoClient, message_present: bool, ping_present: bool) {
        let started = Instant::now();
        while (
            client.messages().get().is_some(),
            client.ping_ms_sync().is_some(),
        ) != (message_present, ping_present)
            && started.elapsed() < std::time::Duration::from_secs(1)
        {
            std::thread::yield_now();
        }
    }

    #[test]
    fn raw_message_capture_can_be_disabled_without_affecting_dispatch() {
        let client = MykoClient::new_with_auto_reconnect(false);
        assert!(client.is_last_message_capture_enabled());

        let captured_frame = ping_frame("captured");
        assert!(captured_frame.is_ok());
        let Ok(captured_frame) = captured_frame else {
            return;
        };
        MykoClient::handle_frame(&client.inner, &captured_frame);
        wait_for_dispatch_state(&client, true, true);
        assert!(client.messages().get().is_some());
        assert!(client.ping_ms_sync().is_some());

        client.set_last_message_capture(false);
        client.inner.ping_ms.set(None);
        wait_for_dispatch_state(&client, false, false);
        assert!(!client.is_last_message_capture_enabled());
        assert!(client.messages().get().is_none());
        assert!(client.ping_ms_sync().is_none());

        let uncaptured_frame = ping_frame("not-captured");
        assert!(uncaptured_frame.is_ok());
        let Ok(uncaptured_frame) = uncaptured_frame else {
            return;
        };
        MykoClient::handle_frame(&client.inner, &uncaptured_frame);
        wait_for_dispatch_state(&client, false, true);
        assert!(client.messages().get().is_none());
        assert!(client.ping_ms_sync().is_some());
    }

    #[test]
    fn disconnected_frame_admission_is_bounded_and_lossless() {
        let mut pending = VecDeque::new();
        for index in 0..MAX_DISCONNECTED_SENDS {
            assert!(
                enqueue_disconnected_frame(&mut pending, WsFrame::Text(index.to_string())).is_ok()
            );
        }
        assert!(
            enqueue_disconnected_frame(&mut pending, WsFrame::Text("overflow".into())).is_err()
        );
        assert_eq!(pending.len(), MAX_DISCONNECTED_SENDS);
        assert!(matches!(pending.front(), Some(WsFrame::Text(value)) if value == "0"));
    }
}

#[cfg(test)]
mod address_tests {
    use super::normalize_myko_address;

    #[test]
    fn preserves_explicit_websocket_paths() {
        for (address, expected) in [
            (
                "wss://agents.example:443/control/myko",
                "wss://agents.example/control/myko",
            ),
            (
                "ws://127.0.0.1:8080/control/myko",
                "ws://127.0.0.1:8080/control/myko",
            ),
            (
                "wss://agents.example:443/control/myko?tenant=test",
                "wss://agents.example/control/myko?tenant=test",
            ),
        ] {
            assert_eq!(normalize_myko_address(address).as_deref(), Ok(expected));
        }
    }

    #[test]
    fn preserves_explicit_websocket_default_ports() {
        assert_eq!(
            normalize_myko_address("ws://agents.example:80/myko")
                .ok()
                .as_deref(),
            Some("ws://agents.example/myko")
        );
        assert_eq!(
            normalize_myko_address("wss://agents.example:443/myko")
                .ok()
                .as_deref(),
            Some("wss://agents.example/myko")
        );
        assert_eq!(
            normalize_myko_address("[::1]:80").ok().as_deref(),
            Some("ws://[::1]/myko")
        );
    }

    #[test]
    fn uses_scheme_default_when_port_is_omitted() {
        for (address, expected, port) in [
            ("agents.example", "ws://agents.example/myko", 80),
            ("ws://agents.example", "ws://agents.example/myko", 80),
            ("wss://agents.example", "wss://agents.example/myko", 443),
            ("[::1]", "ws://[::1]/myko", 80),
            ("wss://[::1]", "wss://[::1]/myko", 443),
            (
                "wss://agents.example/control/myko?tenant=test",
                "wss://agents.example/control/myko?tenant=test",
                443,
            ),
        ] {
            let normalized = normalize_myko_address(address);
            assert_eq!(normalized.as_deref(), Ok(expected));
            let parsed = normalized.and_then(|address| url::Url::parse(&address));
            assert_eq!(parsed.as_ref().map(url::Url::port), Ok(None));
            assert_eq!(
                parsed.as_ref().map(url::Url::port_or_known_default),
                Ok(Some(port))
            );
        }
    }

    #[test]
    fn preserves_explicit_non_default_ports_and_paths() {
        assert_eq!(
            normalize_myko_address("ws://127.0.0.1:5174/ignored")
                .ok()
                .as_deref(),
            Some("ws://127.0.0.1:5174/ignored")
        );
        assert_eq!(
            normalize_myko_address("agents.example:80").ok().as_deref(),
            Some("ws://agents.example/myko")
        );
    }
}

fn connection_matches_intent(inner: &MykoClientInner) -> bool {
    matches!(
        (inner.socket.intended_connection_state().get(), inner.socket.actual_connection_state().get()),
        (ConnectionStatus::Connected(intended), ConnectionStatus::Connected(actual)) if intended == actual
    )
}

fn update_connection_readiness(inner: &MykoClientInner) {
    let mut readiness = inner
        .readiness
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ready = connection_matches_intent(inner);
    if ready && !readiness.ready {
        readiness.flush.request();
    }
    readiness.ready = ready;
    drop(readiness);
    drain_requested_flushes(inner);
}

fn flush_pending_sends(inner: &MykoClientInner) {
    inner
        .readiness
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .flush
        .request();
    drain_requested_flushes(inner);
}

fn drain_requested_flushes(inner: &MykoClientInner) {
    {
        let mut readiness = inner
            .readiness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if readiness.flush != PendingFlushPhase::Requested {
            return;
        }
        readiness.flush = PendingFlushPhase::Draining;
    }
    loop {
        flush_pending_sends_once(inner);
        let mut readiness = inner
            .readiness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if readiness.flush == PendingFlushPhase::DrainingWithRequest {
            readiness.flush = PendingFlushPhase::Draining;
            drop(readiness);
        } else {
            readiness.flush = PendingFlushPhase::Idle;
            drop(readiness);
            return;
        }
    }
}

fn flush_pending_sends_once(inner: &MykoClientInner) {
    let mut pending = inner
        .pending_sends
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut queued = std::mem::take(&mut *pending).into_iter();
    while let Some(frame) = queued.next() {
        if !connection_matches_intent(inner) || inner.socket.send(frame.clone()).is_err() {
            pending.push_back(frame);
            pending.extend(queued);
            drop(pending);
            return;
        }
    }
}

// The status check and enqueue share the reconnect drain's mutex. Otherwise a
// sender can observe Disconnected before the drain, then enqueue after it.
fn admit_send(
    pending: &Mutex<VecDeque<WsFrame>>,
    frame: WsFrame,
    connected: impl FnOnce() -> bool,
) -> Result<SendAdmission, String> {
    let mut pending = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if pending.is_empty() && connected() {
        Ok(SendAdmission::Send(frame))
    } else {
        enqueue_disconnected_frame(&mut pending, frame).map(SendAdmission::Queued)
    }
}

#[derive(Debug)]
enum SendAdmission {
    Send(WsFrame),
    Queued(usize),
}

// A report outcome replaces any undelivered one for the same subscription, so
// a slow consumer holds at most one value per subscription.
fn queue_report_delivery(inner: &MykoClientInner, tx: Arc<str>, outcome: Result<Value, String>) {
    if !inner.report_handlers.contains_key(&tx) && !inner.report_result_handlers.contains_key(&tx) {
        return;
    }
    inner
        .report_dispatch_pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(tx, outcome);
    let _ = inner.report_dispatch_tx.try_send(());
}

#[cfg(test)]
mod send_admission_tests {
    use super::*;

    struct RejectingTransport {
        status: Cell<ConnectionStatus, CellMutable>,
        intended: Cell<ConnectionStatus, CellMutable>,
        reject: AtomicBool,
        attempted: Mutex<Vec<WsFrame>>,
        on_send: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl SocketTransport for RejectingTransport {
        fn set_addr(&self, _: Option<String>) {}
        fn close(&self) {}
        fn intended_connection_state(&self) -> Cell<ConnectionStatus, CellImmutable> {
            self.intended.clone().lock()
        }
        fn actual_connection_state(&self) -> Cell<ConnectionStatus, CellImmutable> {
            self.status.clone().lock()
        }
        fn read_rx(&self) -> flume::Receiver<WsFrame> {
            flume::unbounded().1
        }
        fn send(&self, frame: WsFrame) -> Result<(), String> {
            self.attempted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(frame.clone());
            let action = self
                .on_send
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(action) = action {
                action();
            }
            if self.reject.load(Ordering::SeqCst)
                && matches!(frame, WsFrame::Binary(ref data) if data == &[2])
            {
                Err("connection retired".into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn pending_flush_resumes_when_intent_catches_up_to_actual_connection() {
        let _serial = crate::test_util::scheduler_test_serial();
        let transport = Arc::new(RejectingTransport {
            status: Cell::new(ConnectionStatus::Disconnected),
            intended: Cell::new(ConnectionStatus::Idle),
            reject: AtomicBool::new(false),
            attempted: Mutex::new(Vec::new()),
            on_send: Mutex::new(None),
        });
        let client = MykoClient::with_transport(transport.clone());
        *client
            .inner
            .pending_sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            VecDeque::from([WsFrame::Binary(vec![1])]);
        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));
        transport
            .intended
            .set(ConnectionStatus::Connected("fixture".into()));
        assert!(
            client
                .inner
                .pending_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "pending must flush once both states are ready"
        );
    }

    #[test]
    fn reconnect_retains_rejected_and_remaining_frames_in_order() {
        let _serial = crate::test_util::scheduler_test_serial();
        let transport = Arc::new(RejectingTransport {
            status: Cell::new(ConnectionStatus::Disconnected),
            intended: Cell::new(ConnectionStatus::Connected("fixture".into())),
            reject: AtomicBool::new(true),
            attempted: Mutex::new(Vec::new()),
            on_send: Mutex::new(None),
        });
        let client = MykoClient::with_transport(transport.clone());
        *client
            .inner
            .pending_sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            [1, 2, 3].map(|value| WsFrame::Binary(vec![value])).into();

        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));

        let data_frames = |frames: &mut dyn Iterator<Item = &WsFrame>| {
            frames
                .filter_map(|frame| match frame {
                    WsFrame::Binary(data) => Some(data.clone()),
                    WsFrame::Text(_) => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            data_frames(
                &mut transport
                    .attempted
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
            ),
            [vec![1], vec![2]]
        );
        assert_eq!(
            data_frames(
                &mut client
                    .inner
                    .pending_sends
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
            ),
            [vec![2], vec![3]]
        );

        transport.reject.store(false, Ordering::SeqCst);
        transport.status.set(ConnectionStatus::Disconnected);
        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));

        assert_eq!(
            data_frames(
                &mut transport
                    .attempted
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
            ),
            [vec![1], vec![2], vec![2], vec![3]]
        );
        assert!(
            client
                .inner
                .pending_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn connected_sender_retries_retained_frames_before_new_data() {
        let _serial = crate::test_util::scheduler_test_serial();
        let transport = Arc::new(RejectingTransport {
            status: Cell::new(ConnectionStatus::Disconnected),
            intended: Cell::new(ConnectionStatus::Connected("fixture".into())),
            reject: AtomicBool::new(true),
            attempted: Mutex::new(Vec::new()),
            on_send: Mutex::new(None),
        });
        let client = MykoClient::with_transport(transport.clone());
        *client
            .inner
            .pending_sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            [1, 2, 3].map(|value| WsFrame::Binary(vec![value])).into();
        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));
        transport.reject.store(false, Ordering::SeqCst);

        assert!(client.send_or_queue(WsFrame::Binary(vec![4])).is_ok());

        let attempted: Vec<_> = transport
            .attempted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|frame| match frame {
                WsFrame::Binary(data) => Some(data.clone()),
                WsFrame::Text(_) => None,
            })
            .collect();
        assert_eq!(attempted, [vec![1], vec![2], vec![2], vec![3], vec![4]]);
        assert!(
            client
                .inner
                .pending_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn stale_connected_publication_does_not_flush_after_intent_changes() {
        let _serial = crate::test_util::scheduler_test_serial();
        for intended in [
            ConnectionStatus::Idle,
            ConnectionStatus::Connected("next".into()),
        ] {
            let transport = Arc::new(RejectingTransport {
                status: Cell::new(ConnectionStatus::Connected("fixture".into())),
                intended: Cell::new(intended),
                reject: AtomicBool::new(false),
                attempted: Mutex::new(Vec::new()),
                on_send: Mutex::new(None),
            });
            let client = MykoClient::with_transport(transport.clone());
            *client
                .inner
                .pending_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                VecDeque::from([WsFrame::Binary(vec![1])]);

            assert!(client.send_or_queue(WsFrame::Binary(vec![2])).is_ok());

            assert!(
                !transport
                    .attempted
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .any(|frame| matches!(frame, WsFrame::Binary(_)))
            );
            let pending = client
                .inner
                .pending_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                matches!(pending.iter().collect::<Vec<_>>().as_slice(), [WsFrame::Binary(first), WsFrame::Binary(second)] if first == &[1] && second == &[2])
            );
            drop(pending);
        }
    }

    #[test]
    fn aliased_connection_inputs_only_attempt_a_rejected_flush_once() {
        let _serial = crate::test_util::scheduler_test_serial();
        let status = Cell::new(ConnectionStatus::Disconnected);
        let transport = Arc::new(RejectingTransport {
            status: status.clone(),
            intended: status.clone(),
            reject: AtomicBool::new(true),
            attempted: Mutex::new(Vec::new()),
            on_send: Mutex::new(None),
        });
        let client = MykoClient::with_transport(transport.clone());
        *client
            .inner
            .pending_sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            VecDeque::from([WsFrame::Binary(vec![2])]);
        status.set(ConnectionStatus::Connected("fixture".into()));
        let attempted = transport
            .attempted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            attempted
                .iter()
                .filter(|frame| matches!(frame, WsFrame::Binary(_)))
                .count(),
            1
        );
        drop(attempted);
    }

    #[test]
    fn readiness_guards_do_not_retain_the_client() {
        let _serial = crate::test_util::scheduler_test_serial();
        let transport: Arc<dyn SocketTransport> = Arc::new(RejectingTransport {
            status: Cell::new(ConnectionStatus::Disconnected),
            intended: Cell::new(ConnectionStatus::Idle),
            reject: AtomicBool::new(false),
            attempted: Mutex::new(Vec::new()),
            on_send: Mutex::new(None),
        });
        let client = MykoClient::with_transport_and_options(
            &transport,
            MykoClientOptions {
                app_ping: false,
                ..MykoClientOptions::default()
            },
        );
        let weak = Arc::downgrade(&client.inner);
        drop(client);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    #[allow(
        clippy::panic_in_result_fn,
        reason = "assertions verify bounded reentrancy; Result propagates process setup errors"
    )]
    fn readiness_flush_can_reenter_close_and_readdress() -> Result<(), Box<dyn std::error::Error>> {
        let _serial = crate::test_util::scheduler_test_serial();
        const CHILD: &str = "MYKO_REENTRANT_READINESS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut child = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "client::send_admission_tests::readiness_flush_can_reenter_close_and_readdress",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let timed_out = loop {
                if child.try_wait()?.is_some() {
                    break false;
                }
                if std::time::Instant::now() >= deadline {
                    child.kill()?;
                    break true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            let output = child.wait_with_output()?;
            assert!(
                !timed_out && output.status.success(),
                "reentrancy timed_out={timed_out}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        for changes in [
            vec![ConnectionStatus::Idle],
            vec![ConnectionStatus::Connected("next".into())],
            vec![
                ConnectionStatus::Idle,
                ConnectionStatus::Connected("fixture".into()),
            ],
        ] {
            let intended = Cell::new(ConnectionStatus::Idle);
            let next_intended = intended.clone();
            let transport = Arc::new(RejectingTransport {
                status: Cell::new(ConnectionStatus::Connected("fixture".into())),
                intended: intended.clone(),
                reject: AtomicBool::new(false),
                attempted: Mutex::new(Vec::new()),
                on_send: Mutex::new(Some(Box::new(move || {
                    for next in changes {
                        next_intended.set(next);
                    }
                }))),
            });
            let transport_dyn: Arc<dyn SocketTransport> = transport.clone();
            let client = MykoClient::with_transport_and_options(
                &transport_dyn,
                MykoClientOptions {
                    app_ping: false,
                    ..MykoClientOptions::default()
                },
            );
            *client
                .inner
                .pending_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                VecDeque::from([WsFrame::Binary(vec![1]), WsFrame::Binary(vec![3])]);
            intended.set(ConnectionStatus::Connected("fixture".into()));
            let pending = client
                .inner
                .pending_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if connection_matches_intent(&client.inner) {
                assert!(pending.is_empty());
            } else {
                assert!(
                    matches!(pending.iter().collect::<Vec<_>>().as_slice(), [WsFrame::Binary(last)] if last == &[3])
                );
            }
            drop(pending);
        }
        Ok(())
    }

    #[test]
    fn connected_sender_queues_behind_retained_pending_frames() {
        let _serial = crate::test_util::scheduler_test_serial();
        let pending = Mutex::new(VecDeque::from([WsFrame::Binary(vec![1])]));
        assert!(matches!(
            admit_send(&pending, WsFrame::Binary(vec![2]), || true),
            Ok(SendAdmission::Queued(2))
        ));
        let frames = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            matches!(frames.iter().collect::<Vec<_>>().as_slice(), [WsFrame::Binary(first), WsFrame::Binary(second)] if first == &[1] && second == &[2])
        );
        drop(frames);
    }

    #[test]
    #[allow(
        clippy::panic_in_result_fn,
        reason = "test assertions verify ordering; Result propagates setup errors"
    )]
    fn reconnect_cannot_drain_between_status_check_and_enqueue()
    -> Result<(), Box<dyn std::error::Error>> {
        let _serial = crate::test_util::scheduler_test_serial();
        let pending = Arc::new(Mutex::new(VecDeque::new()));
        let (checked_tx, checked_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let sender_pending = pending.clone();
        let sender = std::thread::spawn(move || {
            admit_send(
                &sender_pending,
                WsFrame::Text("registration".into()),
                || {
                    assert!(checked_tx.send(()).is_ok());
                    assert!(continue_rx.recv().is_ok());
                    false
                },
            )
        });
        checked_rx.recv_timeout(std::time::Duration::from_secs(2))?;
        // Connected publication's drain must wait for admission to finish.
        assert!(pending.try_lock().is_err());
        continue_tx.send(())?;
        assert!(matches!(
            sender
                .join()
                .map_err(|_| std::io::Error::other("sender panicked"))?,
            Ok(SendAdmission::Queued(1))
        ));
        let drained: Vec<_> = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        assert_eq!(drained.len(), 1);
        assert!(matches!(drained.first(), Some(WsFrame::Text(text)) if text == "registration"));
        assert!(
            pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn sender_after_reconnect_sends_instead_of_waiting_for_another_connect() {
        let _serial = crate::test_util::scheduler_test_serial();
        let pending = Mutex::new(VecDeque::new());
        let frame = WsFrame::Text("registration".into());
        assert!(
            matches!(admit_send(&pending, frame, || true), Ok(SendAdmission::Send(WsFrame::Text(text))) if text == "registration")
        );
        assert!(
            pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod report_result_tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    struct FixtureTransport {
        status: Cell<ConnectionStatus, CellMutable>,
        sent: Mutex<Vec<WsFrame>>,
    }
    impl SocketTransport for FixtureTransport {
        fn set_addr(&self, _address: Option<String>) {}
        fn close(&self) {}
        fn intended_connection_state(&self) -> Cell<ConnectionStatus, CellImmutable> {
            self.status.clone().lock()
        }
        fn actual_connection_state(&self) -> Cell<ConnectionStatus, CellImmutable> {
            self.status.clone().lock()
        }
        fn send(&self, frame: WsFrame) -> Result<(), String> {
            self.sent
                .lock()
                .map_err(|error| error.to_string())?
                .push(frame);
            Ok(())
        }
        fn read_rx(&self) -> flume::Receiver<WsFrame> {
            flume::unbounded().1
        }
    }
    fn fixture() -> (MykoClient, Arc<FixtureTransport>) {
        let transport = Arc::new(FixtureTransport {
            status: Cell::new(ConnectionStatus::Idle),
            sent: Mutex::new(Vec::new()),
        });
        let socket: Arc<dyn SocketTransport> = transport.clone();
        let client = MykoClient::with_transport_and_options(
            &socket,
            MykoClientOptions {
                auto_reconnect: false,
                peer_failover: false,
                app_ping: false,
            },
        );
        (client, transport)
    }
    #[test]
    fn subscription_errors_are_separate_shared_recoverable_and_cleaned_up() {
        let _serial = crate::test_util::scheduler_test_serial();
        use crate::entities::client::GetAllClients;
        let (client, transport) = fixture();
        let list = client.watch_query_state(GetAllClients {});
        let map = client.watch_query_map_state(GetAllClients {});
        let cached = client.watch_query_map_state(GetAllClients {});
        let raw_query = client.watch_query_raw_state(WrappedQuery {
            service_id: None,
            query: serde_json::json!({}),
            query_id: Arc::from("GetAllClients"),
            query_item_type: Arc::from("Client"),
            window: None,
        });
        let raw_view = client.watch_view_raw_state(WrappedView {
            service_id: None,
            view: serde_json::json!({}),
            view_id: Arc::from("Fixture"),
            view_item_type: Arc::from("Client"),
            window: None,
            sample_rate: None,
        });
        let window = client.watch_query_windowed(
            GetAllClients {},
            QueryWindow {
                offset: 0,
                limit: 10,
            },
        );
        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));
        let transactions: Vec<_> = client
            .inner
            .query_handlers
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        assert_eq!(transactions.len(), 5);
        for tx in &transactions {
            let frame = serde_json::json!({"event":"ws:m:query-error", "data":{"tx":tx,"queryId":"GetAllClients","message":"permission denied"}});
            MykoClient::handle_frame(&client.inner, &WsFrame::Text(frame.to_string()));
        }
        for error in [
            list.error(),
            map.error(),
            cached.error(),
            window.error(),
            raw_query.error(),
            raw_view.error(),
        ] {
            assert_eq!(error.get(), Some("permission denied".into()));
        }
        assert!(!list.ready().get());
        assert!(!map.ready().get());
        assert!(!window.ready().get());
        assert!(list.items().get().is_empty());
        for tx in &transactions {
            let frame = serde_json::json!({"event":"ws:m:query-response", "data":{"tx":tx,"sequence":0,"upserts":[],"deletes":[]}});
            MykoClient::handle_frame(&client.inner, &WsFrame::Text(frame.to_string()));
        }
        for error in [
            list.error(),
            map.error(),
            cached.error(),
            window.error(),
            raw_query.error(),
            raw_view.error(),
        ] {
            assert_eq!(error.get(), None);
        }
        assert!(list.ready().get());
        assert!(map.ready().get());
        assert!(window.ready().get());
        for tx in &transactions {
            let frame = serde_json::json!({"event":"ws:m:view-error", "data":{"tx":tx,"viewId":"Fixture","message":"denied again"}});
            MykoClient::handle_frame(&client.inner, &WsFrame::Text(frame.to_string()));
        }
        transport.status.set(ConnectionStatus::Disconnected);
        assert_eq!(map.error().get(), None);
        drop((list, map, cached, window, raw_query, raw_view));
        assert!(client.inner.query_handlers.is_empty());
        assert!(client.inner.subscription_errors.is_empty());
    }

    fn report() -> crate::report::ExportEntityTree {
        crate::report::ExportEntityTree {
            root_type: "Fixture".into(),
            root_id: "test".into(),
            as_of: None,
        }
    }
    fn transaction(client: &MykoClient) -> Result<Arc<str>, &'static str> {
        client
            .inner
            .report_result_handlers
            .iter()
            .next()
            .map(|entry| entry.key().clone())
            .ok_or("missing report transaction")
    }
    fn wait_for(
        receiver: &mpsc::Receiver<Option<Result<bool, String>>>,
        expected: &Result<bool, String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            if receiver.recv_timeout(Duration::from_secs(2))?.as_ref() == Some(expected) {
                return Ok(());
            }
        }
    }
    #[test]
    fn report_errors_and_values_travel_through_the_frame_dispatcher()
    -> Result<(), Box<dyn std::error::Error>> {
        let _serial = crate::test_util::scheduler_test_serial();
        let (client, transport) = fixture();
        let cell = client.watch_report_result::<_, bool>(report());
        let (sent, received) = mpsc::channel();
        let _guard = cell.subscribe(move |signal| {
            if let hyphae::Signal::Value(value) = signal {
                let _ = sent.send((**value).clone());
            }
        });
        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));
        let tx = transaction(&client)?;
        let frame = MykoMessage::ReportError(crate::wire::ReportError::new(
            tx.as_ref(),
            "ExportEntityTree",
            "forbidden",
        ));
        MykoClient::handle_frame(
            &client.inner,
            &WsFrame::Text(serde_json::to_string(&frame)?),
        );
        wait_for(&received, &Err("forbidden".into()))?;
        let frame = MykoMessage::ReportResponse(crate::wire::ReportResponse {
            tx: tx.to_string(),
            response: Value::Bool(true),
        });
        MykoClient::handle_frame(
            &client.inner,
            &WsFrame::Text(serde_json::to_string(&frame)?),
        );
        wait_for(&received, &Ok(true))?;
        let frame = MykoMessage::ReportResponse(crate::wire::ReportResponse {
            tx: tx.to_string(),
            response: Value::Null,
        });
        MykoClient::handle_frame(
            &client.inner,
            &WsFrame::Text(serde_json::to_string(&frame)?),
        );
        let invalid = received.recv_timeout(Duration::from_secs(2))?;
        assert!(matches!(invalid, Some(Err(error)) if error.contains("invalid type")));
        Ok(())
    }
    #[test]
    fn reconnect_clears_data_and_retires_old_transactions_and_handlers()
    -> Result<(), Box<dyn std::error::Error>> {
        let _serial = crate::test_util::scheduler_test_serial();
        let (client, transport) = fixture();
        let cell = client.watch_report_result::<_, bool>(report());
        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));
        let old_tx = transaction(&client)?;
        let old_handler = clone_handler(&client.inner.report_result_handlers, &old_tx)
            .ok_or("missing handler")?;
        old_handler(Ok(Value::Bool(true)));
        assert_eq!(cell.get(), Some(Ok(true)));
        transport.status.set(ConnectionStatus::Disconnected);
        assert_eq!(cell.get(), None);
        assert!(client.inner.report_result_handlers.is_empty());
        transport
            .status
            .set(ConnectionStatus::Connected("fixture".into()));
        let new_tx = transaction(&client)?;
        assert_ne!(old_tx, new_tx);
        old_handler(Ok(Value::Bool(true)));
        assert_eq!(
            cell.get(),
            None,
            "late cloned handler cannot restore old-session data"
        );
        dispatch_report_result(&client.inner, &new_tx, Ok(Value::Bool(false)));
        assert_eq!(cell.get(), Some(Ok(false)));
        drop(cell);
        assert!(client.inner.report_result_handlers.is_empty());
        Ok(())
    }
}
