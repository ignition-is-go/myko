//! Tool executor abstraction for MCP transports.
//!
//! Two execution paths share the same dispatch core:
//!
//! - [`Executor::Client`] — wraps a [`MykoClient`]; talks to a remote Myko server
//!   over WebSocket. Used by the stdio MCP binary.
//! - [`Executor::InProcess`] — talks directly to a [`MykoServerContext`]; used by the
//!   HTTP/WS MCP endpoints hosted inside the server.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use hyphae::{Gettable, Watchable};
use myko::{
    client::{ConnectionStatus, MykoClient},
    command::{CommandContext, CommandHandlerRegistration},
    query::QueryRegistration,
    report::ReportRegistration,
    request::RequestContext,
    server::{MykoServerContext, NotStored, QueryPlacement},
    view::{ErasedViewMap, ViewRegistration},
    wire::{WrappedCommand, WrappedQuery, WrappedReport, WrappedView},
};
use myko_auth::{AuthError, AuthSession, AuthorizationRequest, OperationKind};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

fn take_mutex<T>(value: &Mutex<Option<T>>) -> Option<T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

/// How MCP dispatch reaches the underlying Myko queries / reports / commands.
#[derive(Clone)]
pub enum Executor {
    /// Talk to a remote Myko server over WebSocket via a `MykoClient`.
    Client(Arc<MykoClient>),
    /// Talk to a server hosted in the same process via its `MykoServerContext`.
    InProcess(Arc<MykoServerContext>),
    /// External MCP execution with authenticated or anonymous local authority.
    External {
        ctx: Arc<MykoServerContext>,
        session: AuthSession,
    },
}

pub(crate) enum Rows {
    Native(Vec<Arc<dyn myko::item::AnyItem>>),
    Client(Arc<Vec<Value>>),
}

pub(crate) struct SnapshotResult {
    contract: &'static myko::operation_index::ResultContract,
    id: String,
    item_type: String,
    pub rows: Rows,
}

impl SnapshotResult {
    fn new(
        contract: &'static myko::operation_index::ResultContract,
        id: &str,
        item_type: &str,
        rows: Rows,
    ) -> Self {
        Self {
            contract,
            id: id.into(),
            item_type: item_type.into(),
            rows,
        }
    }

    pub(crate) fn metadata(&self) -> Value {
        self.contract
            .wrap(&self.id, &self.item_type, Value::Array(Vec::new()))
    }

    fn into_value(self) -> Value {
        let rows = match self.rows {
            Rows::Native(rows) => rows
                .into_iter()
                .map(|item| serde_json::to_value(&*item).unwrap_or(Value::Null))
                .collect(),
            Rows::Client(rows) => Arc::unwrap_or_clone(rows),
        };
        self.contract
            .wrap(&self.id, &self.item_type, Value::Array(rows))
    }
}

fn operation_auth_error(error: AuthError, kind: &str, operation: &str) -> String {
    format!("{error} for {kind} {operation}")
}

impl Executor {
    pub(crate) fn in_process(ctx: Arc<MykoServerContext>, auth: Option<AuthSession>) -> Self {
        match auth {
            Some(session) => Self::External { ctx, session },
            None => Self::InProcess(ctx),
        }
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        if let Self::External { session, .. } = self {
            session.check().map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn authorize_result(
        &self,
        kind: &str,
        operation: &str,
        arguments: &Value,
    ) -> Result<(), String> {
        let Self::External { session, .. } = self else {
            return Ok(());
        };
        if kind == "command" {
            return self.check();
        }
        let kind_value = match kind {
            "query" => OperationKind::Query,
            "view" => OperationKind::View,
            "report" => OperationKind::Report,
            _ => return self.check(),
        };
        session
            .authorize(AuthorizationRequest::Execute {
                kind: kind_value,
                operation,
                arguments,
            })
            .map_err(|error| operation_auth_error(error, kind, operation))
    }

    pub(crate) fn can_discover(&self, kind: &str, operation: &str) -> bool {
        let Self::External { session, .. } = self else {
            return true;
        };
        let kind = match kind {
            "query" => OperationKind::Query,
            "view" => OperationKind::View,
            "report" => OperationKind::Report,
            "command" => OperationKind::Command,
            _ => return false,
        };
        session
            .authorize(AuthorizationRequest::Discover { kind, operation })
            .is_ok()
    }

    /// An advisory preflight, never an execution grant. Actual arguments are checked at dispatch.
    pub(crate) fn permission_snapshot(&self, kind: &str, operation: &str) -> Value {
        let Self::External { session, .. } = self else {
            return json!({"status": "unknown", "reason": "No local caller policy is available"});
        };
        let kind = match kind {
            "query" => OperationKind::Query,
            "view" => OperationKind::View,
            "report" => OperationKind::Report,
            "command" => OperationKind::Command,
            _ => return json!({"status": "unknown"}),
        };
        match session.authorize(AuthorizationRequest::Execute {
            kind,
            operation,
            arguments: &json!({}),
        }) {
            Ok(()) => json!({"status": "allowed", "basis": "empty-argument preflight"}),
            Err(error) => {
                json!({"status": "denied", "reason": error.to_string(), "basis": "empty-argument preflight"})
            }
        }
    }

    /// Execute a query and return its current items as JSON.
    /// # Errors
    ///
    /// Returns an error when the query cannot be executed.
    pub async fn execute_query(&self, query_id: &str, args: Value) -> Result<Value, String> {
        let result = self
            .execute_query_snapshot(query_id, args.clone())
            .await
            .map(SnapshotResult::into_value);
        self.authorize_result("query", query_id, &args)?;
        result
    }

    pub(crate) async fn execute_query_snapshot(
        &self,
        query_id: &str,
        args: Value,
    ) -> Result<SnapshotResult, String> {
        match self {
            Self::Client(client) => client_execute_query(client.clone(), query_id, args).await,
            Self::InProcess(ctx) => in_process_execute_query(ctx, query_id, args, None),
            Self::External { ctx, session } => {
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::Query,
                        operation: query_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "query", query_id))?;
                let result = in_process_execute_query(ctx, query_id, args.clone(), Some(session));
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::Query,
                        operation: query_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "query", query_id))?;
                result
            }
        }
    }

    /// Execute a report and return its current output as JSON.
    /// # Errors
    ///
    /// Returns an error when the report cannot be executed.
    pub async fn execute_report(&self, report_id: &str, args: Value) -> Result<Value, String> {
        match self {
            Self::Client(client) => client_execute_report(client.clone(), report_id, args).await,
            Self::InProcess(ctx) => {
                in_process_execute_report(ctx.clone(), report_id, args, None).await
            }
            Self::External { ctx, session } => {
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::Report,
                        operation: report_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "report", report_id))?;
                let result =
                    in_process_execute_report(ctx.clone(), report_id, args.clone(), Some(session))
                        .await;
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::Report,
                        operation: report_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "report", report_id))?;
                result
            }
        }
    }

    /// Execute a view (list-typed report) and return its current items as JSON.
    /// # Errors
    ///
    /// Returns an error when the view cannot be executed.
    pub async fn execute_view(&self, view_id: &str, args: Value) -> Result<Value, String> {
        let result = self
            .execute_view_snapshot(view_id, args.clone())
            .await
            .map(SnapshotResult::into_value);
        self.authorize_result("view", view_id, &args)?;
        result
    }

    pub(crate) async fn execute_view_snapshot(
        &self,
        view_id: &str,
        args: Value,
    ) -> Result<SnapshotResult, String> {
        match self {
            Self::Client(client) => client_execute_view(client.clone(), view_id, args).await,
            Self::InProcess(ctx) => in_process_execute_view(ctx, view_id, args, None),
            Self::External { ctx, session } => {
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::View,
                        operation: view_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "view", view_id))?;
                let result = in_process_execute_view(ctx, view_id, args.clone(), Some(session));
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::View,
                        operation: view_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "view", view_id))?;
                result
            }
        }
    }

    /// Execute a command and return its result as JSON.
    /// # Errors
    ///
    /// Returns an error when the command cannot be executed.
    pub async fn execute_command(&self, command_id: &str, args: Value) -> Result<Value, String> {
        match self {
            Self::Client(client) => client_execute_command(client.clone(), command_id, args).await,
            Self::InProcess(ctx) => in_process_execute_command(ctx, command_id, args, None).await,
            Self::External { ctx, session } => {
                let result = in_process_execute_command(ctx, command_id, args, Some(session)).await;
                session
                    .check()
                    .map_err(|error| operation_auth_error(error, "command", command_id))?;
                result
            }
        }
    }

    /// Status string for the built-in `connection_status` tool. Includes
    /// server name/version (and, in-process, the host id) so a caller can
    /// confirm which instance they hit without a separate report call.
    #[must_use]
    pub fn connection_status(&self, info: &super::dispatch::ServerInfo) -> Value {
        match self {
            Self::Client(client) => {
                let status = client.connection_status().get();
                let text = match &status {
                    ConnectionStatus::Connected(addr) => format!("Connected to {addr}"),
                    ConnectionStatus::Connecting(addr) => format!("Connecting to {addr}"),
                    ConnectionStatus::Reconnecting(addr) => format!("Reconnecting to {addr}"),
                    ConnectionStatus::Idle => "Idle".to_string(),
                    ConnectionStatus::Disconnected => "Disconnected".to_string(),
                };
                json!({ "status": text, "name": info.name, "version": info.version })
            }
            Self::External { ctx, session } => json!({
                "status": if session.check().is_err() { "invalidated" } else if session.identity().is_some() { "authenticated" } else { "anonymous" },
                "name": info.name,
                "version": info.version,
                "hostId": ctx.host_id,
                "sessionId": session.id(),
                "principal": session.identity().map(|identity| &identity.principal),
                "credentialScopes": session.identity().map(|identity| &identity.scopes),
                "delegation": session.identity().map(|identity| &identity.delegation),
                "expiresAt": session.identity().and_then(|identity| identity.expires_at.duration_since(std::time::UNIX_EPOCH).ok()).map(|duration| duration.as_secs()),
            }),
            Self::InProcess(ctx) => json!({
                "status": "In-process (always connected)",
                "name": info.name,
                "version": info.version,
                "hostId": ctx.host_id,
            }),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Client-mode execution (stdio MCP path)
// ─────────────────────────────────────────────────────────────────────────────

async fn client_execute_query(
    client: Arc<MykoClient>,
    query_id: &str,
    arguments: Value,
) -> Result<SnapshotResult, String> {
    for reg in inventory::iter::<QueryRegistration> {
        if reg.query_id == query_id {
            let tx = Uuid::new_v4().to_string();
            let mut query_json = arguments_object(arguments);
            if let Some(obj) = query_json.as_object_mut() {
                obj.insert("tx".to_string(), json!(tx));
                obj.insert(
                    "createdAt".to_string(),
                    json!(chrono::Utc::now().to_rfc3339()),
                );
            }

            let wrapped = WrappedQuery {
                query: query_json,
                query_id: reg.query_id.into(),
                query_item_type: reg.query_item_type.into(),
                window: None,
            };

            let cell = client.watch_query_raw(wrapped);
            let (result_tx, result_rx) = oneshot::channel::<Arc<Vec<Value>>>();
            let result_tx = Arc::new(Mutex::new(Some(result_tx)));
            let seen_initial = Arc::new(Mutex::new(false));
            let result_tx_sub = result_tx.clone();
            let seen_initial_sub = seen_initial.clone();
            let _guard = cell.subscribe(move |signal| {
                if let hyphae::Signal::Value(items) = signal {
                    let is_followup = {
                        let mut seen = seen_initial_sub
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let was_seen = *seen;
                        *seen = true;
                        was_seen
                    };
                    if !is_followup {
                        return;
                    }
                    if let Some(tx) = take_mutex(&result_tx_sub) {
                        let _ = tx.send(Arc::clone(items));
                    }
                }
            });

            return match crate::time_limits::MCP_QUERY_TIMEOUT.run(result_rx).await {
                Ok(Ok(items)) => Ok(SnapshotResult::new(
                    &myko::operation_index::QUERY_RESULT,
                    query_id,
                    reg.query_item_type,
                    Rows::Client(items),
                )),
                Ok(Err(_)) => Err("Query channel closed".to_string()),
                Err(_) => Err("Timeout waiting for query response".to_string()),
            };
        }
    }
    Err(format!("Query not found: {query_id}"))
}

async fn client_execute_view(
    client: Arc<MykoClient>,
    view_id: &str,
    arguments: Value,
) -> Result<SnapshotResult, String> {
    for reg in inventory::iter::<ViewRegistration> {
        if reg.view_id == view_id {
            let tx = Uuid::new_v4().to_string();
            let mut view_json = arguments_object(arguments);
            if let Some(obj) = view_json.as_object_mut() {
                obj.insert("tx".to_string(), json!(tx));
                obj.insert(
                    "createdAt".to_string(),
                    json!(chrono::Utc::now().to_rfc3339()),
                );
            }

            let wrapped = WrappedView {
                view: view_json,
                view_id: reg.view_id.into(),
                view_item_type: reg.view_item_type.into(),
                window: None,
                sample_rate: None,
            };

            let cell = client.watch_view_raw(wrapped);
            let (result_tx, result_rx) = oneshot::channel::<Arc<Vec<Value>>>();
            let result_tx = Arc::new(Mutex::new(Some(result_tx)));
            let seen_initial = Arc::new(Mutex::new(false));
            let result_tx_sub = result_tx.clone();
            let seen_initial_sub = seen_initial.clone();
            let _guard = cell.subscribe(move |signal| {
                if let hyphae::Signal::Value(items) = signal {
                    let is_followup = {
                        let mut seen = seen_initial_sub
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let was_seen = *seen;
                        *seen = true;
                        was_seen
                    };
                    if !is_followup {
                        return;
                    }
                    if let Some(tx) = take_mutex(&result_tx_sub) {
                        let _ = tx.send(Arc::clone(items));
                    }
                }
            });

            return match crate::time_limits::MCP_QUERY_TIMEOUT.run(result_rx).await {
                Ok(Ok(items)) => Ok(SnapshotResult::new(
                    &myko::operation_index::VIEW_RESULT,
                    view_id,
                    reg.view_item_type,
                    Rows::Client(items),
                )),
                Ok(Err(_)) => Err("View channel closed".to_string()),
                Err(_) => Err("Timeout waiting for view response".to_string()),
            };
        }
    }
    Err(format!("View not found: {view_id}"))
}

async fn client_execute_report(
    client: Arc<MykoClient>,
    report_id: &str,
    arguments: Value,
) -> Result<Value, String> {
    for reg in inventory::iter::<ReportRegistration> {
        if reg.report_id == report_id {
            let tx = Uuid::new_v4().to_string();
            let mut report_json = arguments_object(arguments);
            if let Some(obj) = report_json.as_object_mut() {
                obj.insert("tx".to_string(), json!(tx));
            }

            let wrapped = WrappedReport {
                report: report_json,
                report_id: reg.report_id.to_string(),
            };

            let cell = client.watch_report_raw(wrapped);
            let (result_tx, result_rx) = oneshot::channel::<Value>();
            let result_tx = Arc::new(Mutex::new(Some(result_tx)));
            let _guard = cell.subscribe(move |signal| {
                if let hyphae::Signal::Value(value_opt) = signal
                    && let Some(value) = &**value_opt
                    && let Some(tx) = take_mutex(&result_tx)
                {
                    let _ = tx.send(value.clone());
                }
            });

            return match crate::time_limits::MCP_REPORT_TIMEOUT.run(result_rx).await {
                Ok(Ok(value)) => Ok(myko::operation_index::REPORT_RESULT.wrap(
                    report_id,
                    reg.output_type,
                    value,
                )),
                Ok(Err(_)) => Err("Report channel closed".to_string()),
                Err(_) => Err("Timeout waiting for report response".to_string()),
            };
        }
    }
    Err(format!("Report not found: {report_id}"))
}

async fn client_execute_command(
    client: Arc<MykoClient>,
    command_id: &str,
    arguments: Value,
) -> Result<Value, String> {
    let status = client.connection_status().get();
    if !matches!(status, ConnectionStatus::Connected(_)) {
        let (tx_connected, rx_connected) = oneshot::channel::<bool>();
        let tx_connected = Mutex::new(Some(tx_connected));
        let guard = client.connection_status().subscribe(move |signal| {
            if let hyphae::Signal::Value(status) = signal
                && let ConnectionStatus::Connected(_) = &**status
                && let Some(sender) = take_mutex(&tx_connected)
            {
                let _ = sender.send(true);
            }
        });

        let connected = crate::time_limits::MCP_CONNECT_TIMEOUT
            .run(rx_connected)
            .await
            .unwrap_or(Ok(false))
            .unwrap_or(false);
        drop(guard);

        if !connected {
            return Err("Not connected to Myko server".to_string());
        }
    }

    let tx = Uuid::new_v4().to_string();
    let mut command_json = arguments_object(arguments);
    if let Some(obj) = command_json.as_object_mut() {
        obj.insert("tx".to_string(), json!(tx));
    }

    let wrapped = WrappedCommand {
        command: command_json,
        command_id: command_id.to_string(),
    };

    let result_cell = client.send_command_raw_result(wrapped);
    let (resp_tx, resp_rx) = oneshot::channel::<Result<Value, String>>();
    let resp_tx = Arc::new(Mutex::new(Some(resp_tx)));
    let _guard = result_cell.subscribe(move |signal| {
        if let hyphae::Signal::Value(result_opt) = signal
            && let Some(result) = &**result_opt
            && let Some(sender) = take_mutex(&resp_tx)
        {
            let _ = sender.send(result.clone());
        }
    });

    match crate::time_limits::MCP_COMMAND_TIMEOUT.run(resp_rx).await {
        Ok(Ok(Ok(response))) => {
            Ok(myko::operation_index::COMMAND_RESULT.wrap(command_id, "", response))
        }
        Ok(Ok(Err(e))) => Err(e),
        _ => Err("Timeout waiting for response".to_string()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// In-process execution (HTTP/WS MCP path)
// ─────────────────────────────────────────────────────────────────────────────

fn in_process_execute_query(
    ctx: &MykoServerContext,
    query_id: &str,
    arguments: Value,
    session: Option<&AuthSession>,
) -> Result<SnapshotResult, String> {
    let registration = inventory::iter::<QueryRegistration>
        .into_iter()
        .find(|r| r.query_id == query_id)
        .ok_or_else(|| format!("Query not found: {query_id}"))?;

    let query_data = ctx
        .handler_registry
        .query(query_id)
        .ok_or_else(|| format!("Query handler not registered: {query_id}"))?;

    let mut query_json = arguments_object(arguments);
    let tx: Arc<str> = Uuid::new_v4().to_string().into();
    if let Some(obj) = query_json.as_object_mut() {
        obj.insert("tx".to_string(), json!(tx.as_ref()));
        obj.insert(
            "createdAt".to_string(),
            json!(chrono::Utc::now().to_rfc3339()),
        );
    }

    let request_context = mcp_request_context(tx, ctx.host_id, session);
    let contexts = query_contexts(
        ctx,
        &request_context,
        &query_json,
        registration.query_item_type,
    )?;
    let parsed = (query_data.parse)(query_json)
        .map_err(|e| format!("Failed to parse query {query_id}: {e}"))?;

    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for ctx in contexts {
        let ctx = Arc::new(ctx);
        let cellmap = ctx
            .checked(|| {
                (query_data.cell_factory)(
                    parsed.clone(),
                    ctx.registry.clone(),
                    request_context.clone(),
                    Some(ctx.clone()),
                )
            })
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Failed to build query cell: {e}"))?;
        items.extend(
            cellmap
                .snapshot()
                .into_iter()
                .filter(|(id, _)| seen.insert(id.clone()))
                .map(|(_, item)| item),
        );
    }

    Ok(SnapshotResult::new(
        &myko::operation_index::QUERY_RESULT,
        query_id,
        registration.query_item_type,
        Rows::Native(items),
    ))
}

fn in_process_execute_view(
    ctx: &MykoServerContext,
    view_id: &str,
    arguments: Value,
    session: Option<&AuthSession>,
) -> Result<SnapshotResult, String> {
    let registration = inventory::iter::<ViewRegistration>
        .into_iter()
        .find(|r| r.view_id == view_id)
        .ok_or_else(|| format!("View not found: {view_id}"))?;

    let view_data = ctx
        .handler_registry
        .view(view_id)
        .ok_or_else(|| format!("View handler not registered: {view_id}"))?;

    let mut view_json = arguments_object(arguments);
    let tx: Arc<str> = Uuid::new_v4().to_string().into();
    if let Some(obj) = view_json.as_object_mut() {
        obj.insert("tx".to_string(), json!(tx.as_ref()));
        obj.insert(
            "createdAt".to_string(),
            json!(chrono::Utc::now().to_rfc3339()),
        );
    }

    let request_context = mcp_request_context(tx, ctx.host_id, session);
    let placed = match ctx.span_contexts(view_id, &request_context, &view_json) {
        Some((_, contexts)) => contexts,
        None => vec![
            ctx.subscription_context(
                &request_context,
                &view_json,
                Some(registration.view_item_type),
            )
            .map_err(|e| e.to_string())?,
        ],
    };
    let parsed =
        (view_data.parse)(view_json).map_err(|e| format!("Failed to parse view {view_id}: {e}"))?;

    let parts = placed
        .into_iter()
        .map(|ctx| {
            let ctx = Arc::new(ctx);
            ctx.checked(|| {
                (view_data.cell_factory)(
                    parsed.clone(),
                    ctx.registry.clone(),
                    request_context.clone(),
                    ctx.clone(),
                )
            })
            .map_err(|e| e.to_string())?
            .map(ErasedViewMap::from)
            .map_err(|e| format!("Failed to build view cell: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // A view placed in one context reads through a merge of one part.
    let rows = ErasedViewMap::merged(parts).snapshot();
    let items = rows.into_iter().map(|(_, item)| item).collect();

    Ok(SnapshotResult::new(
        &myko::operation_index::VIEW_RESULT,
        view_id,
        registration.view_item_type,
        Rows::Native(items),
    ))
}

async fn in_process_execute_report(
    ctx: Arc<MykoServerContext>,
    report_id: &str,
    arguments: Value,
    session: Option<&AuthSession>,
) -> Result<Value, String> {
    let registration = inventory::iter::<ReportRegistration>
        .into_iter()
        .find(|r| r.report_id == report_id)
        .ok_or_else(|| format!("Report not found: {report_id}"))?;

    let report_data = ctx
        .handler_registry
        .report(report_id)
        .ok_or_else(|| format!("Report handler not registered: {report_id}"))?;

    let mut report_json = arguments_object(arguments);
    let tx: Arc<str> = Uuid::new_v4().to_string().into();
    if let Some(obj) = report_json.as_object_mut() {
        obj.insert("tx".to_string(), json!(tx.as_ref()));
    }

    let request_context = mcp_request_context(tx, ctx.host_id, session);
    let ctx = Arc::new(
        ctx.subscription_context(&request_context, &report_json, None)
            .map_err(|e| e.to_string())?,
    );
    let parsed = (report_data.parse)(report_json)
        .map_err(|e| format!("Failed to parse report {report_id}: {e}"))?;

    let cell = ctx
        .checked(|| (report_data.cell_factory)(parsed, request_context, ctx.clone()))
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Failed to build report cell: {e}"))?;

    // Subscribe to drive reactive evaluation; capture the first emission.
    let (tx_resp, rx_resp) = oneshot::channel::<Value>();
    let tx_resp = Arc::new(Mutex::new(Some(tx_resp)));
    let tx_resp_sub = tx_resp.clone();
    let _guard = cell.subscribe(move |signal| {
        if let hyphae::Signal::Value(output) = signal
            && let Some(sender) = take_mutex(&tx_resp_sub)
        {
            let _ = sender.send(output.to_value());
        }
    });

    match crate::time_limits::MCP_REPORT_TIMEOUT.run(rx_resp).await {
        Ok(Ok(value)) => Ok(myko::operation_index::REPORT_RESULT.wrap(
            report_id,
            registration.output_type,
            value,
        )),
        Ok(Err(_)) => Err("Report cell dropped before emitting".to_string()),
        Err(_) => Err("Timeout waiting for report value".to_string()),
    }
}

/// Runs a command and returns once what it wrote is on the disk.
async fn in_process_execute_command(
    ctx: &MykoServerContext,
    command_id: &str,
    arguments: Value,
    session: Option<&AuthSession>,
) -> Result<Value, String> {
    let (result, unstored) = ctx.operate(|| {
        if let Some(session) = session {
            session
                .authorize(AuthorizationRequest::Execute {
                    kind: OperationKind::Command,
                    operation: command_id,
                    arguments: &arguments,
                })
                .map_err(|error| operation_auth_error(error, "command", command_id))?;
        }
        run_in_process(ctx, command_id, arguments, session)
    });
    let (tell, told) = tokio::sync::oneshot::channel();
    unstored.when_stored(move |outcome| drop(tell.send(outcome)));
    let stored = told.await.unwrap_or_else(|_| {
        Err(NotStored::Unknown(
            "the store went away and gave no answer".to_owned(),
        ))
    });
    match (result, stored) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error.to_string()),
        (Err(first), Err(error)) => Err(format!("{first}; {error}")),
    }
}

fn run_in_process(
    ctx: &MykoServerContext,
    command_id: &str,
    arguments: Value,
    session: Option<&AuthSession>,
) -> Result<Value, String> {
    let mut command_json = arguments_object(arguments);
    let tx: Arc<str> = Uuid::new_v4().to_string().into();
    if let Some(obj) = command_json.as_object_mut() {
        obj.insert("tx".to_string(), json!(tx.as_ref()));
    }

    for registration in inventory::iter::<CommandHandlerRegistration> {
        if registration.command_id == command_id {
            let executor = (registration.factory)();
            let req = mcp_request_context(tx, ctx.host_id, session);
            let cmd_id: Arc<str> = Arc::from(command_id);
            let ctx = Arc::new(
                ctx.command_context(&req, &command_json)
                    .map_err(|e| e.to_string())?,
            );
            let cmd_ctx = CommandContext::new(cmd_id, req, ctx);
            if let Some(session) = session {
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::Command,
                        operation: command_id,
                        arguments: &command_json,
                    })
                    .map_err(|error| error.to_string())?;
            }
            return match executor.execute_from_value(command_json, cmd_ctx) {
                Ok(result) => {
                    Ok(myko::operation_index::COMMAND_RESULT.wrap(command_id, "", result))
                }
                Err(err) => Err(err.message),
            };
        }
    }

    Err(format!("Command handler not found: {command_id}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// The contexts a query snapshot reads: the one the schema's subscription
/// hook places it in, as for a websocket subscription. A query of a
/// partitioned type the hook places nowhere reads every open partition: each
/// row lives in exactly one, so the union is the query's answer. The
/// partitions are read one after another, so a row moving between two of them
/// can be seen in both; its first copy is kept.
fn query_contexts(
    ctx: &MykoServerContext,
    request: &RequestContext,
    payload: &Value,
    reads: &str,
) -> Result<Vec<MykoServerContext>, String> {
    match ctx.query_placement(request, payload, reads) {
        Ok(QueryPlacement::In(placed)) => Ok(vec![*placed]),
        Ok(QueryPlacement::Across(parts)) => Ok(parts),
        Err(error) => Err(error.to_string()),
    }
}

fn mcp_request_context(
    tx: Arc<str>,
    host_id: Uuid,
    session: Option<&AuthSession>,
) -> Arc<RequestContext> {
    let request = match session {
        Some(session) => RequestContext::from_client(tx, Arc::from(session.id()), host_id),
        None => RequestContext::internal(tx, host_id, "mcp"),
    };
    Arc::new(request.with_auth(session.cloned()))
}

fn arguments_object(arguments: Value) -> Value {
    if arguments.is_object() {
        arguments
    } else {
        json!({})
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use std::{
        sync::{Mutex, PoisonError},
        time::Duration,
    };

    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        server::{End, Operation, OperationId, StoresOperations, WhenStored},
    };

    use super::*;

    /// A store that says when a test has it say so.
    struct Slow;

    static ASKED: Mutex<Vec<WhenStored>> = Mutex::new(Vec::new());

    impl StoresOperations for Slow {
        fn ended(&self, _: OperationId, end: End, then: WhenStored) {
            if !end.wrote {
                then(Ok(()));
                return;
            }
            ASKED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(then);
        }

        fn stands(&self, _: OperationId, _: End) {}

        fn is_settled(&self) -> bool {
            true
        }
    }

    #[myko::myko_command(String)]
    pub struct WriteToSlowStore {}

    impl CommandHandler for WriteToSlowStore {
        fn execute(self, _: CommandContext) -> Result<String, CommandError> {
            let store: Arc<dyn StoresOperations> = Arc::new(Slow);
            if let Some(operation) = Operation::current() {
                operation.join(&store);
            }
            Ok("done".to_owned())
        }
    }

    #[tokio::test]
    async fn a_command_is_answered_once_the_store_has_what_it_wrote() {
        let server = crate::MykoServer::builder().build();
        let ctx = server.ctx();
        for stored in [Ok(()), Err(NotStored::Unknown("it failed".to_owned()))] {
            let command = in_process_execute_command(&ctx, "WriteToSlowStore", json!({}), None);
            tokio::pin!(command);
            let early = tokio::time::timeout(Duration::from_millis(50), &mut command).await;
            assert!(early.is_err(), "it was answered before");
            let then = ASKED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop()
                .expect("the store was asked");
            let fails = stored.is_err();
            then(stored);
            let answer = command.await;
            assert_eq!(answer.is_err(), fails, "{answer:?}");
        }
    }
}
