//! Transport-agnostic MCP JSON-RPC dispatch.
//!
//! Handles `initialize`, `tools/list`, `tools/call`, `resources/list`,
//! `resources/read`, and the relevant notifications.
//!
//! ## Code Mode: `search` + `execute`
//!
//! Rather than one MCP tool per registered query/view/report/command (which
//! scales as `N_entities × ~8 auto-ops`, blowing up the tools/list token
//! footprint the same way a large hand-rolled REST-per-endpoint MCP server
//! does — see Cloudflare's [`Code Mode`][code-mode] writeup), `tools/list`
//! advertises exactly two operational tools:
//!
//! - **`search`** — looks up operations in [`ServerInfo::operation_index`]
//!   by substring/kind, returning compact `{id, kind, args, outputType}`
//!   entries instead of a full per-operation tool + JSON Schema.
//! - **`execute`** — runs a JS function body (see [`sandbox`]) against a
//!   generated `myko.*` API bound to the *same* [`Executor`] methods the
//!   old per-operation tools called, so a script can chain several
//!   query/command calls in one round trip instead of one MCP call each.
//!
//! [`ClientFilters`] visibility/callability checks move accordingly: they
//! used to gate `tools/list`/`tools/call` per operation name; now `search`
//! filters its index by the same names, and `execute`'s sandbox re-checks
//! them per `myko.*` call the script makes (see [`sandbox::call_operation`]
//! — not public, but that's where the check lives).
//!
//! This is a breaking change from the prior one-tool-per-operation wire
//! shape — existing `ClientFilters` glob configs (`query_*`, etc.) still
//! work exactly as before since they match against the same `{kind}_{id}`
//! strings, just from a different call site.
//!
//! [code-mode]: https://blog.cloudflare.com/code-mode-mcp/
//!
//! ## Resources
//!
//! Every tool also surfaces a *schema* resource at `myko://schema/<kind>/<id>`
//! whose content is the JSON Schema for the tool's input. This predates (and
//! is orthogonal to) `search`/`execute` — it's not part of the tool-count
//! problem `search`/`execute` fixes, since resources aren't tool
//! definitions loaded into the model's context by default. Left unchanged:
//! - Resources are URI-keyed and can't carry structured arguments, but
//!   every query / view / report registration takes args.
//! - Even argument-less reads are backed by reactive cells (the data is
//!   live), so pre-loading a snapshot into context at startup would
//!   just go stale. On-demand `tools/call` is the right shape for live
//!   reads.
//!
//! Reactive query subscriptions via `resources/subscribe` are future work.
//!
//! Error responses follow the [MCP 2025-06-18 error-handling shape][spec]:
//!
//! - **Protocol Error** — JSON-RPC error response with `code: -32602` and
//!   message `"Unknown tool: …"`. Used when a tool is hidden by visibility
//!   filtering (indistinguishable on the wire from a tool that does not
//!   exist) or when required `tools/call` params are missing.
//! - **Tool Execution Error** — successful JSON-RPC response with
//!   `isError: true` content carrying a descriptive message. Used when
//!   `tools/call` arguments fail client-supplied argument constraints
//!   (the spec's "Invalid input data" category) or when tool execution
//!   raises an error downstream.
//!
//! [spec]: https://modelcontextprotocol.io/specification/2025-06-18/server/tools#error-handling

use std::sync::Arc;

use myko::{
    command::CommandRegistration, operation_index::OperationSchema, query::QueryRegistration,
    report::ReportRegistration, view::ViewRegistration,
};
use serde_json::{Value, json};

use super::{
    exec::Executor,
    filter::ClientFilters,
    sandbox,
    types::{McpError, McpRequest, McpResource, McpResponse, McpTool},
};

const CONNECTION_STATUS_TOOL: &str = "connection_status";
const SEARCH_TOOL: &str = "search";
const EXECUTE_TOOL: &str = "execute";

/// Server identity for the `initialize` response.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    /// Optional `instructions` text returned in the `initialize` response.
    /// MCP clients surface this to the model on connect; use it to teach
    /// agents how to use this server.
    pub instructions: Option<String>,
    /// Optional domain report run after execute commands. Receives bounded actual
    /// command evidence plus caller-supplied `diagnosticsContext`. Its response is
    /// separate MCP content, not editable or suppressible by the script's return.
    /// The report uses the same caller authority and client filters as script calls.
    pub execute_diagnostics_report: Option<String>,
    /// Backs the `search` tool and the `execute` sandbox's `myko.*` API
    /// surface. Built automatically from `inventory`-registered operations
    /// (see [`myko::operation_index::build_operation_index`]) — no I/O, no
    /// configuration, works for every crate's operations regardless of
    /// which crate hosts the MCP server.
    pub operation_index: Arc<Vec<OperationSchema>>,
}

impl Default for ServerInfo {
    fn default() -> Self {
        Self {
            name: "myko-mcp".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            instructions: None,
            execute_diagnostics_report: None,
            operation_index: Arc::new(myko::operation_index::build_operation_index()),
        }
    }
}

/// Dispatch one JSON-RPC request. Returns `None` for notifications that do
/// not produce a response.
pub async fn handle_request(
    request: McpRequest,
    filter: &ClientFilters,
    executor: &Executor,
    info: &ServerInfo,
) -> Option<McpResponse> {
    let id = request.id?;
    if let Err(message) = executor.check() {
        return Some(McpResponse::error(id, McpError::invalid_params(message)));
    }
    match request.method.as_str() {
        "initialize" => Some(handle_initialize(id, info)),
        "server/discover" => Some(handle_discover(id, info)),
        "ping" => Some(McpResponse::success(id, json!({}))),
        "notifications/initialized" | "notifications/cancelled" => None,
        "tools/list" => Some(handle_tools_list(id, filter)),
        "tools/call" => Some(handle_tools_call(id, request.params, filter, executor, info).await),
        "resources/list" => Some(handle_resources_list(id, filter, executor)),
        "resources/read" => Some(handle_resources_read(id, request.params, filter, executor)),
        _ => Some(McpResponse::error(
            id,
            McpError::method_not_found(&request.method),
        )),
    }
}

fn handle_discover(id: Value, info: &ServerInfo) -> McpResponse {
    let mut payload = json!({
        "resultType": "complete",
        "supportedVersions": [super::types::PROTOCOL_VERSION, super::types::LEGACY_PROTOCOL_VERSION],
        "capabilities": { "tools": {}, "resources": {} },
        "_meta": {
            "io.modelcontextprotocol/serverInfo": { "name": info.name, "version": info.version }
        },
        "ttlMs": 0,
        "cacheScope": "private"
    });
    if let Some(text) = &info.instructions
        && let Value::Object(object) = &mut payload
    {
        object.insert("instructions".to_string(), Value::String(text.clone()));
    }
    McpResponse::success(id, payload)
}

fn handle_initialize(id: Value, info: &ServerInfo) -> McpResponse {
    let mut payload = json!({
        "protocolVersion": super::types::LEGACY_PROTOCOL_VERSION,
        "capabilities": {
            "tools": {},
            "resources": {}
        },
        "serverInfo": {
            "name": info.name,
            "version": info.version,
        }
    });
    if let Some(text) = &info.instructions
        && let Value::Object(object) = &mut payload
    {
        object.insert("instructions".to_string(), Value::String(text.clone()));
    }
    McpResponse::success(id, payload)
}

fn handle_tools_list(id: Value, filter: &ClientFilters) -> McpResponse {
    let mut tools: Vec<McpTool> = Vec::new();

    if filter.meta_tool_visible(CONNECTION_STATUS_TOOL) {
        tools.push(McpTool {
            name: CONNECTION_STATUS_TOOL.to_string(),
            description: "Check the connection status to the Myko server".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        });
    }

    if filter.meta_tool_visible(SEARCH_TOOL) {
        tools.push(McpTool {
            name: SEARCH_TOOL.to_string(),
            description: "Search Myko operations or domain metadata. Use kind entity for entity and field documentation, relationship for the relationship map, or guide for application domain guides. \
                Returns compact {id, kind, args, outputType} entries — call this before \
                `execute` to find operation ids and argument shapes. Set `details: true` to \
                get wire argument names, input/output types, result wrappers, and a validated example. \
                Permission annotations are advisory preflight snapshots: live permissions and arguments \
                can change the decision. Do not retain old permission conclusions; every call is reauthorized."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive substring match against operation id/description."
                    },
                    "id": {
                        "type": "string",
                        "description": "Exact operation ID; use with kind and details for one contract."
                    },
                    "details": {
                        "type": "boolean",
                        "description": "Return one contract, call signature, example when available, and wrapper shape. Requires id and kind."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["query", "view", "report", "command", "entity", "relationship", "guide"],
                        "description": "Restrict results to one operation kind."
                    }
                },
                "required": []
            }),
        });
    }

    if filter.meta_tool_visible(EXECUTE_TOOL) {
        tools.push(McpTool {
            name: EXECUTE_TOOL.to_string(),
            description: "Run JavaScript against the Myko API. The code runs as an async \
                function body — use `await myko.query(id, args)`, `myko.view(id, args)`, \
                `myko.report(id, args)`, or `myko.command(id, args)` (ids/args from `search`), \
                and `myko.describe(kind, id)` for one operation's argument contract, \
                call example, and result wrapper. Optionally `return` a JSON-serializable value. \
                Chain multiple calls in one \
                script instead of one `execute` call per operation. Each call resolves to a \
                wrapper object, not the raw payload directly: query/view resolve to \
                {query_id|view_id, item_type, count, items} (items is the payload); \
                report resolves to {report_id, output_type, result} (result is the payload); \
                command resolves to {command_id, success, result} (result is the payload). \
                E.g. `(await myko.report('ServerStats', {})).result`, not `.serverStats`."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "outputSchema": {
                        "description": "JSON Schema for the final returned value. Validated after computation. Use code to join/filter/count, and return a compact summary. Earlier operations are not rolled back if output validation fails.",
                        "anyOf": [{"type": "object"}, {"type": "boolean"}]
                    },
                    "diagnosticsContext": {
                        "type": "object",
                        "description": "Optional domain context for automatic post-edit diagnostics (for example sessionId). Does not define expected elements; those derive from executed commands."
                    },
                    "code": {
                        "type": "string",
                        "description": "JavaScript function body to run."
                    }
                },
                "required": ["code"]
            }),
        });
    }

    McpResponse::success(id, json!({ "tools": tools }))
}

async fn handle_tools_call(
    id: Value,
    params: Option<Value>,
    filter: &ClientFilters,
    executor: &Executor,
    info: &ServerInfo,
) -> McpResponse {
    let Some(params) = params else {
        return McpResponse::error(id, McpError::invalid_params("Missing params"));
    };
    let Some(tool_name) = params
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return McpResponse::error(id, McpError::invalid_params("Missing tool name"));
    };

    // MCP Protocol Error: a hidden tool is indistinguishable on the wire from
    // a tool that doesn't exist. Code -32602 + "Unknown tool: …" matches the
    // example in the MCP 2025-06-18 spec (Tools / Error Handling). Uses
    // `meta_tool_visible` (deny-only) since "search"/"execute"/
    // "connection_status" are the only top-level tools now — see its doc
    // comment for why a positive allow list shouldn't gate them.
    if !filter.meta_tool_visible(&tool_name) {
        return McpResponse::error(
            id,
            McpError {
                code: McpError::INVALID_PARAMS,
                message: format!("Unknown tool: {tool_name}"),
                data: None,
            },
        );
    }

    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    // MCP Tool Execution Error ("Invalid input data" category): result is a
    // successful JSON-RPC response carrying `isError: true` content with the
    // descriptive constraint message — distinct from the protocol
    // error path above.
    if let Err(message) = filter.tool_callable(&tool_name, &arguments) {
        return McpResponse::success(
            id,
            json!({
                "content": [{
                    "type": "text",
                    "text": super::schema::bounded_error(message),
                }],
                "isError": true,
            }),
        );
    }

    let (result, diagnostics) =
        execute_with_diagnostics(executor, info, filter, &tool_name, &arguments).await;
    let result = result.and_then(|value| {
        if tool_name == EXECUTE_TOOL {
            super::schema::serialize_result(&value)
        } else {
            serde_json::to_string(&value).map_err(|error| error.to_string())
        }
    });

    let mut response = match result {
        Ok(data) => McpResponse::success(
            id,
            json!({
                "content": [{
                    "type": "text",
                    "text": data
                }]
            }),
        ),
        Err(message) => McpResponse::success(
            id,
            json!({
                "content": [{
                    "type": "text",
                    "text": super::schema::bounded_error(format!("Error: {message}"))
                }],
                "isError": true,
            }),
        ),
    };
    if let Some(diagnostics) = diagnostics
        && let Some(content) = response
            .result
            .as_mut()
            .and_then(|result| result.get_mut("content"))
            .and_then(Value::as_array_mut)
    {
        content.push(json!({"type": "text", "text": diagnostics}));
    }
    response
}

async fn execute_with_diagnostics(
    executor: &Executor,
    info: &ServerInfo,
    filter: &ClientFilters,
    tool_name: &str,
    arguments: &Value,
) -> (Result<Value, String>, Option<String>) {
    let trace = (tool_name == EXECUTE_TOOL && info.execute_diagnostics_report.is_some())
        .then(|| Arc::new(std::sync::Mutex::new(sandbox::CommandTrace::default())));
    let result = if let Some(trace) = &trace {
        handle_execute_traced(
            arguments,
            executor,
            filter,
            info.operation_index.clone(),
            Some(trace.clone()),
        )
        .await
    } else {
        execute_tool(executor, info, filter, tool_name, arguments.clone()).await
    };
    let diagnostics = if let (Some(trace), Some(report)) = (trace, &info.execute_diagnostics_report)
    {
        let evidence = {
            let trace = trace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (!trace.commands.is_empty() || trace.incomplete).then(|| {
                json!({
                    "commands": trace.commands,
                    "incomplete": trace.incomplete || result.is_err(),
                    "context": arguments.get("diagnosticsContext"),
                })
            })
        };
        if let Some(evidence) = evidence {
            Some(run_execute_diagnostics(executor, filter, report, evidence).await)
        } else {
            None
        }
    } else {
        None
    };
    (result, diagnostics)
}

async fn run_execute_diagnostics(
    executor: &Executor,
    filter: &ClientFilters,
    report: &str,
    arguments: Value,
) -> String {
    let result = async {
        let name = format!("report_{report}");
        if !filter.tool_visible(&name) {
            return Err("Diagnostics unavailable".to_string());
        }
        filter.tool_callable(&name, &arguments)?;
        let output = executor.execute_report(report, arguments.clone()).await?;
        executor.authorize_result("report", report, &arguments)?;
        super::schema::serialize_result(&json!({"executeDiagnostics": output}))
    }
    .await;
    result.unwrap_or_else(|message| {
        json!({"executeDiagnostics": {
            "outcome": "unverified", "error": super::schema::bounded_error(message),
        }})
        .to_string()
    })
}

async fn execute_tool(
    executor: &Executor,
    info: &ServerInfo,
    filter: &ClientFilters,
    tool_name: &str,
    args: Value,
) -> Result<Value, String> {
    match tool_name {
        CONNECTION_STATUS_TOOL => Ok(executor.connection_status(info)),
        SEARCH_TOOL => handle_search(&args, filter, &info.operation_index, executor),
        EXECUTE_TOOL => handle_execute(&args, executor, filter, info.operation_index.clone()).await,
        // Most commonly hit by a client with a cached pre-Code-Mode tool
        // name (e.g. `report_ServerStats`) from before this server
        // collapsed to search/execute — point it at the fix directly
        // rather than leaving it to guess from a bare "unknown tool".
        _ => Err(format!(
            "Unknown tool: {tool_name}. This server uses search + execute — \
             call `search` to discover operations, then `execute` to run them."
        )),
    }
}

fn handle_search(
    args: &Value,
    filter: &ClientFilters,
    index: &[OperationSchema],
    executor: &Executor,
) -> Result<Value, String> {
    if let Some(kind @ ("entity" | "relationship" | "guide")) =
        args.get("kind").and_then(Value::as_str)
    {
        if !matches!(executor, Executor::InProcess(_)) {
            return Err("Domain metadata is unavailable through this gateway".into());
        }
        return super::domain::search(
            kind,
            args.get("query").and_then(Value::as_str),
            args.get("id").and_then(Value::as_str),
            args.get("details")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            filter,
        );
    }
    let id = args.get("id").and_then(Value::as_str);
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::to_lowercase);
    let kind = args.get("kind").and_then(|v| v.as_str());

    let details = args
        .get("details")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let operations = index
        .iter()
        .filter(|op| filter.tool_visible(&format!("{}_{}", op.kind, op.id)))
        .filter(|op| executor.can_discover(&op.kind, &op.id))
        .filter(|op| kind.is_none_or(|k| op.kind == k))
        .filter(|op| id.is_none_or(|id| op.id == id))
        .filter(|op| {
            query.as_deref().is_none_or(|q| {
                op.id.to_lowercase().contains(q)
                    || op
                        .description
                        .as_deref()
                        .is_some_and(|d| d.to_lowercase().contains(q))
            })
        })
        .map(|op| {
            let mut entry = if details {
                super::contract::describe(index, filter, &op.kind, &op.id)
                    .unwrap_or_else(|_| op.describe())
            } else {
                json!(op)
            };
            if let Value::Object(fields) = &mut entry {
                fields.insert(
                    "authorization".into(),
                    executor.permission_snapshot(&op.kind, &op.id),
                );
            }
            entry
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "operations": operations,
        "permissionNotice": "Advisory snapshot only. Permissions change live; do not rely on previously gathered permission information. Preflight uses empty arguments; actual arguments may change authorization. Every execution checks current permissions. Refresh search after a denial. Discovery restrictions may hide operations."
    }))
}

async fn handle_execute(
    args: &Value,
    executor: &Executor,
    filter: &ClientFilters,
    index: Arc<Vec<OperationSchema>>,
) -> Result<Value, String> {
    handle_execute_traced(args, executor, filter, index, None).await
}

async fn handle_execute_traced(
    args: &Value,
    executor: &Executor,
    filter: &ClientFilters,
    index: Arc<Vec<OperationSchema>>,
    trace: Option<Arc<std::sync::Mutex<sandbox::CommandTrace>>>,
) -> Result<Value, String> {
    let Some(code) = args.get("code").and_then(|v| v.as_str()) else {
        return Err("Missing required `code` argument".to_string());
    };
    let output_schema = args
        .get("outputSchema")
        .map(super::schema::compile)
        .transpose()?;
    let executor = Arc::new(executor.clone());
    let value = if let Some(trace) = trace {
        sandbox::execute_traced(code, executor, filter.clone(), index, trace).await?
    } else {
        sandbox::execute(code, executor, filter.clone(), index).await?
    };
    if let Some(schema) = output_schema {
        super::schema::validate(&schema, &value)
            .map_err(|error| format!("Returned value does not match outputSchema: {error}"))?;
    }
    Ok(value)
}

fn handle_resources_list(id: Value, filter: &ClientFilters, executor: &Executor) -> McpResponse {
    let mut resources: Vec<McpResource> = Vec::new();

    for reg in inventory::iter::<QueryRegistration> {
        let tool_name = format!("query_{}", reg.query_id);
        if !filter.tool_visible(&tool_name) || !executor.can_discover("query", reg.query_id) {
            continue;
        }
        resources.push(McpResource {
            uri: format!("myko://schema/query/{}", reg.query_id),
            name: reg.query_id.to_string(),
            description: Some(format!("Query returning {} entities", reg.query_item_type)),
            mime_type: Some("application/json".to_string()),
        });
    }

    for reg in inventory::iter::<ViewRegistration> {
        let tool_name = format!("view_{}", reg.view_id);
        if !filter.tool_visible(&tool_name) || !executor.can_discover("view", reg.view_id) {
            continue;
        }
        resources.push(McpResource {
            uri: format!("myko://schema/view/{}", reg.view_id),
            name: reg.view_id.to_string(),
            description: Some(format!("View returning a list of {}", reg.view_item_type)),
            mime_type: Some("application/json".to_string()),
        });
    }

    for reg in inventory::iter::<ReportRegistration> {
        let tool_name = format!("report_{}", reg.report_id);
        if !filter.tool_visible(&tool_name) || !executor.can_discover("report", reg.report_id) {
            continue;
        }
        resources.push(McpResource {
            uri: format!("myko://schema/report/{}", reg.report_id),
            name: reg.report_id.to_string(),
            description: Some(format!("Report returning {}", reg.output_type)),
            mime_type: Some("application/json".to_string()),
        });
    }

    for reg in inventory::iter::<CommandRegistration> {
        let tool_name = format!("command_{}", reg.command_id);
        if !filter.tool_visible(&tool_name) || !executor.can_discover("command", reg.command_id) {
            continue;
        }
        resources.push(McpResource {
            uri: format!("myko://schema/command/{}", reg.command_id),
            name: format!("{} (command)", reg.command_id),
            description: Some(format!("Command returning {}", reg.result_type)),
            mime_type: Some("application/json".to_string()),
        });
    }

    for kind in ["entity", "relationship", "guide"]
        .into_iter()
        .filter(|_| matches!(executor, Executor::InProcess(_)))
    {
        if let Ok(entries) = super::domain::search(kind, None, None, false, filter)
            && let Some(entries) = entries.get("entries").and_then(Value::as_array)
        {
            for entry in entries {
                if let Some(name) = entry.get("id").and_then(Value::as_str) {
                    resources.push(McpResource {
                        uri: format!("myko://domain/{kind}/{name}"),
                        name: format!("{kind}: {name}"),
                        description: entry
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        mime_type: Some("application/json".to_string()),
                    });
                }
            }
        }
    }

    McpResponse::success(id, json!({ "resources": resources }))
}

fn handle_resources_read(
    id: Value,
    params: Option<Value>,
    filter: &ClientFilters,
    executor: &Executor,
) -> McpResponse {
    let Some(params) = params else {
        return McpResponse::error(id, McpError::invalid_params("Missing params"));
    };
    let Some(uri) = params.get("uri").and_then(|v| v.as_str()) else {
        return McpResponse::error(id, McpError::invalid_params("Missing uri"));
    };

    if let Some(path) = uri.strip_prefix("myko://domain/")
        && let Some((kind, name)) = path.split_once('/')
    {
        if !matches!(executor, Executor::InProcess(_)) {
            return McpResponse::error(id, McpError::invalid_params("Resource not accessible"));
        }
        return match super::domain::search(kind, None, Some(name), true, filter)
            .and_then(|value| super::schema::serialize_result(&value))
        {
            Ok(text) => McpResponse::success(
                id,
                json!({"contents":[{"uri":uri,"mimeType":"application/json","text":text}]}),
            ),
            Err(message) => McpResponse::error(id, McpError::invalid_params(message)),
        };
    }

    if let Some(path) = uri.strip_prefix("myko://schema/")
        && let Some((schema_type, schema_id)) = path.split_once('/')
    {
        let tool_name = format!("{schema_type}:{schema_id}");
        if !filter.tool_visible(&tool_name) || !executor.can_discover(schema_type, schema_id) {
            return McpResponse::error(
                id,
                McpError {
                    code: McpError::INVALID_PARAMS,
                    message: format!("Resource not accessible: {uri}"),
                    data: None,
                },
            );
        }
        let content = match schema_type {
            "query" => get_operation_schema("query", schema_id),
            "view" => get_operation_schema("view", schema_id),
            "report" => get_operation_schema("report", schema_id),
            "command" => get_operation_schema("command", schema_id),
            _ => None,
        };
        if let Some(content) = content {
            return McpResponse::success(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "application/json",
                        "text": content,
                    }]
                }),
            );
        }
    }

    McpResponse::error(
        id,
        McpError {
            code: McpError::INVALID_PARAMS,
            message: format!("Resource not found: {uri}"),
            data: None,
        },
    )
}

fn get_operation_schema(kind: &str, id: &str) -> Option<String> {
    myko::operation_index::build_operation_index()
        .into_iter()
        .find(|operation| operation.kind == kind && operation.id == id)
        .and_then(|operation| serde_json::to_string(&operation.input_schema()).ok())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    macro_rules! require_some {
        ($value:expr, $message:literal) => {
            match $value {
                Some(value) => value,
                None => {
                    assert!(false, $message);
                    return;
                }
            }
        };
    }

    #[myko::myko_command(String)]
    pub struct DiagnosticsEdit {
        value: String,
    }
    impl myko::command::CommandHandler for DiagnosticsEdit {
        fn execute(
            self,
            _: myko::command::CommandContext,
        ) -> Result<String, myko::command::CommandError> {
            Ok(self.value)
        }
    }

    #[myko::myko_report(Value)]
    pub struct DiagnosticsEcho {
        commands: Vec<Value>,
        incomplete: bool,
        context: Option<Value>,
    }
    impl myko::report::ReportHandler for DiagnosticsEcho {
        type Output = Value;
        fn compute(
            &self,
            _: myko::report::ReportContext,
        ) -> impl myko::hyphae::Materialize<Arc<Value>, myko::hyphae::Definite> {
            myko::hyphae::Cell::new(Arc::new(json!({"commands": self.commands, "incomplete": self.incomplete, "context": self.context}))).lock()
        }
    }

    #[tokio::test]
    async fn execute_diagnostics_use_actual_commands_even_when_return_hides_them()
    -> anyhow::Result<()> {
        let server = crate::MykoServer::builder().build();
        let executor = Executor::InProcess(Arc::new(server.ctx()));
        let info = ServerInfo {
            execute_diagnostics_report: Some("DiagnosticsEcho".into()),
            ..Default::default()
        };
        for (code, errored) in [
            (
                "await myko.command('DiagnosticsEdit', {value:'actual'}); return 'valid';",
                false,
            ),
            (
                "await myko.command('DiagnosticsEdit', {value:'actual'}); throw new Error('later');",
                true,
            ),
        ] {
            let response = handle_tools_call(json!(1), Some(json!({"name":"execute", "arguments": {"code":code, "diagnosticsContext":{"sessionId":"s"}}})), &ClientFilters::default(), &executor, &info).await;
            let body = response
                .result
                .ok_or_else(|| anyhow::anyhow!("missing result"))?;
            anyhow::ensure!((body.get("isError") == Some(&json!(true))) == errored);
            let extra: Value = serde_json::from_str(
                body.pointer("/content/1/text")
                    .unwrap_or(&Value::Null)
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing diagnostics"))?,
            )?;
            let evidence = &extra
                .pointer("/executeDiagnostics/result")
                .unwrap_or(&Value::Null);
            anyhow::ensure!(evidence.pointer("/commands/0/id") == Some(&json!("DiagnosticsEdit")));
            anyhow::ensure!(
                evidence.pointer("/commands/0/arguments/value") == Some(&json!("actual"))
            );
            anyhow::ensure!(
                evidence.pointer("/commands/0/output/result") == Some(&json!("actual"))
            );
            anyhow::ensure!(evidence.get("incomplete") == Some(&json!(errored)));
            anyhow::ensure!(evidence.pointer("/context/sessionId") == Some(&json!("s")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn hidden_diagnostics_are_unverified_and_read_only_calls_have_no_extra_content()
    -> anyhow::Result<()> {
        let server = crate::MykoServer::builder().build();
        let executor = Executor::InProcess(Arc::new(server.ctx()));
        let info = ServerInfo {
            execute_diagnostics_report: Some("DiagnosticsEcho".into()),
            ..Default::default()
        };
        let filter = ClientFilters::from_strings(None, Some("report_DiagnosticsEcho"), None, None);
        let denied = handle_tools_call(json!(1), Some(json!({"name":"execute", "arguments":{"code":"await myko.command('DiagnosticsEdit', {value:'actual'}); return true;"}})), &filter, &executor, &info).await;
        let denied = denied
            .result
            .ok_or_else(|| anyhow::anyhow!("missing result"))?;
        let diagnostics: Value = serde_json::from_str(
            denied
                .pointer("/content/1/text")
                .unwrap_or(&Value::Null)
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing diagnostics"))?,
        )?;
        anyhow::ensure!(
            diagnostics.pointer("/executeDiagnostics/outcome") == Some(&json!("unverified"))
        );
        anyhow::ensure!(diagnostics.pointer("/executeDiagnostics/result").is_none());
        let response = handle_tools_call(
            json!(1),
            Some(json!({"name":"execute", "arguments":{"code":"return 42;"}})),
            &ClientFilters::default(),
            &executor,
            &info,
        )
        .await;
        anyhow::ensure!(
            response
                .result
                .as_ref()
                .and_then(|r| r.get("content"))
                .and_then(Value::as_array)
                .map(Vec::len)
                == Some(1)
        );
        Ok(())
    }

    fn make_request(method: &str) -> McpRequest {
        McpRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(Value::Number(1.into())),
            method: method.to_string(),
            params: None,
        }
    }

    #[test]
    fn server_info_default_omits_instructions() {
        let info = ServerInfo::default();
        assert_eq!(info.instructions, None);
    }

    #[test]
    fn server_info_can_carry_instructions() {
        let info = ServerInfo {
            name: "test".into(),
            version: "0.0.0".into(),
            instructions: Some("test instructions text".into()),
            ..Default::default()
        };
        assert_eq!(info.instructions.as_deref(), Some("test instructions text"));
    }

    #[tokio::test]
    async fn initialize_returns_server_info() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo {
            name: "test".into(),
            version: "0.0.0".into(),
            instructions: None,
            ..Default::default()
        };
        // Executor is irrelevant for initialize but we need *some* executor;
        // use an in-process one wrapped around a minimal ctx is heavy here,
        // so just use a dummy MykoClient.
        let client = std::sync::Arc::new(myko::client::MykoClient::new());
        let executor = Executor::Client(client);
        let response = require_some!(
            handle_request(make_request("initialize"), &filter, &executor, &info).await,
            "initialize must produce a response"
        );
        let result = require_some!(response.result, "initialize must have a result");
        assert_eq!(result.pointer("/serverInfo/name"), Some(&json!("test")));
        assert_eq!(result.pointer("/serverInfo/version"), Some(&json!("0.0.0")));
    }

    #[tokio::test]
    async fn initialize_includes_instructions_when_set() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo {
            name: "pulse-mcp".into(),
            version: "0.2.0".into(),
            instructions: Some("teach me".into()),
            ..Default::default()
        };
        let client = std::sync::Arc::new(myko::client::MykoClient::new());
        let executor = Executor::Client(client);

        let resp = require_some!(
            handle_request(make_request("initialize"), &filter, &executor, &info).await,
            "initialize must return a response"
        );
        let result = require_some!(resp.result, "initialize must succeed");
        assert_eq!(
            result.pointer("/serverInfo/name"),
            Some(&json!("pulse-mcp"))
        );
        assert_eq!(result.pointer("/serverInfo/version"), Some(&json!("0.2.0")));
        assert_eq!(result.get("instructions"), Some(&json!("teach me")));
    }

    #[tokio::test]
    async fn initialize_omits_instructions_when_unset() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo::default();
        let client = std::sync::Arc::new(myko::client::MykoClient::new());
        let executor = Executor::Client(client);

        let resp = require_some!(
            handle_request(make_request("initialize"), &filter, &executor, &info).await,
            "response"
        );
        let result = require_some!(resp.result, "ok");
        assert!(
            result.get("instructions").is_none(),
            "instructions must be omitted when ServerInfo.instructions is None"
        );
    }

    #[tokio::test]
    async fn notifications_produce_no_response() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo::default();
        let client = std::sync::Arc::new(myko::client::MykoClient::new());
        let executor = Executor::Client(client);
        for method in [
            "notifications/initialized",
            "notifications/cancelled",
            "unknown/notification",
        ] {
            let request = require_some!(
                serde_json::from_value::<McpRequest>(json!({"jsonrpc":"2.0", "method":method}))
                    .ok(),
                "notification must deserialize without an id"
            );
            assert!(
                handle_request(request, &filter, &executor, &info)
                    .await
                    .is_none()
            );
        }
        let request = require_some!(
            serde_json::from_value::<McpRequest>(
                json!({"jsonrpc":"2.0", "id":null, "method":"tools/list"})
            )
            .ok(),
            "explicit null id must deserialize"
        );
        let response = require_some!(
            handle_request(request, &filter, &executor, &info).await,
            "an explicit null id is a request, not a notification"
        );
        assert_eq!(response.id, Value::Null);
    }

    #[tokio::test]
    async fn unknown_method_returns_error() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo::default();
        let client = std::sync::Arc::new(myko::client::MykoClient::new());
        let executor = Executor::Client(client);
        let response = require_some!(
            handle_request(make_request("unknown/method"), &filter, &executor, &info).await,
            "must produce a response"
        );
        assert!(response.error.is_some());
    }

    // ─── Code Mode: search / execute ──────────────────────────────────────

    fn make_tool_call(name: &str, arguments: Value) -> McpRequest {
        let request = McpRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(Value::Number(1.into())),
            method: "tools/call".to_string(),
            params: Some(json!({ "name": name, "arguments": arguments })),
        };
        drop(arguments);
        request
    }

    fn dummy_executor() -> Executor {
        Executor::Client(std::sync::Arc::new(myko::client::MykoClient::new()))
    }

    fn info_with_index() -> ServerInfo {
        ServerInfo {
            operation_index: Arc::new(vec![
                OperationSchema {
                    required_scopes: None,
                    id: "GetAllServers".to_string(),
                    kind: "query".to_string(),
                    description: Some("All servers".to_string()),
                    args: vec![],
                    output_type: "Server[]".to_string(),
                },
                OperationSchema {
                    required_scopes: None,
                    id: "DeleteServer".to_string(),
                    kind: "command".to_string(),
                    description: Some("Delete a server".to_string()),
                    args: vec![],
                    output_type: "DeleteServerResult".to_string(),
                },
            ]),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn tools_list_only_exposes_search_execute_and_connection_status() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo::default();
        let executor = dummy_executor();
        let resp = require_some!(
            handle_request(make_request("tools/list"), &filter, &executor, &info).await,
            "response"
        );
        let result = require_some!(resp.result, "ok");
        let tools = require_some!(result.get("tools").and_then(Value::as_array), "array")
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_string))
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            tools,
            std::collections::HashSet::from([
                CONNECTION_STATUS_TOOL.to_string(),
                SEARCH_TOOL.to_string(),
                EXECUTE_TOOL.to_string(),
            ])
        );
    }

    #[tokio::test]
    async fn search_filters_by_kind_and_query_text() {
        let filter = ClientFilters::allow_all();
        let info = info_with_index();
        let executor = dummy_executor();

        let resp = handle_request(
            make_tool_call("search", json!({ "kind": "command" })),
            &filter,
            &executor,
            &info,
        )
        .await;
        let resp = require_some!(resp, "response");
        let result = require_some!(resp.result, "ok");
        let text = require_some!(
            result.pointer("/content/0/text").and_then(Value::as_str),
            "text"
        );
        let parsed = require_some!(
            serde_json::from_str::<Value>(text).ok(),
            "valid JSON content"
        );
        let ops = require_some!(parsed.get("operations").and_then(Value::as_array), "array");
        assert_eq!(ops.len(), 1);
        assert_eq!(
            ops.first().and_then(|op| op.get("id")),
            Some(&json!("DeleteServer"))
        );
    }

    #[tokio::test]
    async fn search_respects_visibility_filter() {
        // Same glob patterns used to hide per-operation tools before Code
        // Mode still apply — just checked inside `search` now.
        let filter = ClientFilters::from_strings(None, Some("command_*"), None, None);
        let info = info_with_index();
        let executor = dummy_executor();

        let resp = handle_request(
            make_tool_call("search", json!({})),
            &filter,
            &executor,
            &info,
        )
        .await;
        let resp = require_some!(resp, "response");
        let result = require_some!(resp.result, "ok");
        let text = require_some!(
            result.pointer("/content/0/text").and_then(Value::as_str),
            "text"
        );
        let parsed = require_some!(serde_json::from_str::<Value>(text).ok(), "valid JSON");
        let operations = require_some!(
            parsed.get("operations").and_then(Value::as_array),
            "operations"
        );
        let ids: Vec<&str> = operations
            .iter()
            .filter_map(|operation| operation.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["GetAllServers"]);
    }

    #[tokio::test]
    async fn execute_runs_a_script_and_returns_its_value() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo::default();
        let executor = dummy_executor();

        let resp = handle_request(
            make_tool_call("execute", json!({ "code": "return 21 * 2;" })),
            &filter,
            &executor,
            &info,
        )
        .await;
        let resp = require_some!(resp, "response");
        let result = require_some!(resp.result, "ok");
        assert_ne!(result.get("isError"), Some(&json!(true)));
        let text = require_some!(
            result.pointer("/content/0/text").and_then(Value::as_str),
            "text"
        );
        assert_eq!(text.trim(), "42");
    }

    #[tokio::test]
    async fn connection_status_identifies_the_server_instance() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo {
            name: "pulse-ctx".into(),
            version: "1.2.3".into(),
            ..Default::default()
        };
        let executor = dummy_executor();

        let resp = handle_request(
            make_tool_call("connection_status", json!({})),
            &filter,
            &executor,
            &info,
        )
        .await;
        let resp = require_some!(resp, "response");
        let result = require_some!(resp.result, "ok");
        let text = require_some!(
            result.pointer("/content/0/text").and_then(Value::as_str),
            "text"
        );
        let parsed = require_some!(serde_json::from_str::<Value>(text).ok(), "valid JSON");
        assert_eq!(parsed.get("name"), Some(&json!("pulse-ctx")));
        assert_eq!(parsed.get("version"), Some(&json!("1.2.3")));
    }

    #[tokio::test]
    async fn execute_without_code_argument_is_a_tool_execution_error() {
        let filter = ClientFilters::allow_all();
        let info = ServerInfo::default();
        let executor = dummy_executor();

        let resp = handle_request(
            make_tool_call("execute", json!({})),
            &filter,
            &executor,
            &info,
        )
        .await;
        let resp = require_some!(resp, "response");
        let result = require_some!(resp.result, "ok");
        assert_eq!(result.get("isError"), Some(&json!(true)));
    }

    #[tokio::test]
    async fn hidden_execute_tool_is_a_protocol_error() {
        let filter = ClientFilters::from_strings(None, Some("execute"), None, None);
        let info = ServerInfo::default();
        let executor = dummy_executor();

        let resp = handle_request(
            make_tool_call("execute", json!({ "code": "return 1;" })),
            &filter,
            &executor,
            &info,
        )
        .await;
        let resp = require_some!(resp, "response");
        assert!(
            resp.error.is_some(),
            "denied tool must be a protocol error, not a tool result"
        );
    }

    #[tokio::test]
    async fn op_level_allow_list_scopes_operations_without_hiding_search_and_execute() {
        // The exact pulse-ctx upgrade scenario: an allow list written for
        // the old one-tool-per-operation wire shape (op-level patterns,
        // no explicit "search"/"execute" entry) must still expose
        // search/execute — and search/execute must still only surface and
        // allow the operations the list actually names.
        // Allows only the query, not the command — so the assertion below
        // actually exercises scoping (not just "search still works").
        let filter = ClientFilters::from_strings(Some("query_GetAllServers"), None, None, None);
        let info = info_with_index();
        let executor = dummy_executor();

        let list_resp = require_some!(
            handle_request(make_request("tools/list"), &filter, &executor, &info).await,
            "response"
        );
        let list_result = require_some!(list_resp.result, "ok");
        let tools: Vec<String> =
            require_some!(list_result.get("tools").and_then(Value::as_array), "array")
                .iter()
                .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_string))
                .collect();
        assert!(
            tools.contains(&SEARCH_TOOL.to_string()) && tools.contains(&EXECUTE_TOOL.to_string()),
            "op-level allow list must not hide search/execute, got {tools:?}"
        );

        let search_resp = handle_request(
            make_tool_call("search", json!({})),
            &filter,
            &executor,
            &info,
        )
        .await;
        let search_resp = require_some!(search_resp, "response");
        let search_result = require_some!(search_resp.result, "ok");
        let text = require_some!(
            search_result
                .pointer("/content/0/text")
                .and_then(Value::as_str),
            "text"
        );
        let parsed = require_some!(serde_json::from_str::<Value>(text).ok(), "valid JSON");
        let operations = require_some!(
            parsed.get("operations").and_then(Value::as_array),
            "operations"
        );
        let ids: Vec<&str> = operations
            .iter()
            .filter_map(|operation| operation.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(
            ids,
            vec!["GetAllServers"],
            "search must only surface the allow-listed query, not the un-listed DeleteServer command"
        );

        // execute itself is reachable (op-level allow list doesn't hide
        // it)...
        let execute_resp = handle_request(
            make_tool_call(
                "execute",
                json!({ "code": "try { await myko.command('DeleteServer', {id: 'x'}); return 'no-throw'; } catch (e) { return e.message; }" }),
            ),
            &filter,
            &executor,
            &info,
        )
        .await;
        let execute_resp = require_some!(execute_resp, "response");
        let execute_result = require_some!(execute_resp.result, "ok");
        assert_ne!(execute_result.get("isError"), Some(&json!(true)));
        let message = require_some!(
            execute_result
                .pointer("/content/0/text")
                .and_then(Value::as_str),
            "text"
        );
        // ...but the un-listed command it tries to call is still rejected
        // per-call inside the sandbox.
        assert_eq!(
            message.trim(),
            "\"Unknown operation: command_DeleteServer\""
        );
    }
}

#[cfg(test)]
mod structured_output_tests {
    use super::*;

    fn client_executor() -> Executor {
        Executor::Client(Arc::new(myko::client::MykoClient::new()))
    }

    #[tokio::test]
    async fn validates_returned_value_against_output_schema() {
        let args = json!({"code":"return {count: 'wrong'};", "outputSchema":{
            "type":"object", "properties":{"count":{"type":"integer"}}, "required":["count"]
        }});
        let result = handle_execute(
            &args,
            &client_executor(),
            &ClientFilters::allow_all(),
            Arc::new(vec![]),
        )
        .await;
        assert!(
            result
                .as_ref()
                .err()
                .is_some_and(|error| error.contains("outputSchema") && error.contains("/count"))
        );
    }

    #[tokio::test]
    async fn rejects_invalid_output_schema_before_running_code() {
        let args =
            json!({"code":"throw new Error('script ran');", "outputSchema":{"type":"invalid"}});
        let result = handle_execute(
            &args,
            &client_executor(),
            &ClientFilters::allow_all(),
            Arc::new(vec![]),
        )
        .await;
        assert!(result.as_ref().err().is_some_and(
            |error| error.contains("Invalid JSON Schema") && !error.contains("script ran")
        ));
    }

    #[tokio::test]
    async fn rejects_large_results_instead_of_returning_raw_rows() {
        let args = json!({"code":"return 'x'.repeat(65537);"});
        let result = handle_execute(
            &args,
            &client_executor(),
            &ClientFilters::allow_all(),
            Arc::new(vec![]),
        )
        .await;
        assert!(
            result
                .as_ref()
                .err()
                .is_some_and(|error| error.contains("exceeds 65536 bytes"))
        );
    }
}
