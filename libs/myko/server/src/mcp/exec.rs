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
    server::{MykoServerContext, QueryPlacement},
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

// Retained views report how far the publication has read and whether it is current.
struct ViewState {
    through: Value,
    liveness: Value,
}

pub(crate) struct SnapshotResult {
    contract: &'static myko::operation_index::ResultContract,
    id: String,
    item_type: String,
    view_state: Option<ViewState>,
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
            view_state: None,
            rows,
        }
    }

    pub(crate) fn metadata(&self) -> Value {
        self.wrap(Vec::new())
    }

    fn wrap(&self, rows: Vec<Value>) -> Value {
        let mut result = self
            .contract
            .wrap(&self.id, &self.item_type, Value::Array(rows));
        if let (Some(state), Some(fields)) = (&self.view_state, result.as_object_mut()) {
            fields.insert("through".to_string(), state.through.clone());
            fields.insert("liveness".to_string(), state.liveness.clone());
        }
        result
    }

    fn into_value(mut self) -> Value {
        let rows = match std::mem::replace(&mut self.rows, Rows::Native(Vec::new())) {
            Rows::Native(rows) => rows
                .into_iter()
                .map(|item| serde_json::to_value(&*item).unwrap_or(Value::Null))
                .collect(),
            Rows::Client(rows) => Arc::unwrap_or_clone(rows),
        };
        self.wrap(rows)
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
            Self::InProcess(ctx) => in_process_execute_report(ctx.clone(), report_id, args, None),
            Self::External { ctx, session } => {
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::Report,
                        operation: report_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "report", report_id))?;
                let result =
                    in_process_execute_report(ctx.clone(), report_id, args.clone(), Some(session));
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
            Self::InProcess(ctx) => in_process_execute_command(ctx, command_id, args, None),
            Self::External { ctx, session } => {
                session
                    .authorize(AuthorizationRequest::Execute {
                        kind: OperationKind::Command,
                        operation: command_id,
                        arguments: &args,
                    })
                    .map_err(|error| operation_auth_error(error, "command", command_id))?;
                let result = in_process_execute_command(ctx, command_id, args, Some(session));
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
    let reg = unique_registration(
        inventory::iter::<QueryRegistration>
            .into_iter()
            .filter(|reg| reg.query_id == query_id),
        "Query",
        query_id,
    )?;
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
        service_id: reg.service_id.map(Into::into),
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

    match crate::time_limits::MCP_QUERY_TIMEOUT.run(result_rx).await {
        Ok(Ok(items)) => Ok(SnapshotResult::new(
            &myko::operation_index::QUERY_RESULT,
            query_id,
            reg.query_item_type,
            Rows::Client(items),
        )),
        Ok(Err(_)) => Err("Query channel closed".to_string()),
        Err(_) => Err("Timeout waiting for query response".to_string()),
    }
}

async fn client_execute_view(
    client: Arc<MykoClient>,
    view_id: &str,
    arguments: Value,
) -> Result<SnapshotResult, String> {
    let reg = unique_registration(
        inventory::iter::<ViewRegistration>
            .into_iter()
            .filter(|reg| reg.view_id == view_id),
        "View",
        view_id,
    )?;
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
        service_id: reg.service_id.map(Into::into),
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

    match crate::time_limits::MCP_QUERY_TIMEOUT.run(result_rx).await {
        Ok(Ok(items)) => Ok(SnapshotResult::new(
            &myko::operation_index::VIEW_RESULT,
            view_id,
            reg.view_item_type,
            Rows::Client(items),
        )),
        Ok(Err(_)) => Err("View channel closed".to_string()),
        Err(_) => Err("Timeout waiting for view response".to_string()),
    }
}

async fn client_execute_report(
    client: Arc<MykoClient>,
    report_id: &str,
    arguments: Value,
) -> Result<Value, String> {
    let reg = unique_registration(
        inventory::iter::<ReportRegistration>
            .into_iter()
            .filter(|reg| reg.report_id == report_id),
        "Report",
        report_id,
    )?;
    let tx = Uuid::new_v4().to_string();
    let mut report_json = arguments_object(arguments);
    if let Some(obj) = report_json.as_object_mut() {
        obj.insert("tx".to_string(), json!(tx));
    }

    let wrapped = WrappedReport {
        service_id: reg.service_id.map(Into::into),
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

    match crate::time_limits::MCP_REPORT_TIMEOUT.run(result_rx).await {
        Ok(Ok(value)) => {
            Ok(myko::operation_index::REPORT_RESULT.wrap(report_id, reg.output_type, value))
        }
        Ok(Err(_)) => Err("Report channel closed".to_string()),
        Err(_) => Err("Timeout waiting for report response".to_string()),
    }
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
    let query_data = unique_registration(
        ctx.handler_registry
            .queries()
            .filter(|data| data.query_id.as_ref() == query_id),
        "Query",
        query_id,
    )?;
    let item_type = query_data.query_item_type.clone();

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
    let contexts = query_contexts(ctx, &request_context, &query_json, &item_type)?;
    let parsed = (query_data.parse)(query_json)
        .map_err(|e| format!("Failed to parse query {query_id}: {e}"))?;

    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for ctx in contexts {
        let ctx = Arc::new(ctx);
        let output = ctx
            .checked(|| {
                (query_data.cell_factory)(
                    parsed.clone(),
                    ctx.registry.clone(),
                    request_context.clone(),
                    Some(ctx.clone()),
                    None,
                )
            })
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Failed to build query cell: {e}"))?;
        items.extend(
            output
                .read_current()
                .map_err(|e| format!("Failed to read current query {query_id}: {e}"))?
                .into_iter()
                .filter(|(id, _)| seen.insert(id.clone()))
                .map(|(_, item)| item),
        );
    }

    Ok(SnapshotResult::new(
        &myko::operation_index::QUERY_RESULT,
        query_id,
        &item_type,
        Rows::Native(items),
    ))
}

fn in_process_execute_view(
    ctx: &MykoServerContext,
    view_id: &str,
    arguments: Value,
    session: Option<&AuthSession>,
) -> Result<SnapshotResult, String> {
    let view_data = unique_registration(
        ctx.handler_registry
            .views()
            .filter(|data| data.view_id.as_ref() == view_id),
        "View",
        view_id,
    )?;
    let item_type = view_data.view_item_type.clone();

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
    let parsed = (view_data.parse)(view_json.clone())
        .map_err(|e| format!("Failed to parse view {view_id}: {e}"))?;
    let build = |ctx: MykoServerContext| {
        let ctx = Arc::new(ctx);
        ctx.checked(|| {
            (view_data.cell_factory)(
                parsed.clone(),
                ctx.registry.clone(),
                request_context.clone(),
                ctx.clone(),
                None,
            )
        })
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Failed to build view cell: {e}"))
    };

    let (items, through, liveness) = match ctx.span_contexts(view_id, &request_context, &view_json)
    {
        Some((_, contexts)) => {
            let parts = contexts
                .into_iter()
                .map(|ctx| build(ctx).and_then(spanned_view_part))
                .collect::<Result<Vec<_>, _>>()?;
            let rows = ErasedViewMap::merged(parts).snapshot();
            (
                rows.into_iter().map(|(_, item)| item).collect(),
                Value::Null,
                current_liveness(),
            )
        }
        None => view_output_snapshot(build(
            ctx.subscription_context(&request_context, &view_json, Some(&item_type))
                .map_err(|e| e.to_string())?,
        )?),
    };

    let mut result = SnapshotResult::new(
        &myko::operation_index::VIEW_RESULT,
        view_id,
        &item_type,
        Rows::Native(items),
    );
    result.view_state = Some(ViewState { through, liveness });
    Ok(result)
}

fn view_output_snapshot(
    output: myko::view::RegisteredViewOutput,
) -> (Vec<Arc<dyn myko::item::AnyItem>>, Value, Value) {
    match output {
        myko::view::RegisteredViewOutput::LocalMap(cellmap) => {
            let items = cellmap
                .snapshot()
                .into_iter()
                .map(|(_, item)| item)
                .collect();
            (items, Value::Null, current_liveness())
        }
        myko::view::RegisteredViewOutput::RetainedPublication(publication) => {
            let snapshot = publication.current();
            let items = snapshot.value.unwrap_or_default().into_values().collect();
            (
                items,
                serde_json::to_value(snapshot.through).unwrap_or(Value::Null),
                serde_json::to_value(&snapshot.liveness).unwrap_or(Value::Null),
            )
        }
    }
}

fn current_liveness() -> Value {
    serde_json::to_value(myko_federation::SubscriptionLiveness::Current).unwrap_or(Value::Null)
}

/// One partition's rows of a view a schema spans. A span merges local maps;
/// a retained publication carries its own cursor and cannot join one.
fn spanned_view_part(output: myko::view::RegisteredViewOutput) -> Result<ErasedViewMap, String> {
    match output {
        myko::view::RegisteredViewOutput::LocalMap(cellmap) => Ok(ErasedViewMap::from(cellmap)),
        myko::view::RegisteredViewOutput::RetainedPublication(_) => {
            Err("a retained view cannot be merged across partitions".to_owned())
        }
    }
}

fn in_process_execute_report(
    ctx: Arc<MykoServerContext>,
    report_id: &str,
    arguments: Value,
    session: Option<&AuthSession>,
) -> Result<Value, String> {
    let report_data = unique_registration(
        ctx.handler_registry
            .reports()
            .filter(|data| data.report_id.as_ref() == report_id),
        "Report",
        report_id,
    )?;
    let output_type = report_data.output_type;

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
        .checked(|| (report_data.cell_factory)(parsed, request_context, ctx.clone(), None))
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Failed to build report cell: {e}"))?;

    let value = cell.read_current()?.to_value();
    Ok(myko::operation_index::REPORT_RESULT.wrap(report_id, output_type, value))
}

fn in_process_execute_command(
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
    let mut request = match session {
        Some(session) => RequestContext::from_client(tx, Arc::from(session.id()), host_id),
        None => RequestContext::internal(tx, host_id, "mcp"),
    };
    request.auth = session.cloned();
    Arc::new(request)
}

fn arguments_object(arguments: Value) -> Value {
    if arguments.is_object() {
        arguments
    } else {
        json!({})
    }
}

fn unique_registration<T>(
    candidates: impl IntoIterator<Item = T>,
    kind: &str,
    id: &str,
) -> Result<T, String> {
    let mut candidates = candidates.into_iter();
    let registration = candidates
        .next()
        .ok_or_else(|| format!("{kind} not found: {id}"))?;
    if candidates.next().is_some() {
        return Err(format!("{kind} name is ambiguous across services: {id}"));
    }
    Ok(registration)
}

#[cfg(test)]
mod tests {
    use std::{any::Any, collections::BTreeMap, sync::Arc};

    use hyphae::CellMap;
    use myko::{common::with_id::WithId, item::AnyItem};

    use super::*;

    #[derive(Clone, Debug, PartialEq, serde::Serialize)]
    struct TestItem {
        id: Arc<str>,
        value: u32,
    }

    impl WithId for TestItem {
        fn id(&self) -> Arc<str> {
            Arc::clone(&self.id)
        }
    }

    impl AnyItem for TestItem {
        fn as_any(&self) -> &dyn Any {
            self
        }

        fn entity_type(&self) -> &'static str {
            "McpViewOutputTestItem"
        }

        fn equals(&self, other: &dyn AnyItem) -> bool {
            other.as_any().downcast_ref::<Self>() == Some(self)
        }
    }

    fn row_values(rows: &[Arc<dyn AnyItem>]) -> Vec<Value> {
        rows.iter()
            .map(|row| serde_json::to_value(&**row).unwrap_or(Value::Null))
            .collect()
    }

    fn item(id: &str, value: u32) -> Arc<dyn AnyItem> {
        Arc::new(TestItem {
            id: id.into(),
            value,
        })
    }

    #[test]
    fn mcp_local_view_output_uses_typed_current_liveness_schema() {
        let rows = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        rows.insert("local".into(), item("local", 1));
        let output = myko::view::RegisteredViewOutput::LocalMap(rows.lock());

        let (items, through, liveness) = view_output_snapshot(output);

        assert_eq!(row_values(&items), vec![json!({"id": "local", "value": 1})]);
        assert_eq!(through, Value::Null);
        assert_eq!(
            liveness,
            serde_json::to_value(myko_federation::SubscriptionLiveness::Current)
                .unwrap_or(Value::Null)
        );
    }

    #[test]
    fn mcp_retained_view_output_preserves_rows_cursor_and_liveness() {
        let retained_rows = BTreeMap::from([(Arc::from("retained"), item("retained", 7))]);
        let (_writer, publication) =
            myko_federation::live_subscription(myko_federation::LiveSubscriptionState {
                value: Some(retained_rows),
                through: Some(myko_federation::LogPosition::new(9)),
                liveness: myko_federation::SubscriptionLiveness::Resynchronizing {
                    reason: "waiting for parent".to_owned(),
                },
            });
        let output = myko::view::RegisteredViewOutput::RetainedPublication(publication);

        let (items, through, liveness) = view_output_snapshot(output);

        assert_eq!(
            row_values(&items),
            vec![json!({"id": "retained", "value": 7})]
        );
        assert_eq!(through, json!(9));
        assert_eq!(
            liveness,
            json!({"resynchronizing": {"reason": "waiting for parent"}})
        );
    }

    #[test]
    fn unqualified_names_require_exactly_one_registration() {
        assert_eq!(unique_registration(["left"], "Query", "Rows"), Ok("left"));
        assert_eq!(
            unique_registration(["left", "right"], "Query", "Rows"),
            Err("Query name is ambiguous across services: Rows".to_owned()),
        );
        assert_eq!(
            unique_registration(Vec::<()>::new(), "Report", "Label"),
            Err("Report not found: Label".to_owned()),
        );
    }
}
