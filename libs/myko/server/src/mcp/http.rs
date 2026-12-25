//! MCP HTTP transport handlers (POST + SSE) for `/myko/mcp`.

use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use myko::server::MykoServerContext;
use myko_auth::{AuthError, AuthSession, MykoAuthProvider};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::sleep,
};

use super::{
    dispatch::{self, ServerInfo},
    exec::Executor,
    filter::{
        CALLABLE_ALLOW_HEADER, CALLABLE_DENY_HEADER, ClientFilters, VISIBILITY_ALLOW_HEADER,
        VISIBILITY_DENY_HEADER,
    },
    types::{LEGACY_PROTOCOL_VERSION, McpError, McpRequest, McpResponse, PROTOCOL_VERSION},
};
use crate::router::{
    HttpRequestHead, admits, finish, has_identity, shutdown_cleanly, signed_in, write_full,
    write_status,
};

/// Cap on incoming MCP JSON-RPC body size.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// SSE keepalive comment interval.
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);

/// Handle `POST /myko/mcp`.
/// # Errors
///
/// Returns an error when the HTTP request cannot be read or its response cannot be written.
pub async fn handle_post(
    stream: TcpStream,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    head: HttpRequestHead,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    handle_post_with_auth(stream, ctx, server_info, head, None).await
}

/// Handle an MCP POST with verified caller authority.
/// # Errors
/// Returns an error when transport handling fails or authority expires.
pub async fn handle_post_with_auth(
    stream: TcpStream,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    head: HttpRequestHead,
    auth: Option<AuthSession>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tokio::select! {
        result = run_post(stream, ctx, server_info, head, auth.clone(), None) => result,
        () = super::invalidated(auth.as_ref()) => Ok(()),
    }
}

/// Admit MCP bootstrap publicly and authenticate every application request.
/// # Errors
/// Returns errors reading or writing the bounded HTTP exchange.
pub async fn handle_post_with_provider(
    stream: TcpStream,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    head: HttpRequestHead,
    provider: Arc<MykoAuthProvider>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_post(stream, ctx, server_info, head, None, Some(provider)).await
}

async fn authenticate_post(
    provider: &MykoAuthProvider,
    head: &HttpRequestHead,
    public: bool,
) -> Result<Option<AuthSession>, AuthError> {
    let credentials = crate::router::credentials_from_head(head)?;
    if credentials.bearer.is_none() && public {
        return Ok(None);
    }
    crate::time_limits::HTTP_AUTH_TIMEOUT
        .run(async {
            if let Some(server) = provider.oauth_server() {
                credentials
                    .bearer
                    .as_deref()
                    .ok_or(AuthError::Unauthenticated)
                    .and_then(|token| server.authenticate(token))
            } else if provider.protects_mcp() {
                provider.authenticate_mcp(credentials).await
            } else {
                provider.admit(credentials).await
            }
        })
        .await
        .unwrap_or(Err(AuthError::Unavailable))
        .map(Some)
}

/// Whether `session` holds a token without every scope the MCP resource requires.
pub(crate) fn lacks_required_scope(provider: &MykoAuthProvider, session: &AuthSession) -> bool {
    provider
        .mcp_oauth()
        .zip(session.identity())
        .is_some_and(|(resource, identity)| !resource.admits_scopes(&identity.scopes))
}

async fn write_insufficient_scope(
    mut stream: TcpStream,
    resource: &myko_auth::OAuthResource,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let challenge = resource.insufficient_scope_challenge();
    let body = serde_json::to_vec(&serde_json::json!({
        "error": "insufficient_scope",
        "error_description": "the access token lacks a required scope",
        "scope": resource.required_scopes().join(" "),
    }))?;
    write_full(
        &mut stream,
        403,
        "Forbidden",
        &[
            ("Content-Type", "application/json"),
            ("WWW-Authenticate", &challenge),
        ],
        &body,
    )
    .await?;
    shutdown_cleanly(stream).await;
    Ok(())
}

const fn auth_error_status(error: AuthError) -> (u16, &'static str, &'static str) {
    match error {
        AuthError::Forbidden => (403, "Forbidden", "permission_denied"),
        AuthError::Unavailable => (503, "Service Unavailable", "authentication_unavailable"),
        AuthError::Expired => (401, "Unauthorized", "credential_expired"),
        AuthError::Revoked => (401, "Unauthorized", "session_revoked"),
        AuthError::Unauthenticated => (401, "Unauthorized", "authentication_required"),
    }
}

async fn write_auth_error(
    mut stream: TcpStream,
    provider: &MykoAuthProvider,
    error: AuthError,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (status, reason, code) = auth_error_status(error);
    let challenge = provider
        .mcp_oauth()
        .map_or_else(|| "Bearer".to_string(), myko_auth::OAuthResource::challenge);
    let mut headers = vec![("Content-Type", "application/json")];
    let mut body = serde_json::Map::new();
    if status == 401 {
        headers.push(("WWW-Authenticate", &challenge));
        headers.push(("Cache-Control", "no-store"));
        if let Some(oauth) = provider.mcp_oauth() {
            body.clone_from(oauth.unauthenticated_hint());
        }
    }
    body.insert("error".into(), code.into());
    body.insert("error_description".into(), error.to_string().into());
    let body = serde_json::to_vec(&body)?;
    write_full(&mut stream, status, reason, &headers, &body).await?;
    shutdown_cleanly(stream).await;
    Ok(())
}

/// Whether the body is declared as JSON. A page cannot declare that for
/// another origin's server without asking it first, and this one never agrees.
fn is_json(head: &HttpRequestHead) -> bool {
    head.header("Content-Type").is_some_and(|value| {
        let media = value.split(';').next().unwrap_or_default().trim();
        media.eq_ignore_ascii_case("application/json")
    })
}

/// Whether to go on with a `POST`. Answers it otherwise.
async fn admits_post(
    stream: &mut TcpStream,
    ctx: &MykoServerContext,
    head: &HttpRequestHead,
    signed_in: bool,
) -> std::io::Result<bool> {
    let peer = stream.peer_addr()?;
    if !admits(stream, peer, ctx, head, signed_in).await? {
        return Ok(false);
    }
    if is_json(head) {
        return Ok(true);
    }
    write_full(
        stream,
        415,
        "Unsupported Media Type",
        &[("Content-Type", "text/plain; charset=utf-8")],
        b"Send Content-Type: application/json.\n",
    )
    .await?;
    finish(stream).await;
    Ok(false)
}

/// The body of a `POST`. Answers the request when there is none to go on with.
async fn post_body(stream: &mut TcpStream, head: &HttpRequestHead) -> Option<Vec<u8>> {
    let content_length: usize = head
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let (code, reason) = if content_length > MAX_BODY_BYTES {
        (413, "Payload Too Large")
    } else {
        match read_body(stream, head, content_length).await {
            Ok(body) => return Some(body),
            Err(error) => {
                tracing::debug!("MCP POST body read error: {error}");
                (400, "Bad Request")
            }
        }
    };
    let _ = write_status(stream, code, reason).await;
    finish(stream).await;
    None
}

async fn run_post(
    mut stream: TcpStream,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    head: HttpRequestHead,
    mut auth: Option<AuthSession>,
    provider: Option<Arc<MykoAuthProvider>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(session) = &auth {
        session.check()?;
    }
    // A provider says who asks once the body is read.
    let may_sign_in = has_identity(auth.as_ref()) || provider.is_some();
    if !admits_post(&mut stream, &ctx, &head, may_sign_in).await? {
        return Ok(());
    }
    let Some(body) = post_body(&mut stream, &head).await else {
        return Ok(());
    };

    let request = serde_json::from_slice::<McpRequest>(&body);
    if let Some(provider) = &provider {
        match authenticate_post(
            provider,
            &head,
            request.as_ref().is_ok_and(McpRequest::is_public_bootstrap),
        )
        .await
        {
            Ok(Some(session)) if lacks_required_scope(provider, &session) => {
                if let Some(resource) = provider.mcp_oauth() {
                    return write_insufficient_scope(stream, resource).await;
                }
            }
            Ok(session) => auth = session,
            Err(error) => return write_auth_error(stream, provider, error).await,
        }
        let peer = stream.peer_addr()?;
        let signed_in = signed_in(&head, auth.as_ref());
        if !admits(&mut stream, peer, &ctx, &head, signed_in).await? {
            return Ok(());
        }
    }
    let (modern, cacheable) = if let Ok(request) = &request {
        let modern = match validate_post_protocol(&head, request) {
            Ok(is_modern) => is_modern,
            Err(error) => {
                let response = McpResponse::error(request.id.clone().unwrap_or(Value::Null), error);
                return write_rpc_response(stream, 400, "Bad Request", &response).await;
            }
        };
        let cacheable = matches!(
            request.method.as_str(),
            "tools/list" | "resources/list" | "resources/read"
        );
        (modern, cacheable)
    } else {
        (false, false)
    };
    let filter = filter_from_head(&head);
    let executor = Executor::in_process(ctx, auth.clone());
    let response = match request {
        Ok(req) => tokio::select! {
            response = dispatch::handle_request(req, &filter, &executor, &server_info) => response,
            () = super::invalidated(auth.as_ref()) => {
                if let Some(provider) = &provider {return write_auth_error(stream, provider, AuthError::Unauthenticated).await;}
                return Ok(());
            }
        },
        Err(e) => Some(McpResponse::error(
            Value::Null,
            McpError::parse_error(e.to_string()),
        )),
    };

    if let Some(session) = &auth
        && let Err(error) = session.check()
    {
        if let Some(provider) = &provider {
            return write_auth_error(stream, provider, error).await;
        }
        return Err(error.into());
    }
    let Some(mut response) = response else {
        write_status(&mut stream, 202, "Accepted").await?;
        shutdown_cleanly(stream).await;
        return Ok(());
    };
    if modern {
        decorate_modern_response(&mut response, cacheable);
        if response
            .error
            .as_ref()
            .is_some_and(|error| error.code == McpError::METHOD_NOT_FOUND)
        {
            return write_rpc_response(stream, 404, "Not Found", &response).await;
        }
    }
    write_rpc_response(stream, 200, "OK", &response).await
}

fn decorate_modern_response(response: &mut McpResponse, cacheable: bool) {
    if let Some(Value::Object(result)) = &mut response.result {
        result
            .entry("resultType")
            .or_insert_with(|| Value::from("complete"));
        if cacheable {
            // Lists and resources can vary with filters and caller authority.
            result.insert("ttlMs".into(), Value::from(0));
            result.insert("cacheScope".into(), Value::from("private"));
        }
    }
}

async fn write_rpc_response(
    mut stream: TcpStream,
    status: u16,
    reason: &str,
    response: &McpResponse,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let body = serde_json::to_vec(response)?;
    let write_result = write_full(
        &mut stream,
        status,
        reason,
        &[("Content-Type", "application/json")],
        &body,
    )
    .await;
    shutdown_cleanly(stream).await;
    write_result?;
    Ok(())
}

fn validate_post_protocol(head: &HttpRequestHead, request: &McpRequest) -> Result<bool, McpError> {
    let mismatch = |message: &str| McpError {
        code: -32020,
        message: message.into(),
        data: None,
    };
    for name in ["MCP-Protocol-Version", "Mcp-Method", "Mcp-Name"] {
        if head
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .nth(1)
            .is_some()
        {
            return Err(mismatch("Duplicate MCP routing header"));
        }
    }

    let header = head.header("MCP-Protocol-Version");
    let metadata = request.protocol_version();
    if metadata.is_none()
        && matches!(
            header,
            None | Some(LEGACY_PROTOCOL_VERSION | "2025-03-26" | "2025-06-18" | "2025-11-25")
        )
        && request.method != "server/discover"
        && head.header("Mcp-Method").is_none()
        && head.header("Mcp-Name").is_none()
    {
        return Ok(false);
    }

    let version = header
        .filter(|version| metadata.and_then(Value::as_str) == Some(*version))
        .ok_or_else(|| mismatch("MCP-Protocol-Version must match request metadata"))?;
    if version != PROTOCOL_VERSION {
        return Err(McpError {
            code: -32022,
            message: "Unsupported protocol version".into(),
            data: Some(serde_json::json!({
                "supported": [PROTOCOL_VERSION, LEGACY_PROTOCOL_VERSION],
                "requested": version
            })),
        });
    }
    if head.header("Mcp-Method") != Some(request.method.as_str()) {
        return Err(mismatch("Mcp-Method must match the request method"));
    }
    let name_key = match request.method.as_str() {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return Ok(true),
    };
    let name = request
        .params
        .as_ref()
        .and_then(|params| params.get(name_key))
        .and_then(Value::as_str);
    let header_name = head.header("Mcp-Name");
    let matches = header_name
        .and_then(|value| value.strip_prefix("=?base64?")?.strip_suffix("?="))
        .map_or_else(
            || name.is_some() && header_name == name,
            |encoded| {
                STANDARD
                    .decode(encoded)
                    .ok()
                    .zip(name)
                    .is_some_and(|(bytes, name)| bytes == name.as_bytes())
            },
        );
    if !matches {
        return Err(mismatch("Mcp-Name must match the request target"));
    }
    Ok(true)
}

/// Handle `GET /myko/mcp` with `Accept: text/event-stream`.
///
/// v1: writes the SSE response head and emits a keepalive comment every
/// 15 s. No notifications are pushed yet — reactive query → MCP
/// notification wiring is future work.
/// # Errors
///
/// Returns an error when the SSE response cannot be written.
pub async fn handle_sse(
    stream: TcpStream,
    ctx: Arc<MykoServerContext>,
    head: HttpRequestHead,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    handle_sse_with_auth(stream, ctx, head, None).await
}

/// Handle an SSE connection until its authenticated session ends.
/// # Errors
/// Returns an error when transport handling fails or authority expires.
pub async fn handle_sse_with_auth(
    mut stream: TcpStream,
    ctx: Arc<MykoServerContext>,
    head: HttpRequestHead,
    auth: Option<AuthSession>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let peer = stream.peer_addr()?;
    if !admits(&mut stream, peer, &ctx, &head, has_identity(auth.as_ref())).await? {
        return Ok(());
    }
    if head.header("MCP-Protocol-Version") == Some(PROTOCOL_VERSION) {
        write_full(
            &mut stream,
            405,
            "Method Not Allowed",
            &[("Allow", "POST")],
            &[],
        )
        .await?;
        shutdown_cleanly(stream).await;
        return Ok(());
    }
    tokio::select! {
        result = run_sse(stream, auth.clone()) => result,
        () = super::invalidated(auth.as_ref()) => Ok(()),
    }
}

async fn run_sse(
    mut stream: TcpStream,
    auth: Option<AuthSession>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(session) = &auth {
        session.check()?;
    }
    let head = "HTTP/1.1 200 OK\r\n\
                Content-Type: text/event-stream\r\n\
                Cache-Control: no-cache\r\n\
                Connection: keep-alive\r\n\
                X-Accel-Buffering: no\r\n\
                \r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    loop {
        sleep(SSE_KEEPALIVE).await;
        if let Some(session) = &auth {
            session.check()?;
        }
        if stream.write_all(b": keepalive\n\n").await.is_err() {
            break;
        }
        if stream.flush().await.is_err() {
            break;
        }
    }

    Ok(())
}

/// Build a `ClientFilters` from the request headers.
#[must_use]
pub fn filter_from_head(head: &HttpRequestHead) -> ClientFilters {
    ClientFilters::from_strings(
        head.header(VISIBILITY_ALLOW_HEADER),
        head.header(VISIBILITY_DENY_HEADER),
        head.header(CALLABLE_ALLOW_HEADER),
        head.header(CALLABLE_DENY_HEADER),
    )
}

async fn read_body(
    stream: &mut TcpStream,
    head: &HttpRequestHead,
    content_length: usize,
) -> std::io::Result<Vec<u8>> {
    let mut body = head.leftover_body.clone();
    if body.len() >= content_length {
        body.truncate(content_length);
        return Ok(body);
    }

    let remaining = content_length.saturating_sub(body.len());
    body.reserve(remaining);
    let mut buf = vec![0u8; 4096.min(remaining)];
    let mut needed = remaining;
    while needed > 0 {
        let take = needed.min(buf.len());
        let Some(read_buffer) = buf.get_mut(..take) else {
            break;
        };
        let n = stream.read(read_buffer).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short body",
            ));
        }
        body.extend_from_slice(buf.get(..n).unwrap_or(&buf));
        needed = needed.saturating_sub(n);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_denial_is_not_an_authentication_challenge() {
        assert_eq!(
            auth_error_status(AuthError::Forbidden),
            (403, "Forbidden", "permission_denied")
        );
        for error in [
            AuthError::Unauthenticated,
            AuthError::Expired,
            AuthError::Revoked,
        ] {
            assert_eq!(auth_error_status(error).0, 401);
        }
        assert_eq!(auth_error_status(AuthError::Unavailable).0, 503);
    }

    fn head_with(headers: Vec<(&str, &str)>) -> HttpRequestHead {
        HttpRequestHead {
            method: "POST".to_string(),
            path: "/myko/mcp".to_string(),
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            leftover_body: Vec::new(),
        }
    }

    #[test]
    fn filter_from_head_parses_allow_and_deny() {
        let head = head_with(vec![
            (VISIBILITY_ALLOW_HEADER, "query:*"),
            (VISIBILITY_DENY_HEADER, "command:Delete*"),
        ]);
        let filter = filter_from_head(&head);
        assert!(filter.tool_visible("query:GetAllTargets"));
        assert!(!filter.tool_visible("command:DeleteThing"));
        assert!(!filter.tool_visible("report:Health"));
    }

    #[test]
    fn filter_from_head_with_no_headers_allows_all() {
        let head = head_with(vec![]);
        let filter = filter_from_head(&head);
        assert!(filter.tool_visible("anything"));
    }

    #[test]
    fn filter_from_head_parses_callable_allow() {
        let head = head_with(vec![(
            CALLABLE_ALLOW_HEADER,
            r#"{"command:RunPlaybook":{"playbook_id":["site"]}}"#,
        )]);
        let filter = filter_from_head(&head);
        assert!(
            filter
                .tool_callable(
                    "command:RunPlaybook",
                    &serde_json::json!({"playbook_id":"site"})
                )
                .is_ok()
        );
        assert!(
            filter
                .tool_callable(
                    "command:RunPlaybook",
                    &serde_json::json!({"playbook_id":"danger"})
                )
                .is_err()
        );
    }

    #[test]
    fn filter_from_head_parses_callable_deny() {
        let head = head_with(vec![(
            CALLABLE_DENY_HEADER,
            r#"{"command:Tag":{"namespace":["prod"]}}"#,
        )]);
        let filter = filter_from_head(&head);
        assert!(
            filter
                .tool_callable("command:Tag", &serde_json::json!({"namespace": "staging"}))
                .is_ok()
        );
        assert!(
            filter
                .tool_callable("command:Tag", &serde_json::json!({"namespace": "prod"}))
                .is_err()
        );
    }
}
