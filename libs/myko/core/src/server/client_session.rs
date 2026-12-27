//! Client session management for WebSocket connections
//!
//! Each WebSocket connection gets a `ClientSession` that manages:
//! - Active subscriptions via `SubscriptionGuards`
//! - Message sending to the client
//! - Automatic cleanup on disconnect

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::Instant,
};

use hyphae::{Cell, CellImmutable, Signal, SubscriptionGuard, Watchable};

use crate::{
    client::MykoProtocol,
    core::item::AnyItem,
    query::{WindowedQuerySnapshot, WindowedQuerySource},
    report::AnyOutput,
    wire::{
        EncodedCommandMessage, ErasedWrappedItem, MykoMessage, QueryChange, QueryCursorWindow,
        QueryResponse, QueryWindow, ReportError, ReportResponse,
    },
};

/// Identifies the destination of a *value* command: a command whose latest
/// instance fully supersedes every earlier unsent one with the same key.
///
/// The key is opaque to myko; the sender chooses what it names (for example
/// one property on one executor instance). Two value commands with the same
/// key must therefore be interchangeable except for recency.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CommandValueKey(Arc<str>);

impl CommandValueKey {
    #[must_use]
    pub fn new(key: impl Into<Arc<str>>) -> Self {
        Self(key.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Which binding of a subscription produced a frame.
///
/// A subscription is rebound onto a new graph when the caller's row access
/// changes; frames of an earlier binding may still be queued and must not
/// reach the client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubscriptionEpoch(u64);

impl SubscriptionEpoch {
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Trait for sending WebSocket messages.
///
/// Implemented by the actual WebSocket writer to allow abstraction
/// and easier testing.
pub trait WsWriter: Send + Sync + 'static {
    /// Send a message to the client.
    fn send(&self, msg: MykoMessage);

    /// Return the writer's preferred wire protocol for outbound messages.
    fn protocol(&self) -> MykoProtocol {
        MykoProtocol::JSON
    }

    /// Send a pre-serialized command payload while preserving command metadata.
    fn send_serialized_command(
        &self,
        tx: Arc<str>,
        command_id: String,
        payload: EncodedCommandMessage,
    );

    /// Send a pre-serialized *value* command for `key`.
    ///
    /// A writer may replace an earlier command with the same key that it has
    /// not yet handed to the transport; the replacement keeps the earlier
    /// command's queue position. The default delivers it like any command.
    fn send_serialized_value_command(
        &self,
        key: CommandValueKey,
        tx: Arc<str>,
        command_id: String,
        payload: EncodedCommandMessage,
    ) {
        let _ = key;
        self.send_serialized_command(tx, command_id, payload);
    }

    /// [`Self::send_serialized_command`], reporting whether the command was
    /// accepted for delivery. `false` means it was not queued (for example
    /// the connection is closing). The default accepts everything.
    fn try_send_serialized_command(
        &self,
        tx: Arc<str>,
        command_id: String,
        payload: EncodedCommandMessage,
    ) -> bool {
        self.send_serialized_command(tx, command_id, payload);
        true
    }

    /// [`Self::send_serialized_value_command`], reporting whether the command
    /// was accepted for delivery, as [`Self::try_send_serialized_command`].
    fn try_send_serialized_value_command(
        &self,
        key: CommandValueKey,
        tx: Arc<str>,
        command_id: String,
        payload: EncodedCommandMessage,
    ) -> bool {
        self.send_serialized_value_command(key, tx, command_id, payload);
        true
    }

    /// Send a report response while allowing implementations to defer
    /// expensive serialization/conversion work off the reactive callback path.
    fn send_report_response(&self, tx: Arc<str>, output: Arc<dyn AnyOutput>) {
        self.send(MykoMessage::ReportResponse(ReportResponse {
            response: output.to_value(),
            tx: tx.to_string(),
        }));
    }

    /// [`Self::send_report_response`] for a response produced by binding
    /// `epoch` of its subscription. A writer that rebinds subscriptions when
    /// row access changes drops a response of an earlier binding. The
    /// default ignores the epoch.
    fn send_report_response_at(
        &self,
        tx: Arc<str>,
        epoch: SubscriptionEpoch,
        output: Arc<dyn AnyOutput>,
    ) {
        let _ = epoch;
        self.send_report_response(tx, output);
    }

    /// Send a query/view response while allowing implementations to defer
    /// expensive item-to-JSON conversion off the reactive callback path.
    fn send_query_response(&self, response: PendingQueryResponse, is_view: bool) {
        let wire = response.into_wire();
        if is_view {
            self.send(MykoMessage::ViewResponse(wire));
        } else {
            self.send(MykoMessage::QueryResponse(wire));
        }
    }

    /// [`Self::send_query_response`] for a response produced by binding
    /// `epoch` of its subscription, as [`Self::send_report_response_at`].
    fn send_query_response_at(
        &self,
        response: PendingQueryResponse,
        is_view: bool,
        epoch: SubscriptionEpoch,
    ) {
        let _ = epoch;
        self.send_query_response(response, is_view);
    }
}

#[derive(Clone)]
pub struct PendingQueryResponse {
    pub tx: Arc<str>,
    /// 0 when this answer replaces what the client holds. Any other number
    /// says that it changes it. A connection that leaves frames out or merges
    /// them gives each frame that it sends its number on the wire itself.
    pub sequence: u64,
    pub upsert_items: Vec<Arc<dyn AnyItem>>,
    pub deletes: Vec<Arc<str>>,
    pub total_count: usize,
    pub window: Option<QueryWindow>,
    pub window_order_ids: Option<Vec<Arc<str>>>,
}

impl PendingQueryResponse {
    #[must_use]
    pub fn into_wire(self) -> QueryResponse {
        let upserts: Vec<ErasedWrappedItem> = self
            .upsert_items
            .iter()
            .map(|item| ErasedWrappedItem {
                item: item.clone(),
                item_type: crate::wire::intern_entity_type(item.entity_type()),
            })
            .collect();

        // `changes` carries ONLY the WindowOrder entry. Every client (TS,
        // Rust, and the other ports) reads item content from
        // `upserts`/`deletes` and consults `changes` solely to find
        // `windowOrder` — mirroring upserts/deletes into `changes` used to
        // serialize every item twice on the wire for nothing.
        let mut changes: Vec<QueryChange> =
            Vec::with_capacity(usize::from(self.window_order_ids.is_some()));
        if let Some(ids) = self.window_order_ids {
            changes.push(QueryChange::WindowOrder {
                ids,
                total_count: self.total_count,
                window: self.window.clone(),
            });
        }

        QueryResponse {
            tx: self.tx,
            sequence: self.sequence,
            changes,
            upserts,
            deletes: self.deletes,
            total_count: Some(self.total_count),
            window: self.window,
        }
    }
}

/// A WebSocket client session that manages subscriptions.
///
/// When dropped, all subscription guards are dropped, automatically
/// cleaning up all reactive subscriptions.
pub struct ClientSession<W: WsWriter> {
    /// Unique client identifier
    pub client_id: Arc<str>,
    /// WebSocket writer for sending messages
    writer: Arc<W>,
    /// Active subscriptions: tx -> entry
    subscriptions: HashMap<Arc<str>, SubscriptionEntry>,
    /// Current binding of each rebound subscription; absent means the first.
    epochs: HashMap<Arc<str>, SubscriptionEpoch>,
    /// Delivery state of subscriptions being rebound, kept so the new
    /// binding's first frame is computed against what the client holds.
    rebinding: HashMap<Arc<str>, Rebound>,
    /// The window each client last asked for. A graph is built from the
    /// request that opened the subscription, which can be older.
    windows: HashMap<Arc<str>, AskedWindow>,
}

/// A window a client asked for after it opened its subscription.
#[derive(Clone)]
enum AskedWindow {
    Rows(Option<QueryWindow>),
    Cursor(QueryCursorWindow),
}

struct Rebound {
    state: DeliveryState,
    /// How many frames of the earlier binding went to the client.
    delivered: u64,
}

enum DeliveryState {
    Materialized(Arc<Mutex<QueryDelivery<QuerySubscriptionState>>>),
    Pushed(Arc<Mutex<QueryDelivery<PushedQuerySubscriptionState>>>),
    Report(Arc<Mutex<ReportDelivery>>),
}

enum SubscriptionEntry {
    Query(QuerySubscription),
    Report {
        _guard: SubscriptionGuard,
        state: Arc<Mutex<ReportDelivery>>,
    },
}

#[derive(Default)]
struct ReportDelivery {
    /// The binding allowed to update this, as in [`QueryDelivery`].
    epoch: SubscriptionEpoch,
    /// How many outputs the binding in force has made.
    produced: u64,
    /// An output equal to the last one sent tells the client nothing, and
    /// would be serialized and sent once per subscriber. Outputs that must
    /// repeat, such as events, differ in a field that changes per emission.
    last: Option<Arc<dyn AnyOutput>>,
}

struct QuerySubscription {
    _guard: SubscriptionGuard,
    control: QueryWindowControl,
    kind: QuerySubscriptionKind,
}

enum QueryWindowControl {
    Materialized(Arc<Mutex<QueryDelivery<QuerySubscriptionState>>>),
    Pushed {
        source: WindowedQuerySource,
        state: Arc<Mutex<QueryDelivery<PushedQuerySubscriptionState>>>,
    },
}

#[derive(Clone, Copy)]
enum QuerySubscriptionKind {
    Query,
    View,
}

struct QueryDelivery<S> {
    state: S,
    /// The binding allowed to update `state`. A callback of an earlier
    /// binding still in flight when it was rebound is ignored.
    epoch: SubscriptionEpoch,
    /// How many frames the binding in force has made.
    produced: u64,
    pending: VecDeque<(PendingQueryResponse, SubscriptionEpoch)>,
    draining: bool,
}

impl<S> QueryDelivery<S> {
    const fn new(state: S, epoch: SubscriptionEpoch) -> Self {
        Self {
            state,
            epoch,
            produced: 0,
            pending: VecDeque::new(),
            draining: false,
        }
    }

    fn update<W: WsWriter>(
        delivery: &Mutex<Self>,
        writer: &W,
        is_view: bool,
        tx: &str,
        epoch: Option<SubscriptionEpoch>,
        update: impl FnOnce(&mut S) -> Option<PendingQueryResponse>,
    ) -> bool {
        let mut response = {
            let Ok(mut delivery) = delivery.lock() else {
                tracing::error!(tx, "Query subscription state poisoned");
                return false;
            };
            if epoch.is_some_and(|epoch| epoch != delivery.epoch) {
                return false;
            }
            let Some(response) = update(&mut delivery.state) else {
                return false;
            };
            delivery.produced = delivery.produced.saturating_add(1);
            let response = (response, delivery.epoch);
            if delivery.draining {
                delivery.pending.push_back(response);
                return true;
            }
            delivery.draining = true;
            response
        };

        loop {
            // NOTE(cx): A writer may reenter this subscription while publishing.
            writer.send_query_response_at(response.0, is_view, response.1);
            response = {
                let Ok(mut delivery) = delivery.lock() else {
                    tracing::error!(tx, "Query subscription delivery poisoned");
                    return false;
                };
                let Some(response) = delivery.pending.pop_front() else {
                    delivery.draining = false;
                    return true;
                };
                response
            };
        }
    }
}

#[derive(Default)]
struct QuerySubscriptionState {
    /// The client holds `all_items`: every frame that the earlier binding
    /// made was sent. Asked once, by the first rows of a new binding.
    sent_all: bool,
    sequence: u64,
    window: Option<QueryWindow>,
    cursor_window: Option<QueryCursorWindow>,
    all_items: HashMap<Arc<str>, Arc<dyn AnyItem>>,
    visible_items: HashMap<Arc<str>, Arc<dyn AnyItem>>,
}

#[derive(Default)]
struct PushedQuerySubscriptionState {
    sequence: u64,
    window: Option<QueryWindow>,
    visible_ids: Vec<Arc<str>>,
    visible_items: HashMap<Arc<str>, Arc<dyn AnyItem>>,
}

impl<W: WsWriter> ClientSession<W> {
    /// Create a new client session.
    pub fn new(client_id: Arc<str>, writer: W) -> Self {
        Self {
            client_id,
            writer: Arc::new(writer),
            subscriptions: HashMap::new(),
            epochs: HashMap::new(),
            rebinding: HashMap::new(),
            windows: HashMap::new(),
        }
    }

    /// The binding of `tx` in force.
    #[must_use]
    pub fn epoch(&self, tx: &str) -> SubscriptionEpoch {
        self.epochs.get(tx).copied().unwrap_or_default()
    }

    /// Prepare `tx` to be subscribed again, as binding `epoch`, on a graph
    /// built for the caller's new row access. The current binding stops
    /// producing frames now. The next `subscribe_*` call for `tx` continues
    /// from what the client was sent. `delivered` is how many frames of the
    /// current binding went to the client. When that is every frame it
    /// made, the new binding sends only what differs, and nothing when
    /// nothing does. Else its first frame replaces the client's rows,
    /// naming the ones it loses as deletes.
    pub fn rebind(&mut self, tx: &Arc<str>, epoch: SubscriptionEpoch, delivered: u64) {
        self.epochs.insert(tx.clone(), epoch);
        let state = match self.subscriptions.remove(tx) {
            Some(SubscriptionEntry::Query(subscription)) => match subscription.control {
                QueryWindowControl::Materialized(state) => DeliveryState::Materialized(state),
                QueryWindowControl::Pushed { state, .. } => DeliveryState::Pushed(state),
            },
            Some(SubscriptionEntry::Report { state, .. }) => DeliveryState::Report(state),
            None => return,
        };
        self.rebinding
            .insert(tx.clone(), Rebound { state, delivered });
    }

    /// The delivery state for a new binding of `tx`: the rebound one when
    /// there is one, otherwise `fresh`.
    fn materialized_delivery(
        &mut self,
        tx: &Arc<str>,
        fresh: QuerySubscriptionState,
    ) -> Arc<Mutex<QueryDelivery<QuerySubscriptionState>>> {
        let epoch = self.epoch(tx);
        if let Some(Rebound {
            state: DeliveryState::Materialized(state),
            delivered,
        }) = self.rebinding.remove(tx)
        {
            if let Ok(mut delivery) = state.lock() {
                // Decided together with the change of the binding, so no
                // frame of the earlier one is made after the count is read.
                let sent_all = delivery.produced == delivered && delivery.pending.is_empty();
                delivery.epoch = epoch;
                delivery.produced = 0;
                delivery.pending.clear();
                delivery.state.sent_all = sent_all;
            }
            return state;
        }
        Arc::new(Mutex::new(QueryDelivery::new(fresh, epoch)))
    }

    /// Subscribe to a query's rows: the `CellMap` of a query cell factory, or
    /// the merge of one such map per partition.
    ///
    /// This is used by `WsHandler` when the query registration provides a cell factory.
    pub fn subscribe_query(
        &mut self,
        tx: Arc<str>,
        query_id: Arc<str>,
        cell: impl Into<crate::view::ErasedViewMap>,
        window: Option<QueryWindow>,
    ) {
        let cell = cell.into();
        let had_existing = self.subscriptions.contains_key(&tx);
        if had_existing {
            tracing::trace!(
                "ClientSession {} replacing existing query subscription tx={} (active_before={})",
                self.client_id,
                tx,
                self.subscriptions.len()
            );
        }

        let writer = self.writer.clone();
        let tx_clone = tx.clone();
        let tx_for_log = tx_clone.clone();
        let query_id_for_diffs = query_id;
        let state = self.materialized_delivery(
            &tx,
            QuerySubscriptionState {
                window,
                ..Default::default()
            },
        );
        let epoch = self.epoch(&tx);
        let state_for_diffs = state.clone();

        // subscribe_diffs sends Initial first, then subsequent diffs
        let guard = cell.subscribe_diffs(move |diff| {
            QueryDelivery::update(
                &state_for_diffs,
                writer.as_ref(),
                false,
                &tx_clone,
                Some(epoch),
                |state| {
                    state
                        .apply_source_diff(diff, tx_clone.clone())
                        .inspect(|_| {
                            crate::server::dispatch_metrics::record_query_response(
                                &query_id_for_diffs,
                            );
                        })
                },
            );
        });
        drop(cell);

        self.subscriptions.insert(
            tx,
            SubscriptionEntry::Query(QuerySubscription {
                _guard: guard,
                control: QueryWindowControl::Materialized(state),
                kind: QuerySubscriptionKind::Query,
            }),
        );

        let active = self.subscriptions.len();
        tracing::trace!(
            "ClientSession {} subscribed query tx={} active_subscriptions={}",
            self.client_id,
            tx_for_log,
            active
        );
        if active >= 100 && active.is_multiple_of(100) {
            tracing::trace!(
                "ClientSession {} high subscription count: {} (most recent tx={})",
                self.client_id,
                active,
                tx_for_log
            );
        }
    }

    /// Subscribe to an authoritative server-side bounded query source.
    pub fn subscribe_windowed_query(
        &mut self,
        tx: Arc<str>,
        query_id: Arc<str>,
        source: WindowedQuerySource,
    ) {
        let writer = self.writer.clone();
        let tx_for_diffs = tx.clone();
        let epoch = self.epoch(&tx);
        let state = match self.rebinding.remove(&tx) {
            Some(Rebound {
                state: DeliveryState::Pushed(state),
                ..
            }) => {
                if let Ok(mut delivery) = state.lock() {
                    delivery.epoch = epoch;
                    delivery.produced = 0;
                    delivery.pending.clear();
                    // Frames of the earlier binding may have been dropped
                    // before delivery, so the first frame resends every row.
                    delivery.state.sequence = 0;
                }
                state
            }
            _ => Arc::new(Mutex::new(QueryDelivery::new(
                PushedQuerySubscriptionState::default(),
                epoch,
            ))),
        };
        let state_for_diffs = state.clone();
        let snapshots = source.snapshots().clone();
        let guard = snapshots.subscribe(move |signal| {
            let Signal::Value(snapshot) = signal else {
                return;
            };
            QueryDelivery::update(
                &state_for_diffs,
                writer.as_ref(),
                false,
                &tx_for_diffs,
                Some(epoch),
                |state| {
                    let response = state.apply_snapshot(snapshot, tx_for_diffs.clone());
                    crate::server::dispatch_metrics::record_query_response(&query_id);
                    Some(response)
                },
            );
        });
        drop(snapshots);

        self.subscriptions.insert(
            tx,
            SubscriptionEntry::Query(QuerySubscription {
                _guard: guard,
                control: QueryWindowControl::Pushed { source, state },
                kind: QuerySubscriptionKind::Query,
            }),
        );
    }

    /// Subscribe to a `CellMap` from a view cell factory.
    pub fn subscribe_view(
        &mut self,
        tx: Arc<str>,
        cell: hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>, CellImmutable>,
        window: Option<QueryWindow>,
    ) {
        self.subscribe_view_with_id(tx, "unknown".into(), cell, window);
    }

    /// Subscribe to a `CellMap` from a view cell factory with explicit view id for perf logging.
    pub fn subscribe_view_with_id(
        &mut self,
        tx: Arc<str>,
        view_id: Arc<str>,
        cell: hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>, CellImmutable>,
        window: Option<QueryWindow>,
    ) {
        self.subscribe_erased_view(tx, view_id, crate::view::ErasedViewMap::from(cell), window);
    }

    /// Subscribe to a view read as erased rows from its typed map.
    pub fn subscribe_erased_view(
        &mut self,
        tx: Arc<str>,
        view_id: Arc<str>,
        cell: crate::view::ErasedViewMap,
        window: Option<QueryWindow>,
    ) {
        let writer = self.writer.clone();
        let tx_clone = tx.clone();
        let tx_for_log = tx_clone.clone();
        let client_id_for_log = self.client_id.clone();
        let view_id_for_log = view_id.clone();
        let view_id_for_metrics = view_id.clone();
        let subscribed_at = Instant::now();
        let state = self.materialized_delivery(
            &tx,
            QuerySubscriptionState {
                window,
                ..Default::default()
            },
        );
        let epoch = self.epoch(&tx);
        let state_for_diffs = state.clone();

        let guard = cell.subscribe_diffs(move |diff| {
            QueryDelivery::update(&state_for_diffs, writer.as_ref(), true, &tx_clone, Some(epoch), |state| {
            let response = state.apply_source_diff(diff, tx_clone.clone())?;
            tracing::trace!(
                "ClientSession {} view tx={} seq={} upserts={} deletes={} changes={} window={:?} total_count={:?}",
                client_id_for_log,
                tx_clone,
                response.sequence,
                response.upsert_items.len(),
                response.deletes.len(),
                response
                    .upsert_items
                    .len()
                    .saturating_add(response.deletes.len())
                    .saturating_add(usize::from(response.window_order_ids.is_some())),
                response.window,
                response.total_count
            );
            if response.sequence == 0 {
                let first_emit_ms = subscribed_at.elapsed().as_millis();
                tracing::trace!(
                    target: "myko::server::view_perf",
                    "view_perf client={} view_id={} tx={} first_emit_ms={} initial_rows={} total_count={:?} window={:?}",
                    client_id_for_log,
                    view_id_for_log,
                    tx_clone,
                    first_emit_ms,
                    response.upsert_items.len(),
                    response.total_count,
                    response.window
                );
            }
            crate::server::dispatch_metrics::record_view_response(&view_id_for_metrics);
            Some(response)
            });
        });
        drop(cell);

        self.subscriptions.insert(
            tx,
            SubscriptionEntry::Query(QuerySubscription {
                _guard: guard,
                control: QueryWindowControl::Materialized(state),
                kind: QuerySubscriptionKind::View,
            }),
        );

        tracing::trace!(
            "ClientSession {} subscribed view view_id={} tx={} active_subscriptions={}",
            self.client_id,
            view_id,
            tx_for_log,
            self.subscriptions.len()
        );
        drop(view_id);
    }

    /// Subscribe to a report cell.
    pub fn subscribe_report(
        &mut self,
        tx: Arc<str>,
        report_id: Arc<str>,
        cell: Cell<Arc<dyn AnyOutput>, CellImmutable>,
    ) {
        let had_existing = self.subscriptions.contains_key(&tx);
        if had_existing {
            tracing::trace!(
                "ClientSession {} replacing existing report subscription tx={} report_id={} (active_before={})",
                self.client_id,
                tx,
                report_id,
                self.subscriptions.len()
            );
        }

        let writer = self.writer.clone();
        let tx_clone = tx.clone();
        let tx_for_log = tx_clone.clone();
        let report_id_for_log = report_id.clone();
        let report_id_for_metrics = report_id.clone();
        let epoch = self.epoch(&tx);
        let state = match self.rebinding.remove(&tx) {
            Some(Rebound {
                state: DeliveryState::Report(state),
                delivered,
            }) => {
                let mut report = lock_report(&state);
                if report.produced != delivered {
                    report.last = None;
                }
                report.epoch = epoch;
                report.produced = 0;
                drop(report);
                state
            }
            _ => Arc::new(Mutex::new(ReportDelivery {
                epoch,
                ..ReportDelivery::default()
            })),
        };
        let state_for_outputs = state.clone();
        let guard = cell.subscribe(move |signal| match &signal {
            Signal::Value(output) => {
                let output = output.as_ref();
                {
                    let mut report = lock_report(&state_for_outputs);
                    if report.epoch != epoch
                        || report.last.as_ref().is_some_and(|last| {
                            Arc::ptr_eq(last, output) || last.equals(output.as_ref())
                        })
                    {
                        return;
                    }
                    report.last = Some(Arc::clone(output));
                    report.produced = report.produced.saturating_add(1);
                }
                crate::server::dispatch_metrics::record_report_response(&report_id_for_metrics);
                writer.send_report_response_at(tx_clone.clone(), epoch, Arc::clone(output));
            }
            Signal::Complete => {}
            Signal::Error(e) => {
                writer.send(MykoMessage::ReportError(ReportError::new(
                    tx_clone.to_string(),
                    report_id.to_string(),
                    e.to_string(),
                )));
            }
        });
        drop(cell);

        self.subscriptions.insert(
            tx,
            SubscriptionEntry::Report {
                _guard: guard,
                state,
            },
        );

        let active = self.subscriptions.len();
        tracing::trace!(
            "ClientSession {} subscribed report tx={} report_id={} active_subscriptions={}",
            self.client_id,
            tx_for_log,
            report_id_for_log,
            active
        );
        if active >= 100 && active.is_multiple_of(100) {
            tracing::trace!(
                "ClientSession {} high subscription count: {} (most recent report tx={}, id={})",
                self.client_id,
                active,
                tx_for_log,
                report_id_for_log
            );
        }
    }

    /// Update window for an active query subscription.
    pub fn update_query_window(&mut self, tx: &Arc<str>, window: Option<QueryWindow>) {
        if let Some((source, window)) = self.prepare_query_window_update(tx, window) {
            source.set_window(window);
        }
    }

    /// Apply an in-memory window update immediately, or return pushed-source
    /// work for the server runtime to dispatch on its blocking executor.
    ///
    /// Pushed sources may perform durable backend reads. Separating their
    /// callback from session bookkeeping lets async servers preserve request
    /// ordering without invoking blocking providers on runtime workers.
    #[doc(hidden)]
    #[must_use]
    pub fn prepare_query_window_update(
        &mut self,
        tx: &Arc<str>,
        window: Option<QueryWindow>,
    ) -> Option<(WindowedQuerySource, Option<QueryWindow>)> {
        self.windows
            .insert(tx.clone(), AskedWindow::Rows(window.clone()));
        let Some(SubscriptionEntry::Query(sub)) = self.subscriptions.get(tx) else {
            tracing::trace!(
                "ClientSession {} window update before the subscription is built tx={} (active_subscriptions={})",
                self.client_id,
                tx,
                self.subscriptions.len()
            );
            return None;
        };

        let emitted = match &sub.control {
            QueryWindowControl::Materialized(state) => QueryDelivery::update(
                state,
                self.writer.as_ref(),
                matches!(sub.kind, QuerySubscriptionKind::View),
                tx,
                None,
                |state| state.apply_window_update(window, tx.clone()),
            ),
            QueryWindowControl::Pushed { source, .. } => {
                tracing::trace!(
                    "ClientSession {} pushed query window tx={} (active_subscriptions={})",
                    self.client_id,
                    tx,
                    self.subscriptions.len()
                );
                return Some((source.clone(), window));
            }
        };

        if !emitted {
            tracing::trace!(
                "ClientSession {} ignored no-op window update tx={} (active_subscriptions={})",
                self.client_id,
                tx,
                self.subscriptions.len()
            );
            return None;
        }
        tracing::trace!(
            "ClientSession {} updated query window tx={} (active_subscriptions={})",
            self.client_id,
            tx,
            self.subscriptions.len()
        );
        None
    }

    /// Move an active query to an exclusive ID-keyset page.
    pub fn update_query_cursor_window(&mut self, tx: &Arc<str>, window: QueryCursorWindow) {
        if window.validate().is_err() {
            tracing::warn!(tx = %tx, "rejected invalid query cursor window");
            return;
        }
        self.windows
            .insert(tx.clone(), AskedWindow::Cursor(window.clone()));
        let Some(SubscriptionEntry::Query(sub)) = self.subscriptions.get(tx) else {
            return;
        };
        match &sub.control {
            QueryWindowControl::Materialized(state) => {
                QueryDelivery::update(
                    state,
                    self.writer.as_ref(),
                    matches!(sub.kind, QuerySubscriptionKind::View),
                    tx,
                    None,
                    |state| state.apply_cursor_window_update(window, tx.clone()),
                );
            }
            QueryWindowControl::Pushed { source, .. } => {
                source.set_cursor_window(window);
            }
        }
    }

    /// Bring a subscription that was just built to the window its client last
    /// asked for. As [`Self::prepare_query_window_update`].
    #[doc(hidden)]
    #[must_use]
    pub fn prepare_asked_window(
        &mut self,
        tx: &Arc<str>,
    ) -> Option<(WindowedQuerySource, Option<QueryWindow>)> {
        match self.windows.get(tx).cloned()? {
            AskedWindow::Rows(window) => self.prepare_query_window_update(tx, window),
            AskedWindow::Cursor(window) => {
                self.update_query_cursor_window(tx, window);
                None
            }
        }
    }

    /// Update window for an active view subscription.
    pub fn update_view_window(&mut self, tx: &Arc<str>, window: Option<QueryWindow>) {
        tracing::trace!(
            "ClientSession {} requested view window update tx={} window={:?}",
            self.client_id,
            tx,
            window
        );
        self.update_query_window(tx, window);
    }

    /// Cancel a subscription by transaction ID.
    pub fn cancel(&mut self, tx: &Arc<str>) {
        self.rebinding.remove(tx);
        self.windows.remove(tx);
        let removed = self.subscriptions.remove(tx).is_some();
        tracing::trace!(
            "ClientSession {} cancel tx={} removed={} active_subscriptions={}",
            self.client_id,
            tx,
            removed,
            self.subscriptions.len()
        );
    }

    /// Cancel all subscriptions.
    pub fn cancel_all(&mut self) {
        let before = self.subscriptions.len();
        self.subscriptions.clear();
        self.rebinding.clear();
        self.windows.clear();
        tracing::trace!(
            "ClientSession {} cancel_all removed_subscriptions={}",
            self.client_id,
            before
        );
    }

    /// Get the number of active subscriptions.
    #[must_use]
    pub fn subscription_count(&self) -> usize {
        self.subscriptions.len()
    }

    /// Check if a subscription exists.
    #[must_use]
    pub fn has_subscription(&self, tx: &Arc<str>) -> bool {
        self.subscriptions.contains_key(tx)
    }
}

fn lock_report(state: &Mutex<ReportDelivery>) -> std::sync::MutexGuard<'_, ReportDelivery> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl PushedQuerySubscriptionState {
    fn apply_snapshot(
        &mut self,
        snapshot: &WindowedQuerySnapshot,
        tx: Arc<str>,
    ) -> PendingQueryResponse {
        if self.window.is_some() && snapshot.window.is_none() {
            self.sequence = 0;
        }

        let next_ids: Vec<_> = snapshot.entries.iter().map(|(id, _)| id.clone()).collect();
        let next_items: HashMap<_, _> = snapshot.entries.iter().cloned().collect();
        let mut deletes: Vec<_> = self
            .visible_ids
            .iter()
            .filter(|id| !next_items.contains_key(id.as_ref()))
            .cloned()
            .collect();
        deletes.sort_unstable();
        let upsert_items = snapshot
            .entries
            .iter()
            .filter(|(id, item)| {
                self.sequence == 0 || self.visible_items.get(id.as_ref()) != Some(item)
            })
            .map(|(_, item)| item.clone())
            .collect();
        let sequence = self.sequence;
        self.sequence = self.sequence.saturating_add(1);
        self.window.clone_from(&snapshot.window);
        self.visible_ids.clone_from(&next_ids);
        self.visible_items = next_items;

        PendingQueryResponse {
            tx,
            sequence,
            upsert_items,
            deletes,
            total_count: snapshot.total_count,
            window: snapshot.window.clone(),
            window_order_ids: snapshot.window.as_ref().map(|_| next_ids),
        }
    }
}

impl QuerySubscriptionState {
    fn apply_source_diff(
        &mut self,
        diff: &hyphae::MapDiff<Arc<str>, Arc<dyn AnyItem>>,
        tx: Arc<str>,
    ) -> Option<PendingQueryResponse> {
        let previous_total_count = self.all_items.len();
        let mut affected_ids = HashSet::new();
        let mut is_initial = false;
        let sent_all = std::mem::take(&mut self.sent_all);
        match diff {
            // The rows of a new binding, for a client that holds exactly the
            // rows of the earlier one. Only what differs goes out.
            hyphae::MapDiff::Initial { entries } if sent_all && self.sequence > 0 => {
                self.apply_differences(entries, &mut affected_ids);
            }
            _ => self.apply_source_changes(diff, &mut affected_ids, &mut is_initial),
        }

        // NOTE(ts): MapDiff::Initial = full state replacement — reset sequence
        // so the client performs replace_all instead of incremental update.
        if is_initial {
            self.sequence = 0;
        }

        if self.window.is_none() && self.cursor_window.is_none() {
            return self.unwindowed_response(affected_ids, previous_total_count, tx);
        }
        self.compute_windowed_response(
            tx,
            &affected_ids,
            &affected_ids,
            previous_total_count,
            false,
        )
    }

    /// Take `entries` for the rows, and note those that differ from the ones
    /// before.
    fn apply_differences(
        &mut self,
        entries: &[(Arc<str>, Arc<dyn AnyItem>)],
        affected_ids: &mut HashSet<Arc<str>>,
    ) {
        let rows: HashMap<_, _> = entries.iter().cloned().collect();
        affected_ids.extend(
            self.all_items
                .keys()
                .filter(|id| !rows.contains_key(*id))
                .cloned(),
        );
        for (id, row) in &rows {
            let held = self.all_items.get(id);
            if held.is_none_or(|held| !crate::relationship::same(held, row)) {
                affected_ids.insert(id.clone());
            }
        }
        self.all_items = rows;
    }

    fn apply_source_changes(
        &mut self,
        diff: &hyphae::MapDiff<Arc<str>, Arc<dyn AnyItem>>,
        affected_ids: &mut HashSet<Arc<str>>,
        is_initial: &mut bool,
    ) {
        match diff {
            hyphae::MapDiff::Initial { entries } => {
                *is_initial = true;
                affected_ids.extend(self.all_items.keys().cloned());
                self.all_items.clear();
                for (id, item) in entries {
                    affected_ids.insert(id.clone());
                    self.all_items.insert(id.clone(), item.clone());
                }
            }
            hyphae::MapDiff::Insert { key, value } => {
                affected_ids.insert(key.clone());
                self.all_items.insert(key.clone(), value.clone());
            }
            hyphae::MapDiff::Update { key, new_value, .. } => {
                affected_ids.insert(key.clone());
                self.all_items.insert(key.clone(), new_value.clone());
            }
            hyphae::MapDiff::Remove { key, .. } => {
                affected_ids.insert(key.clone());
                self.all_items.remove(key);
            }
            hyphae::MapDiff::Batch { changes } => {
                for change in changes {
                    self.apply_source_changes(change, affected_ids, is_initial);
                }
            }
        }
    }

    fn unwindowed_response(
        &mut self,
        affected_ids: HashSet<Arc<str>>,
        previous_total_count: usize,
        tx: Arc<str>,
    ) -> Option<PendingQueryResponse> {
        // On a replacing Initial the affected ids include the rows held
        // before it, so rows it lost go out as deletes in the same frame.
        let mut response_ids: Vec<_> = affected_ids.into_iter().collect();
        response_ids.sort_unstable();
        let mut upsert_items = Vec::new();
        let mut deletes = Vec::new();
        for id in response_ids {
            if let Some(item) = self.all_items.get(id.as_ref()) {
                upsert_items.push(item.clone());
            } else {
                deletes.push(id);
            }
        }

        let total_count = self.all_items.len();
        let total_count_changed = previous_total_count != total_count;
        let visible_changed = !upsert_items.is_empty() || !deletes.is_empty();
        let should_emit = self.sequence == 0 || visible_changed || total_count_changed;

        tracing::trace!(
            "ClientSession tx={} window_decision force_emit=false seq={} changed_ids={} upserts={} deletes={} visible_changed={} window_order_changed=false total_count_changed={} should_emit={} total_count={} window=None",
            tx,
            self.sequence,
            upsert_items.len().saturating_add(deletes.len()),
            upsert_items.len(),
            deletes.len(),
            visible_changed,
            total_count_changed,
            should_emit,
            total_count
        );

        if !should_emit {
            return None;
        }

        let seq = self.sequence;
        self.sequence = self.sequence.saturating_add(1);

        Some(PendingQueryResponse {
            tx,
            sequence: seq,
            upsert_items,
            deletes,
            total_count,
            window: None,
            window_order_ids: None,
        })
    }

    fn apply_window_update(
        &mut self,
        window: Option<QueryWindow>,
        tx: Arc<str>,
    ) -> Option<PendingQueryResponse> {
        let same_window = match (&self.window, &window) {
            (None, None) => true,
            (Some(current), Some(next)) => {
                current.offset == next.offset && current.limit == next.limit
            }
            _ => false,
        };
        if same_window {
            return None;
        }

        let was_windowed = self.leave_window();
        self.window = window;

        // Leaving windowed mode must replace the client's partial page with
        // the complete source state. Sequence zero gives every client the
        // same full-snapshot semantics as an Initial diff.
        if was_windowed && self.window.is_none() {
            self.sequence = 0;
        }

        // A changed window is observable even when it happens to select the
        // same IDs (for example, increasing a limit beyond the row count).
        self.compute_windowed_response(
            tx,
            &HashSet::new(),
            &HashSet::new(),
            self.all_items.len(),
            true,
        )
    }

    /// Leave the page, if there is one, and say whether there was. Without
    /// one the client holds every row, so it is told which rows are not on
    /// the page that comes: nothing more is said of them later.
    fn leave_window(&mut self) -> bool {
        let was_windowed = self.window.take().is_some() || self.cursor_window.take().is_some();
        if !was_windowed {
            self.visible_items.clone_from(&self.all_items);
        }
        was_windowed
    }

    fn apply_cursor_window_update(
        &mut self,
        window: QueryCursorWindow,
        tx: Arc<str>,
    ) -> Option<PendingQueryResponse> {
        if self.cursor_window.as_ref() == Some(&window) {
            return None;
        }
        self.leave_window();
        self.cursor_window = Some(window);
        self.compute_windowed_response(
            tx,
            &HashSet::new(),
            &HashSet::new(),
            self.all_items.len(),
            true,
        )
    }

    fn compute_windowed_response(
        &mut self,
        tx: Arc<str>,
        changed_ids: &HashSet<Arc<str>>,
        removed_ids: &HashSet<Arc<str>>,
        previous_total_count: usize,
        force_emit: bool,
    ) -> Option<PendingQueryResponse> {
        if self.window.is_none() && self.cursor_window.is_none() {
            return self.compute_unwindowed_response(
                tx,
                changed_ids,
                removed_ids,
                previous_total_count,
                force_emit,
            );
        }

        self.compute_bounded_window_response(tx, changed_ids, previous_total_count, force_emit)
    }

    fn compute_unwindowed_response(
        &mut self,
        tx: Arc<str>,
        changed_ids: &HashSet<Arc<str>>,
        removed_ids: &HashSet<Arc<str>>,
        previous_total_count: usize,
        force_emit: bool,
    ) -> Option<PendingQueryResponse> {
        if self.sequence == 0 {
            self.visible_items = self.all_items.clone();
        } else {
            for id in removed_ids {
                self.visible_items.remove(id);
            }
            for id in changed_ids {
                if let Some(item) = self.all_items.get(id.as_ref()) {
                    self.visible_items.insert(id.clone(), item.clone());
                }
            }
        }

        let mut deletes: Vec<Arc<str>> = removed_ids
            .iter()
            .filter(|id| !self.all_items.contains_key(id.as_ref()))
            .cloned()
            .collect();
        deletes.sort_unstable();
        let source_ids: Vec<Arc<str>> = if self.sequence == 0 {
            self.all_items.keys().cloned().collect()
        } else {
            changed_ids.iter().cloned().collect()
        };
        let mut source_ids = source_ids;
        source_ids.sort_unstable();
        let upsert_items: Vec<Arc<dyn AnyItem>> = source_ids
            .into_iter()
            .filter_map(|id| self.all_items.get(id.as_ref()).cloned())
            .collect();
        let total_count = self.all_items.len();
        let total_count_changed = previous_total_count != total_count;
        let visible_changed = !upsert_items.is_empty() || !deletes.is_empty();
        let should_emit =
            force_emit || self.sequence == 0 || visible_changed || total_count_changed;

        tracing::trace!(
            "ClientSession tx={} window_decision force_emit={} seq={} changed_ids={} upserts={} deletes={} visible_changed={} window_order_changed=false total_count_changed={} should_emit={} total_count={} window={:?}",
            tx,
            force_emit,
            self.sequence,
            changed_ids.len(),
            upsert_items.len(),
            deletes.len(),
            visible_changed,
            total_count_changed,
            should_emit,
            total_count,
            self.window
        );
        if !should_emit {
            return None;
        }
        let sequence = self.sequence;
        self.sequence = self.sequence.saturating_add(1);
        Some(PendingQueryResponse {
            tx,
            sequence,
            upsert_items,
            deletes,
            total_count,
            window: None,
            window_order_ids: None,
        })
    }

    fn compute_bounded_window_response(
        &mut self,
        tx: Arc<str>,
        changed_ids: &HashSet<Arc<str>>,
        previous_total_count: usize,
        force_emit: bool,
    ) -> Option<PendingQueryResponse> {
        let mut ordered_ids: Vec<Arc<str>> = self.all_items.keys().cloned().collect();
        ordered_ids.sort_unstable();

        let visible_ids: Vec<Arc<str>> = if let Some(cursor) = &self.cursor_window {
            let (start, end) = cursor.after.as_ref().map_or_else(
                || {
                    cursor.before.as_ref().map_or_else(
                        || (0, cursor.limit.min(ordered_ids.len())),
                        |before| {
                            let end = ordered_ids.partition_point(|id| id < before);
                            (end.saturating_sub(cursor.limit), end)
                        },
                    )
                },
                |after| {
                    let start = ordered_ids.partition_point(|id| id <= after);
                    (
                        start,
                        start.saturating_add(cursor.limit).min(ordered_ids.len()),
                    )
                },
            );
            ordered_ids.get(start..end).unwrap_or_default().to_vec()
        } else if let Some(window) = &self.window {
            if window.limit == 0 {
                Vec::new()
            } else {
                let start = window.offset.min(ordered_ids.len());
                let end = start.saturating_add(window.limit).min(ordered_ids.len());
                ordered_ids.get(start..end).unwrap_or_default().to_vec()
            }
        } else {
            ordered_ids
        };

        let previous_visible = self.visible_items.clone();
        let mut previous_visible_ids: Vec<Arc<str>> = previous_visible.keys().cloned().collect();
        previous_visible_ids.sort_unstable();
        let mut next_visible: HashMap<Arc<str>, Arc<dyn AnyItem>> = HashMap::new();

        for id in &visible_ids {
            if let Some(item) = self.all_items.get(id.as_ref()) {
                next_visible.insert(id.clone(), item.clone());
            }
        }

        let mut deletes: Vec<Arc<str>> = previous_visible
            .keys()
            .filter(|id| !next_visible.contains_key(*id))
            .cloned()
            .collect();
        deletes.sort_unstable();

        let mut upsert_items: Vec<Arc<dyn AnyItem>> = Vec::new();
        for id in &visible_ids {
            let is_new = !previous_visible.contains_key(id);
            let is_changed = changed_ids.contains(id);
            let should_emit = self.sequence == 0 || is_new || is_changed;

            if should_emit && let Some(item) = next_visible.get(id) {
                upsert_items.push(item.clone());
            }
        }

        let total_count = self.all_items.len();
        let window_order_changed = previous_visible_ids != visible_ids;
        let total_count_changed = previous_total_count != total_count;
        let visible_changed = !upsert_items.is_empty() || !deletes.is_empty();
        let should_emit = force_emit
            || self.sequence == 0
            || visible_changed
            || window_order_changed
            || total_count_changed;

        tracing::trace!(
            "ClientSession tx={} window_decision force_emit={} seq={} changed_ids={} upserts={} deletes={} visible_changed={} window_order_changed={} total_count_changed={} should_emit={} total_count={} window={:?}",
            tx,
            force_emit,
            self.sequence,
            changed_ids.len(),
            upsert_items.len(),
            deletes.len(),
            visible_changed,
            window_order_changed,
            total_count_changed,
            should_emit,
            total_count,
            self.window
        );

        self.visible_items = next_visible;

        if !should_emit {
            return None;
        }

        let sequence = self.sequence;
        self.sequence = self.sequence.saturating_add(1);

        Some(PendingQueryResponse {
            tx,
            sequence,
            upsert_items,
            deletes,
            total_count,
            window: self.window.clone(),
            window_order_ids: (self.window.is_some() || self.cursor_window.is_some())
                .then_some(visible_ids),
        })
    }
}

impl<W: WsWriter> Drop for ClientSession<W> {
    fn drop(&mut self) {
        // All guards drop automatically
        tracing::trace!(
            "ClientSession dropped for client {}, cleaning up {} subscriptions",
            self.client_id,
            self.subscriptions.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use hyphae::{CellMap, Mutable, SelectExt};

    use super::*;
    use crate::{common::with_id::WithId, store::StoreRegistry, test_util::scheduler_test_serial};

    // Mock writer that collects messages
    struct MockWriter {
        messages: Mutex<Vec<MykoMessage>>,
    }

    impl MockWriter {
        fn new() -> Self {
            Self {
                messages: Mutex::new(Vec::new()),
            }
        }

        fn message_count(&self) -> usize {
            self.messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
        }

        fn last_message(&self) -> Option<MykoMessage> {
            self.messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .last()
                .cloned()
        }

        fn messages(&self) -> Vec<MykoMessage> {
            self.messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl WsWriter for MockWriter {
        fn send(&self, msg: MykoMessage) {
            self.messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(msg);
        }

        fn send_serialized_command(
            &self,
            _tx: Arc<str>,
            _command_id: String,
            payload: EncodedCommandMessage,
        ) {
            match payload {
                EncodedCommandMessage::Json(json) => {
                    if let Ok(message) = serde_json::from_str(&json) {
                        self.send(message);
                    }
                }
                EncodedCommandMessage::Cbor(bytes) => {
                    if let Ok(message) = ciborium::de::from_reader(bytes.as_slice()) {
                        self.send(message);
                    }
                }
            }
        }
    }

    // Need Arc wrapper for test
    struct ArcMockWriter(Arc<MockWriter>);

    impl WsWriter for ArcMockWriter {
        fn send(&self, msg: MykoMessage) {
            self.0.send(msg);
        }

        fn send_serialized_command(
            &self,
            tx: Arc<str>,
            command_id: String,
            payload: EncodedCommandMessage,
        ) {
            self.0.send_serialized_command(tx, command_id, payload);
        }
    }

    // Test entity
    #[derive(Debug, Clone, PartialEq, serde::Serialize)]
    struct TestEntity {
        id: Arc<str>,
        name: String,
    }

    impl WithId for TestEntity {
        fn id(&self) -> Arc<str> {
            self.id.clone()
        }
    }

    impl AnyItem for TestEntity {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn entity_type(&self) -> &'static str {
            "TestEntity"
        }

        fn equals(&self, other: &dyn AnyItem) -> bool {
            other
                .as_any()
                .downcast_ref::<Self>()
                .is_some_and(|typed| self == typed)
        }
    }

    fn make_entity(id: &str, name: &str) -> Arc<dyn AnyItem> {
        Arc::new(TestEntity {
            id: id.into(),
            name: name.to_string(),
        })
    }

    struct PausedQueryWriter {
        sequences: Arc<Mutex<Vec<u64>>>,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        released: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl WsWriter for PausedQueryWriter {
        fn send(&self, _message: MykoMessage) {}

        fn send_serialized_command(
            &self,
            _tx: Arc<str>,
            _command_id: String,
            _payload: EncodedCommandMessage,
        ) {
        }

        fn send_query_response(&self, response: PendingQueryResponse, _is_view: bool) {
            if response.sequence == 1 {
                let entered = self
                    .entered
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(entered) = entered {
                    assert!(entered.send(()).is_ok());
                }
                let (released, changed) = self.released.as_ref();
                let mut released = released
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*released {
                    released = changed
                        .wait(released)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                drop(released);
            }
            self.sequences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(response.sequence);
        }
    }

    #[test]
    fn a_report_output_equal_to_the_last_one_sent_is_not_sent_again() {
        let _serial = scheduler_test_serial();
        let writer = Arc::new(MockWriter::new());
        let output = |text: &str| -> Arc<dyn AnyOutput> { Arc::new(text.to_owned()) };
        let source = Cell::new(output("a"));
        let mut session = ClientSession::new("dedup-client".into(), ArcMockWriter(writer.clone()));
        session.subscribe_report(
            "dedup-tx".into(),
            "dedup-report".into(),
            source.clone().lock(),
        );
        assert_eq!(writer.message_count(), 1);

        source.set(output("a"));
        assert_eq!(writer.message_count(), 1, "an equal output is a repeat");
        source.set(output("b"));
        assert_eq!(writer.message_count(), 2);
        source.set(output("a"));
        assert_eq!(
            writer.message_count(),
            3,
            "returning to an earlier output is a change"
        );
    }

    #[test]
    fn query_and_view_responses_keep_sequence_order_with_a_paused_writer() {
        let _serial = scheduler_test_serial();
        for (is_view, reset) in [(false, false), (true, false), (false, true), (true, true)] {
            let sequences = Arc::new(Mutex::new(Vec::new()));
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let released = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let writer = PausedQueryWriter {
                sequences: sequences.clone(),
                entered: Mutex::new(Some(entered_tx)),
                released: released.clone(),
            };
            let source = hyphae::CellMap::new();
            let mut session = ClientSession::new("ordered-client".into(), writer);
            if is_view {
                session.subscribe_view("ordered-tx".into(), source.clone().lock(), None);
            } else {
                session.subscribe_query(
                    "ordered-tx".into(),
                    "ordered-query".into(),
                    source.clone().lock(),
                    None,
                );
            }
            let first_source = source.clone();
            let first = std::thread::spawn(move || {
                first_source.insert("a".into(), make_entity("a", "first"));
            });
            assert!(
                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok()
            );
            if reset {
                source.remove_many(vec!["a".into()]);
            } else {
                source.insert("b".into(), make_entity("b", "second"));
                session
                    .update_query_cursor_window(&"ordered-tx".into(), QueryCursorWindow::first(1));
                session.update_query_window(
                    &"ordered-tx".into(),
                    Some(QueryWindow {
                        offset: 0,
                        limit: 1,
                    }),
                );
                session.update_query_window(&"ordered-tx".into(), None);
            }
            let (release, changed) = released.as_ref();
            *release
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            changed.notify_one();
            assert!(first.join().is_ok());
            let expected = if reset {
                vec![0, 1, 0]
            } else {
                vec![0, 1, 2, 3, 4, 0]
            };
            assert_eq!(
                *sequences
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                expected
            );
        }
    }

    #[test]
    fn pushed_query_responses_keep_sequence_order_with_a_paused_writer() {
        let _serial = scheduler_test_serial();
        let sequences = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let released = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let writer = PausedQueryWriter {
            sequences: sequences.clone(),
            entered: Mutex::new(Some(entered_tx)),
            released: released.clone(),
        };
        let snapshot = |entries, window| {
            Arc::new(WindowedQuerySnapshot {
                entries,
                total_count: 1,
                window,
            })
        };
        let snapshots = Cell::new(snapshot(
            Vec::new(),
            Some(QueryWindow {
                offset: 0,
                limit: 1,
            }),
        ));
        let source = WindowedQuerySource::new(snapshots.clone().lock(), |_| {});
        let mut session = ClientSession::new("ordered-client".into(), writer);
        session.subscribe_windowed_query("ordered-tx".into(), "ordered-query".into(), source);
        let first_snapshots = snapshots.clone();
        let first = std::thread::spawn(move || {
            first_snapshots.set(snapshot(
                vec![("a".into(), make_entity("a", "first"))],
                Some(QueryWindow {
                    offset: 0,
                    limit: 1,
                }),
            ));
        });
        assert!(
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok()
        );
        snapshots.set(snapshot(Vec::new(), None));
        let (release, changed) = released.as_ref();
        *release
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        changed.notify_one();
        assert!(first.join().is_ok());
        assert_eq!(
            *sequences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![0, 1, 0]
        );
    }

    struct ReentrantQueryWriter {
        sequences: Arc<Mutex<Vec<u64>>>,
        reenter: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl WsWriter for ReentrantQueryWriter {
        fn send(&self, _message: MykoMessage) {}

        fn send_serialized_command(
            &self,
            _tx: Arc<str>,
            _command_id: String,
            _payload: EncodedCommandMessage,
        ) {
        }

        fn send_query_response(&self, response: PendingQueryResponse, _is_view: bool) {
            self.sequences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(response.sequence);
            if response.sequence == 1 {
                let reenter = self
                    .reenter
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(reenter) = reenter {
                    reenter();
                }
            }
        }
    }

    #[test]
    fn query_and_view_writers_can_reenter_their_subscription() {
        let _serial = scheduler_test_serial();
        for is_view in [false, true] {
            let sequences = Arc::new(Mutex::new(Vec::new()));
            let source = hyphae::CellMap::new();
            let reentered_source = source.clone();
            let writer = ReentrantQueryWriter {
                sequences: sequences.clone(),
                reenter: Mutex::new(Some(Box::new(move || {
                    reentered_source.insert("b".into(), make_entity("b", "second"));
                }))),
            };
            let mut session = ClientSession::new("ordered-client".into(), writer);
            if is_view {
                session.subscribe_view("ordered-tx".into(), source.clone().lock(), None);
            } else {
                session.subscribe_query(
                    "ordered-tx".into(),
                    "ordered-query".into(),
                    source.clone().lock(),
                    None,
                );
            }
            let (finished_tx, finished_rx) = std::sync::mpsc::channel();
            let finished = std::thread::spawn(move || {
                source.insert("a".into(), make_entity("a", "first"));
                assert!(finished_tx.send(()).is_ok());
            });
            assert!(
                finished_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok()
            );
            assert!(finished.join().is_ok());
            assert_eq!(
                *sequences
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                vec![0, 1, 2]
            );
        }
    }

    #[test]
    fn unwindowed_batch_remove_then_insert_same_key_emits_only_final_upsert() {
        let old_item = make_entity("task-1", "Old");
        let new_item = make_entity("task-1", "New");
        let expected_item = new_item.clone();
        let mut state = QuerySubscriptionState {
            sequence: 1,
            all_items: HashMap::from([("task-1".into(), old_item.clone())]),
            ..Default::default()
        };
        let diff = hyphae::MapDiff::Batch {
            changes: vec![
                hyphae::MapDiff::Remove {
                    key: "task-1".into(),
                    old_value: old_item,
                },
                hyphae::MapDiff::Insert {
                    key: "task-1".into(),
                    value: new_item,
                },
            ],
        };

        let response = state.apply_source_diff(&diff, "tx".into());
        assert!(response.is_some(), "expected a response");
        let Some(response) = response else {
            return;
        };
        assert!(response.deletes.is_empty());
        assert_eq!(response.upsert_items.len(), 1);
        assert!(
            response
                .upsert_items
                .first()
                .is_some_and(|item| Arc::ptr_eq(item, &expected_item)),
            "the final inserted item should be upserted"
        );
    }

    #[test]
    fn unwindowed_batch_insert_then_remove_same_key_emits_only_final_delete() {
        let item = make_entity("task-1", "Transient");
        let mut state = QuerySubscriptionState {
            sequence: 1,
            ..Default::default()
        };
        let diff = hyphae::MapDiff::Batch {
            changes: vec![
                hyphae::MapDiff::Insert {
                    key: "task-1".into(),
                    value: item.clone(),
                },
                hyphae::MapDiff::Remove {
                    key: "task-1".into(),
                    old_value: item,
                },
            ],
        };

        let response = state.apply_source_diff(&diff, "tx".into());
        assert!(response.is_some(), "expected a response");
        let Some(response) = response else {
            return;
        };
        assert!(response.upsert_items.is_empty());
        assert_eq!(response.deletes, vec![Arc::<str>::from("task-1")]);
    }

    #[test]
    fn nested_batch_initial_resets_sequence_and_coalesces_to_full_snapshot() {
        let stale_item = make_entity("stale", "Stale");
        let transient = make_entity("transient", "Transient");
        let fresh = make_entity("fresh", "Fresh");
        let later = make_entity("later", "Later");
        let mut state = QuerySubscriptionState {
            sequence: 7,
            all_items: HashMap::from([("stale".into(), stale_item)]),
            ..Default::default()
        };
        let diff = hyphae::MapDiff::Batch {
            changes: vec![
                hyphae::MapDiff::Insert {
                    key: "transient".into(),
                    value: transient,
                },
                hyphae::MapDiff::Batch {
                    changes: vec![
                        hyphae::MapDiff::Initial {
                            entries: vec![("fresh".into(), fresh)],
                        },
                        hyphae::MapDiff::Insert {
                            key: "later".into(),
                            value: later,
                        },
                    ],
                },
            ],
        };

        let response = state.apply_source_diff(&diff, "tx".into());
        assert!(response.is_some(), "nested Initial should emit a snapshot");
        let Some(response) = response else {
            return;
        };
        let mut ids: Vec<_> = response.upsert_items.iter().map(|item| item.id()).collect();
        ids.sort_unstable();

        assert_eq!(response.sequence, 0);
        assert_eq!(
            ids,
            vec![Arc::<str>::from("fresh"), Arc::<str>::from("later")]
        );
        // Rows held before the Initial and absent after it are named, so a
        // client that applies the frame as a diff loses them too.
        assert_eq!(
            response.deletes,
            vec![Arc::<str>::from("stale"), Arc::<str>::from("transient")]
        );
        assert_eq!(response.total_count, 2);
    }

    #[test]
    fn bounded_to_unwindowed_emits_full_sequence_zero_snapshot() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));
        store.insert("b".into(), make_entity("b", "Bob"));
        store.insert("c".into(), make_entity("c", "Charlie"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);
        let tx: Arc<str> = "tx-1".into();
        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_query(
            tx.clone(),
            "query-1".into(),
            cellmap,
            Some(QueryWindow {
                offset: 1,
                limit: 1,
            }),
        );
        let before = mock.message_count();

        session.update_query_window(&tx, None);

        assert_eq!(mock.message_count(), before + 1);
        let last_message = mock.last_message();
        assert!(
            matches!(last_message, Some(MykoMessage::QueryResponse(_))),
            "expected QueryResponse"
        );
        let Some(MykoMessage::QueryResponse(response)) = last_message else {
            return;
        };
        let mut ids: Vec<_> = response.upserts.iter().map(|item| item.item.id()).collect();
        ids.sort_unstable();
        assert_eq!(response.sequence, 0);
        assert_eq!(
            ids,
            vec![
                Arc::<str>::from("a"),
                Arc::<str>::from("b"),
                Arc::<str>::from("c")
            ]
        );
        assert!(response.deletes.is_empty());
        assert!(response.window.is_none());
        assert!(response.changes.is_empty());
        assert_eq!(response.total_count, Some(3));
    }

    #[test]
    fn pushed_window_source_emits_authoritative_pages_without_full_session_state() {
        let _serial = scheduler_test_serial();
        let first = make_entity("b", "Bob");
        let second = make_entity("c", "Charlie");
        let snapshots = Cell::new(Arc::new(WindowedQuerySnapshot {
            entries: vec![("b".into(), first)],
            total_count: 3,
            window: Some(QueryWindow {
                offset: 1,
                limit: 1,
            }),
        }));
        let snapshots_for_window = snapshots.clone();
        let second_for_window = second.clone();
        let source = WindowedQuerySource::new(snapshots.lock(), move |window| {
            snapshots_for_window.set(Arc::new(WindowedQuerySnapshot {
                entries: vec![("c".into(), second_for_window.clone())],
                total_count: 3,
                window,
            }));
        });

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);
        let tx: Arc<str> = "tx-pushed".into();
        session.subscribe_windowed_query(tx.clone(), "query-pushed".into(), source);

        let initial_message = mock.last_message();
        assert!(matches!(
            initial_message,
            Some(MykoMessage::QueryResponse(_))
        ));
        let Some(MykoMessage::QueryResponse(initial)) = initial_message else {
            return;
        };
        assert_eq!(initial.sequence, 0);
        assert_eq!(initial.total_count, Some(3));
        assert!(matches!(
            initial.changes.as_slice(),
            [QueryChange::WindowOrder { ids, .. }] if ids == &[Arc::<str>::from("b")]
        ));

        session.update_query_window(
            &tx,
            Some(QueryWindow {
                offset: 2,
                limit: 1,
            }),
        );
        let next_message = mock.last_message();
        assert!(matches!(next_message, Some(MykoMessage::QueryResponse(_))));
        let Some(MykoMessage::QueryResponse(next)) = next_message else {
            return;
        };
        assert_eq!(next.sequence, 1);
        assert_eq!(next.deletes, vec![Arc::<str>::from("b")]);
        assert!(matches!(
            next.changes.as_slice(),
            [QueryChange::WindowOrder { ids, .. }] if ids == &[Arc::<str>::from("c")]
        ));
        assert_eq!(next.total_count, Some(3));
    }

    #[test]
    fn unwindowed_to_bounded_updates_visible_page() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));
        store.insert("b".into(), make_entity("b", "Bob"));
        store.insert("c".into(), make_entity("c", "Charlie"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);
        let tx: Arc<str> = "tx-1".into();
        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_query(tx.clone(), "query-1".into(), cellmap, None);

        session.update_query_window(
            &tx,
            Some(QueryWindow {
                offset: 1,
                limit: 1,
            }),
        );

        let last_message = mock.last_message();
        assert!(
            matches!(last_message, Some(MykoMessage::QueryResponse(_))),
            "expected QueryResponse"
        );
        let Some(MykoMessage::QueryResponse(response)) = last_message else {
            return;
        };
        assert_eq!(response.sequence, 1);
        // The client holds every row, so it is told which ones to let go and
        // nothing of the one that stays.
        assert!(response.upserts.is_empty());
        let mut gone = response.deletes.clone();
        gone.sort();
        assert_eq!(gone, [Arc::<str>::from("a"), "c".into()]);
        assert!(matches!(
            response.window,
            Some(QueryWindow {
                offset: 1,
                limit: 1
            })
        ));
        assert!(matches!(
            response.changes.as_slice(),
            [QueryChange::WindowOrder { ids, .. }] if ids == &[Arc::<str>::from("b")]
        ));
    }

    #[test]
    fn cursor_windows_are_exclusive_and_bidirectional() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        for id in ["a", "b", "c", "d"] {
            store.insert(id.into(), make_entity(id, id));
        }

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);
        let tx: Arc<str> = "tx-cursor".into();
        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_query(
            tx.clone(),
            "query-cursor".into(),
            cellmap,
            Some(QueryWindow {
                offset: 0,
                limit: 2,
            }),
        );

        session.update_query_cursor_window(&tx, QueryCursorWindow::after("b", 2));
        let forward_message = mock.last_message();
        assert!(matches!(
            forward_message,
            Some(MykoMessage::QueryResponse(_))
        ));
        let Some(MykoMessage::QueryResponse(forward)) = forward_message else {
            return;
        };
        assert!(forward.window.is_none());
        assert!(matches!(
            forward.changes.as_slice(),
            [QueryChange::WindowOrder { ids, .. }]
                if ids == &[Arc::<str>::from("c"), Arc::<str>::from("d")]
        ));

        session.update_query_cursor_window(&tx, QueryCursorWindow::before("c", 2));
        let backward_message = mock.last_message();
        assert!(matches!(
            backward_message,
            Some(MykoMessage::QueryResponse(_))
        ));
        let Some(MykoMessage::QueryResponse(backward)) = backward_message else {
            return;
        };
        assert!(matches!(
            backward.changes.as_slice(),
            [QueryChange::WindowOrder { ids, .. }]
                if ids == &[Arc::<str>::from("a"), Arc::<str>::from("b")]
        ));
    }

    #[test]
    fn bounded_window_change_emits_even_when_selected_ids_are_unchanged() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));
        store.insert("b".into(), make_entity("b", "Bob"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);
        let tx: Arc<str> = "tx-1".into();
        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_query(
            tx.clone(),
            "query-1".into(),
            cellmap,
            Some(QueryWindow {
                offset: 0,
                limit: 2,
            }),
        );
        let before = mock.message_count();

        session.update_query_window(
            &tx,
            Some(QueryWindow {
                offset: 0,
                limit: 20,
            }),
        );

        assert_eq!(mock.message_count(), before + 1);
        let last_message = mock.last_message();
        assert!(
            matches!(last_message, Some(MykoMessage::QueryResponse(_))),
            "expected QueryResponse"
        );
        let Some(MykoMessage::QueryResponse(response)) = last_message else {
            return;
        };
        assert_eq!(response.sequence, 1);
        assert!(response.upserts.is_empty());
        assert!(response.deletes.is_empty());
        assert!(matches!(
            response.window,
            Some(QueryWindow {
                offset: 0,
                limit: 20
            })
        ));
        assert!(matches!(
            response.changes.as_slice(),
            [QueryChange::WindowOrder { ids, .. }]
                if ids == &[Arc::<str>::from("a"), Arc::<str>::from("b")]
        ));
    }

    #[test]
    fn test_subscribe_query_cellmap() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));
        store.insert("b".into(), make_entity("b", "Bob"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);

        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_query("tx-1".into(), "query-1".into(), cellmap, None);

        // Should have received initial data
        assert!(mock.message_count() >= 1);

        // Add an entity
        store.insert("c".into(), make_entity("c", "Charlie"));
        assert!(mock.message_count() >= 2);
    }

    /// The frames of query `tx-1` that the writer got: sequence, ids of the
    /// upserts, deletes.
    fn frames(mock: &MockWriter) -> Vec<(u64, Vec<String>, Vec<String>)> {
        mock.messages()
            .into_iter()
            .filter_map(|message| match message {
                MykoMessage::QueryResponse(response) => Some((
                    response.sequence,
                    response
                        .upserts
                        .iter()
                        .map(|row| row.item.id().to_string())
                        .collect(),
                    response.deletes.iter().map(ToString::to_string).collect(),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_new_binding_sends_only_what_differs_when_every_frame_was_delivered() {
        let _serial = scheduler_test_serial();
        let (alice, bob) = (make_entity("a", "Alice"), make_entity("b", "Bob"));
        let before = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        before.insert("a".into(), alice.clone());
        before.insert("b".into(), bob);
        let mock = Arc::new(MockWriter::new());
        let mut session = ClientSession::new("client-1".into(), ArcMockWriter(mock.clone()));
        session.subscribe_query("tx-1".into(), "query-1".into(), before.clone().lock(), None);
        assert_eq!(frames(&mock).len(), 1);

        // The same rows from another graph: the client is sent nothing.
        let same = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        same.insert("a".into(), alice.clone());
        same.insert("b".into(), make_entity("b", "Bob"));
        let epoch = SubscriptionEpoch::default().next();
        session.rebind(&"tx-1".into(), epoch, 1);
        session.subscribe_query("tx-1".into(), "query-1".into(), same.lock(), None);
        assert_eq!(frames(&mock).len(), 1);

        // Other rows: one frame with what differs, in the same sequence.
        let after = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        after.insert("a".into(), alice);
        after.insert("c".into(), make_entity("c", "Charlie"));
        session.rebind(&"tx-1".into(), epoch.next(), 0);
        session.subscribe_query("tx-1".into(), "query-1".into(), after.clone().lock(), None);
        assert_eq!(
            frames(&mock).get(1),
            Some(&(1, vec!["c".to_owned()], vec!["b".to_owned()]))
        );

        // The binding goes on from there.
        after.insert("d".into(), make_entity("d", "Dora"));
        assert_eq!(
            frames(&mock).get(2),
            Some(&(2, vec!["d".to_owned()], Vec::new()))
        );
    }

    /// A page pushed by its source, bound again: whatever the client got of
    /// the one before, the first frame replaces it.
    #[test]
    fn a_new_binding_of_a_pushed_page_replaces_the_rows() {
        let _serial = scheduler_test_serial();
        let rows = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        rows.insert("a".into(), make_entity("a", "Alice"));
        let mock = Arc::new(MockWriter::new());
        let mut session = ClientSession::new("client-1".into(), ArcMockWriter(mock.clone()));
        let page = || {
            let window = QueryWindow {
                offset: 0,
                limit: 5,
            };
            WindowedQuerySource::from_map(&rows.clone().lock(), window)
        };
        let whole = (0, vec!["a".to_owned()], Vec::new());
        session.subscribe_windowed_query("tx-1".into(), "query-1".into(), page());
        assert_eq!(frames(&mock).last(), Some(&whole));
        session.rebind(&"tx-1".into(), SubscriptionEpoch::default().next(), 1);
        session.subscribe_windowed_query("tx-1".into(), "query-1".into(), page());
        assert_eq!(frames(&mock).len(), 2);
        assert_eq!(frames(&mock).last(), Some(&whole));
    }

    /// A report bound again is sent when it differs from what the client
    /// has, or when the client may not have it.
    #[test]
    fn a_new_binding_of_a_report_sends_an_output_that_the_client_lacks() {
        let _serial = scheduler_test_serial();
        let mock = Arc::new(MockWriter::new());
        let mut session = ClientSession::new("client-1".into(), ArcMockWriter(mock.clone()));
        let output = |n: usize| -> Arc<dyn AnyOutput> { Arc::new(n) };
        let mut epoch = SubscriptionEpoch::default();
        let mut sent = Vec::new();
        for (n, delivered) in [(1, 0), (1, 1), (2, 0), (2, 0)] {
            session.rebind(&"tx-1".into(), epoch, delivered);
            let cell = Cell::new(output(n)).lock();
            session.subscribe_report("tx-1".into(), "report-1".into(), cell);
            sent.push(mock.message_count());
            epoch = epoch.next();
        }
        // The last one was made once and never went out.
        assert_eq!(sent, [1, 1, 2, 3]);
    }

    #[test]
    fn a_new_binding_replaces_the_rows_when_a_frame_was_not_delivered() {
        let _serial = scheduler_test_serial();
        let rows = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        rows.insert("a".into(), make_entity("a", "Alice"));
        let mock = Arc::new(MockWriter::new());
        let mut session = ClientSession::new("client-1".into(), ArcMockWriter(mock.clone()));
        session.subscribe_query("tx-1".into(), "query-1".into(), rows.clone().lock(), None);
        rows.insert("b".into(), make_entity("b", "Bob"));
        assert_eq!(frames(&mock).len(), 2);

        // Two frames were made and one went out, so the client can hold
        // less than this session thinks.
        session.rebind(&"tx-1".into(), SubscriptionEpoch::default().next(), 1);
        session.subscribe_query("tx-1".into(), "query-1".into(), rows.lock(), None);
        let mut all = frames(&mock);
        assert_eq!(all.len(), 3);
        let (sequence, mut upserts, deletes) = all.pop().unwrap_or_default();
        upserts.sort();
        assert_eq!(
            (sequence, upserts, deletes),
            (0, vec!["a".to_owned(), "b".to_owned()], Vec::new())
        );
    }

    #[test]
    fn test_cancel_subscription() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock);
        let mut session = ClientSession::new("client-1".into(), writer);

        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_query("tx-1".into(), "query-1".into(), cellmap, None);
        assert_eq!(session.subscription_count(), 1);

        session.cancel(&"tx-1".into());
        assert_eq!(session.subscription_count(), 0);
    }

    #[test]
    fn test_session_drop_cleanup() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));

        {
            let mock = Arc::new(MockWriter::new());
            let writer = ArcMockWriter(mock);
            let mut session = ClientSession::new("client-1".into(), writer);

            let cellmap1 = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
            let cellmap2 = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
            session.subscribe_query("tx-1".into(), "query-1".into(), cellmap1, None);
            session.subscribe_query("tx-2".into(), "query-2".into(), cellmap2, None);

            // 2 subscriptions active
            assert_eq!(session.subscription_count(), 2);
        }
        // Session dropped - subscriptions should be cleaned up
    }

    #[test]
    fn test_subscribe_by_id() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);

        let id: Arc<str> = "a".into();
        let cellmap =
            hyphae::MapQuery::materialize((*store).clone().select(move |item| *item.id() == *id));
        session.subscribe_query("tx-1".into(), "query-1".into(), cellmap, None);

        // Should have received initial data
        assert!(mock.message_count() >= 1);

        // Update the entity
        store.insert("a".into(), make_entity("a", "Alice Updated"));
        assert!(mock.message_count() >= 2);
    }

    #[test]
    fn test_delete_sends_deletes_not_upserts() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));
        store.insert("b".into(), make_entity("b", "Bob"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);

        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_query("tx-1".into(), "query-1".into(), cellmap, None);

        let initial_count = mock.message_count();

        // Delete an entity
        store.remove(&"a".into());

        // Should have received a message with deletes
        assert!(mock.message_count() > initial_count);

        // Find the delete message (it should be the last one)
        let last_msg = mock.last_message();
        assert!(last_msg.is_some(), "expected response message");
        let Some(last_msg) = last_msg else {
            return;
        };
        if let MykoMessage::QueryResponse(QueryResponse {
            deletes, upserts, ..
        }) = last_msg
        {
            // The delete message should have "a" in deletes and empty upserts
            assert!(
                deletes.iter().any(|id| id.as_ref() == "a"),
                "Delete should contain 'a'"
            );
            assert!(upserts.is_empty(), "Upserts should be empty for delete");
        } else {
            assert!(
                matches!(last_msg, MykoMessage::QueryResponse(_)),
                "Expected QueryResponse"
            );
        }
    }

    #[test]
    fn test_subscribe_view_respects_initial_window() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));
        store.insert("b".into(), make_entity("b", "Bob"));
        store.insert("c".into(), make_entity("c", "Charlie"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);

        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_view(
            "tx-view-1".into(),
            cellmap,
            Some(QueryWindow {
                offset: 0,
                limit: 1,
            }),
        );

        let msgs = mock.messages();
        let first = msgs.into_iter().find_map(|m| match m {
            MykoMessage::ViewResponse(r) => Some(r),
            _ => None,
        });
        assert!(first.is_some(), "expected at least one ViewResponse");
        let Some(resp) = first else {
            return;
        };

        assert_eq!(resp.upserts.len(), 1);
        assert_eq!(resp.deletes.len(), 0);
        assert_eq!(resp.total_count, Some(3));
        assert!(resp.window.is_some(), "expected window in response");
        let Some(window) = resp.window else {
            return;
        };
        assert_eq!(window.offset, 0);
        assert_eq!(window.limit, 1);
    }

    #[test]
    fn test_view_window_ignores_out_of_window_updates() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("Entity");
        store.insert("a".into(), make_entity("a", "Alice"));
        store.insert("b".into(), make_entity("b", "Bob"));
        store.insert("c".into(), make_entity("c", "Charlie"));

        let mock = Arc::new(MockWriter::new());
        let writer = ArcMockWriter(mock.clone());
        let mut session = ClientSession::new("client-1".into(), writer);

        let cellmap = hyphae::MapQuery::materialize((*store).clone().select(|_| true));
        session.subscribe_view(
            "tx-view-1".into(),
            cellmap,
            Some(QueryWindow {
                offset: 0,
                limit: 1,
            }),
        );

        // Initial window response
        let before = mock.message_count();
        assert!(before >= 1);

        // "c" is outside window [a] with sorted IDs.
        store.insert("c".into(), make_entity("c", "Charlie Updated"));

        // No visible/window/count change => no extra response.
        let after = mock.message_count();
        assert_eq!(after, before);
    }
}
