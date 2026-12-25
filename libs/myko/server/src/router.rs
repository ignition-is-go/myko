//! HTTP/1.1 front-door router for the Myko server.
//!
//! Reads the HTTP request line and headers from a TCP stream, then routes
//! the connection to the appropriate handler:
//!
//! - `GET /myko` with `Upgrade: websocket` → existing WS gateway.
//! - `GET /myko/mcp` with `Upgrade: websocket` → MCP-over-WebSocket.
//! - `GET /myko/mcp` with `Accept: text/event-stream` → MCP SSE.
//! - `POST /myko/mcp` → MCP HTTP JSON-RPC.
//! - Anything else → `404 Not Found`.
//!
//! Every request passes [`admit`] first, whatever its path.
//!
//! Header parsing is bounded (8 KB) and lower-cased for lookup.

use base64::Engine as _;
use myko_auth::{AuthError, AuthSession, Credentials, MykoAuthProvider, OAuthResource};
use std::{
    fmt::Write as _,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use myko::server::{AllowedOrigins, MykoServerContext, SignIn};
use tokio::{io::AsyncWriteExt, net::TcpStream};

use crate::{GatewayAccess, mcp, mcp::dispatch::ServerInfo};

/// Cap on the header section (request line + headers).
const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Maximum number of headers to parse.
const MAX_HEADERS: usize = 64;

/// Parsed HTTP request line + headers.
#[derive(Debug, Clone)]
pub struct HttpRequestHead {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    /// Bytes following the header terminator that were already read off the
    /// socket. Will be empty for clean WS handshakes and short POSTs whose
    /// body arrived in a separate TCP segment.
    pub leftover_body: Vec<u8>,
}

impl HttpRequestHead {
    /// Case-insensitive header lookup. Returns the first matching value.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// `true` if the request is a WebSocket upgrade.
    #[must_use]
    pub fn is_websocket_upgrade(&self) -> bool {
        let upgrade = self
            .header("Upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let connection_has_upgrade = self.header("Connection").is_some_and(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
        });
        upgrade && connection_has_upgrade
    }

    /// `true` if the client wants an SSE stream.
    #[must_use]
    pub fn wants_event_stream(&self) -> bool {
        self.header("Accept").is_some_and(|v| {
            v.split(',').any(|part| {
                // Strip media-type params like `;q=0.9`.
                let media = part.split(';').next().unwrap_or("").trim();
                media.eq_ignore_ascii_case("text/event-stream")
            })
        })
    }
}

/// Let a request in when `ctx`'s server answers the page it comes from.
///
/// [`AllowedOrigins::check`] holds the rule. Every `route_connection*` and
/// every handler that takes a request does this itself, so only a service that
/// performs its own WebSocket handshake or answers other paths calls it.
///
/// `provider` is the one that will authenticate this request. Without one,
/// a page must also have opened the server by a name that no stranger can
/// point at it. A provider that admits anonymous callers counts: what it opens
/// to them is public.
///
/// Otherwise answers 403, logs why and what an operator can set, and returns
/// `None`. The caller drops the stream then.
///
/// # Errors
/// Returns an error when the socket fails.
pub async fn admit(
    stream: &mut TcpStream,
    peer: SocketAddr,
    ctx: &MykoServerContext,
    head: HttpRequestHead,
    provider: Option<&MykoAuthProvider>,
) -> std::io::Result<Option<HttpRequestHead>> {
    let admitted = admits(stream, peer, ctx, &head, provider.is_some()).await?;
    Ok(admitted.then_some(head))
}

/// [`admit`] for a caller that knows only whether the request is authenticated.
pub(crate) async fn admits(
    stream: &mut TcpStream,
    peer: SocketAddr,
    ctx: &MykoServerContext,
    head: &HttpRequestHead,
    signed_in: bool,
) -> std::io::Result<bool> {
    let headers = head
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()));
    let sign_in = if signed_in {
        SignIn::Required
    } else {
        SignIn::Absent
    };
    let local = came_in_on(stream)?;
    let Err(refusal) = ctx.allowed_origins().check(headers, local, sign_in) else {
        return Ok(true);
    };
    tracing::warn!("Refused a request from {peer}: {refusal}");
    let body = format!(
        "This server does not answer this page. Its log says why. The setting is {}.\n",
        AllowedOrigins::ENV
    );
    write_full(
        stream,
        403,
        "Forbidden",
        &[("Content-Type", "text/plain; charset=utf-8")],
        body.as_bytes(),
    )
    .await?;
    finish(stream).await;
    Ok(false)
}

/// The address of this machine that a connection came in on.
fn came_in_on(stream: &TcpStream) -> std::io::Result<IpAddr> {
    // A test connects over loopback and says here what else it stands for.
    #[cfg(test)]
    if let Ok(address) = tests::CAME_IN_ON.try_with(|address| *address) {
        return Ok(address);
    }
    Ok(stream.local_addr()?.ip())
}

/// Read and parse one HTTP request head from the socket.
///
/// Returns `Ok(None)` if the peer closed before sending a complete request.
///
/// # Errors
///
/// Returns an error when the request cannot be read or parsed.
pub async fn read_request_head(stream: &mut TcpStream) -> std::io::Result<Option<HttpRequestHead>> {
    use tokio::io::AsyncReadExt;

    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    let header_end = loop {
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP header section exceeded 8 KB",
            ));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(chunk.get(..n).unwrap_or(&chunk));

        if let Some(idx) = find_header_terminator(&buffer) {
            if idx > MAX_HEADER_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "HTTP header section exceeded 8 KB",
                ));
            }
            break idx;
        }
    };

    let mut headers_buf = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers_buf);
    let status = req
        .parse(buffer.get(..header_end).unwrap_or(&buffer))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    if !status.is_complete() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "incomplete HTTP request",
        ));
    }

    let method = req.method.unwrap_or("").to_string();
    let path = req.path.unwrap_or("").to_string();
    let headers = req
        .headers
        .iter()
        .map(|h| {
            (
                h.name.to_string(),
                String::from_utf8_lossy(h.value).into_owned(),
            )
        })
        .collect();

    let leftover_body = buffer.get(header_end..).unwrap_or_default().to_vec();

    Ok(Some(HttpRequestHead {
        method,
        path,
        headers,
        leftover_body,
    }))
}

fn find_header_terminator(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index.saturating_add(4))
}

/// Route a freshly-accepted TCP connection.
///
/// # Errors
///
/// Returns an error when the selected HTTP or WebSocket handler fails.
pub async fn route_connection(
    stream: TcpStream,
    addr: SocketAddr,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    route_connection_with_paths(stream, addr, ctx, server_info, "/myko", "/myko/mcp").await
}

/// Route a connection with an immutable inbound capability policy.
///
/// Read-only connections reject all MCP transports with HTTP 403.
/// # Errors
/// Returns an error when the selected HTTP or WebSocket handler fails.
pub async fn route_connection_with_access(
    stream: TcpStream,
    addr: SocketAddr,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    access: GatewayAccess,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    route_connection_with_paths_and_access(
        stream,
        addr,
        ctx,
        server_info,
        "/myko",
        "/myko/mcp",
        access,
    )
    .await
}

pub(crate) async fn route_connection_with_paths(
    stream: TcpStream,
    addr: SocketAddr,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    websocket_path: &str,
    mcp_path: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    route_connection_with_paths_and_access(
        stream,
        addr,
        ctx,
        server_info,
        websocket_path,
        mcp_path,
        GatewayAccess::Full,
    )
    .await
}

async fn route_connection_with_paths_and_access(
    stream: TcpStream,
    addr: SocketAddr,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    websocket_path: &str,
    mcp_path: &str,
    access: GatewayAccess,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    route_connection_with_paths_and_auth(
        stream,
        addr,
        ctx,
        server_info,
        websocket_path,
        mcp_path,
        access,
        None,
    )
    .await
}

/// Route an app-owned listener through authentication and the gateway access ceiling.
/// # Errors
/// Returns an error when transport handling fails.
pub async fn route_connection_with_auth(
    stream: TcpStream,
    addr: SocketAddr,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    access: GatewayAccess,
    provider: Arc<MykoAuthProvider>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    route_connection_with_paths_and_auth(
        stream,
        addr,
        ctx,
        server_info,
        "/myko",
        "/myko/mcp",
        access,
        Some(provider),
    )
    .await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) async fn route_connection_with_paths_and_auth(
    mut stream: TcpStream,
    addr: SocketAddr,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    websocket_path: &str,
    mcp_path: &str,
    access: GatewayAccess,
    provider: Option<Arc<MykoAuthProvider>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let head = match crate::time_limits::HTTP_HEAD_TIMEOUT
        .run(read_request_head(&mut stream))
        .await
    {
        Ok(result) => match result {
            Ok(Some(h)) => h,
            Ok(None) => return Ok(()),
            Err(e) => {
                tracing::debug!("HTTP parse error from {}: {}", addr, e);
                let _ = write_status(&mut stream, 400, "Bad Request").await;
                shutdown_cleanly(stream).await;
                return Ok(());
            }
        },
        Err(_) => return Ok(()),
    };
    let Some(head) = admit(&mut stream, addr, &ctx, head, provider.as_deref()).await? else {
        return Ok(());
    };

    tracing::trace!("router accept from {}", addr);

    let path = head.path.split('?').next().unwrap_or(&head.path);
    let _oauth_flow = provider
        .as_ref()
        .map(|provider| crate::oauth_http::install(&ctx, provider))
        .transpose()?;
    if let Some(provider) = &provider
        && crate::oauth_http::handles(provider, path)
    {
        return crate::oauth_http::handle(stream, head, provider.clone()).await;
    }

    if head.method == "GET"
        && let Some(resource) = provider
            .as_ref()
            .and_then(|provider| provider.oauth_metadata_at(path))
    {
        let body = serde_json::to_vec(&resource.metadata())?;
        write_full(
            &mut stream,
            200,
            "OK",
            &[
                ("Content-Type", "application/json"),
                ("Cache-Control", "no-store"),
                ("Access-Control-Allow-Origin", "*"),
            ],
            &body,
        )
        .await?;
        shutdown_cleanly(stream).await;
        return Ok(());
    }

    if head.method == "GET"
        && path != mcp_path
        && let Some(document) = path
            .strip_prefix(websocket_path.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|name| provider.as_ref()?.public_document(name))
    {
        let body = serde_json::to_vec(document)?;
        write_full(
            &mut stream,
            200,
            "OK",
            &[
                ("Content-Type", "application/json"),
                ("Cache-Control", "no-store"),
                ("Access-Control-Allow-Origin", "*"),
            ],
            &body,
        )
        .await?;
        shutdown_cleanly(stream).await;
        return Ok(());
    }

    if head.method == "POST"
        && path == mcp_path
        && let Some(provider) = &provider
    {
        if access == GatewayAccess::ReadOnly {
            write_status(&mut stream, 403, "Forbidden").await?;
            shutdown_cleanly(stream).await;
            return Ok(());
        }
        return mcp::http::handle_post_with_provider(
            stream,
            ctx,
            server_info,
            head,
            provider.clone(),
        )
        .await;
    }

    if head.method == "GET"
        && path == mcp_path
        && provider.is_some()
        && head.wants_event_stream()
        && !head.is_websocket_upgrade()
        && credentials_from_head(&head).is_ok_and(|credentials| credentials.bearer.is_none())
    {
        // An optional event-stream probe must not start login before a tool call.
        // No server notifications are available to an unauthenticated caller.
        let (status, reason) = if access == GatewayAccess::ReadOnly {
            (403, "Forbidden")
        } else {
            (405, "Method Not Allowed")
        };
        write_full(&mut stream, status, reason, &[("Allow", "POST")], &[]).await?;
        shutdown_cleanly(stream).await;
        return Ok(());
    }

    let auth = if path == websocket_path || path == mcp_path {
        if let Some(provider) = provider {
            let result = match credentials_from_head(&head) {
                Ok(credentials) => crate::time_limits::HTTP_AUTH_TIMEOUT
                    .run(async {
                        if path == mcp_path
                            && let Some(server) = provider.oauth_server()
                        {
                            credentials
                                .bearer
                                .as_deref()
                                .ok_or(AuthError::Unauthenticated)
                                .and_then(|token| server.authenticate(token))
                        } else if path == mcp_path && provider.protects_mcp() {
                            provider.authenticate_mcp(credentials).await
                        } else {
                            provider.admit(credentials).await
                        }
                    })
                    .await
                    .unwrap_or(Err(AuthError::Unavailable)),
                Err(error) => Err(error),
            };
            let resource = provider.mcp_oauth().filter(|_| path == mcp_path);
            let challenge =
                || resource.map_or_else(|| "Bearer".to_owned(), OAuthResource::challenge);
            let denial = match &result {
                Ok(session)
                    if resource.is_some()
                        && mcp::http::lacks_required_scope(&provider, session) =>
                {
                    Some((
                        403,
                        "Forbidden",
                        resource.map(OAuthResource::insufficient_scope_challenge),
                    ))
                }
                Ok(_) => None,
                Err(AuthError::Unavailable) => {
                    Some((503, "Service Unavailable", Some(challenge())))
                }
                Err(AuthError::Forbidden) if resource.is_some() => Some((403, "Forbidden", None)),
                Err(_) => Some((401, "Unauthorized", Some(challenge()))),
            };
            if let Some((status, reason, challenge)) = denial {
                let mut headers = vec![("Content-Length", "0")];
                if let Some(challenge) = &challenge {
                    headers.push(("WWW-Authenticate", challenge));
                }
                write_full(&mut stream, status, reason, &headers, b"").await?;
                shutdown_cleanly(stream).await;
                return Ok(());
            }
            result.ok()
        } else {
            None
        }
    } else {
        None
    };

    if access == GatewayAccess::ReadOnly && path == mcp_path {
        write_status(&mut stream, 403, "Forbidden").await?;
        shutdown_cleanly(stream).await;
        return Ok(());
    }

    match (head.method.as_str(), path) {
        ("GET", p) if p == websocket_path => {
            if !head.is_websocket_upgrade() {
                let _ = write_status(&mut stream, 426, "Upgrade Required").await;
                shutdown_cleanly(stream).await;
                return Ok(());
            }
            // The existing WS handler does its own handshake via
            // tungstenite, which requires the unmodified raw bytes. We've
            // already consumed the request, so finish the handshake here
            // and pass the upgraded stream to the WS gateway.
            handle_ws_upgrade(
                stream,
                addr,
                ctx,
                server_info,
                head,
                WsTarget::Myko,
                access,
                auth,
            )
            .await
        }
        ("GET", p) if p == mcp_path && head.is_websocket_upgrade() => {
            handle_ws_upgrade(
                stream,
                addr,
                ctx,
                server_info,
                head,
                WsTarget::Mcp,
                access,
                auth,
            )
            .await
        }
        ("GET", p) if p == mcp_path && head.wants_event_stream() => {
            mcp::http::handle_sse_with_auth(stream, ctx, head, auth).await
        }
        ("POST", p) if p == mcp_path => {
            mcp::http::handle_post_with_auth(stream, ctx, server_info, head, auth).await
        }
        ("GET", p) if p == mcp_path => {
            // No SSE accept, no WS upgrade — caller probably wants a quick
            // status check or hit the URL in a browser.
            let body = serde_json::to_vec(&serde_json::json!({
                "status": "ok",
                "endpoint": mcp_path,
                "transports": ["POST", "WebSocket", "SSE"],
            }))?;
            let result = write_full(
                &mut stream,
                200,
                "OK",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
            shutdown_cleanly(stream).await;
            result.map_err(Into::into)
        }
        _ => {
            let _ = write_status(&mut stream, 404, "Not Found").await;
            shutdown_cleanly(stream).await;
            Ok(())
        }
    }
}

enum WsTarget {
    Myko,
    Mcp,
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_upgrade(
    stream: TcpStream,
    addr: SocketAddr,
    ctx: Arc<MykoServerContext>,
    server_info: Arc<ServerInfo>,
    head: HttpRequestHead,
    target: WsTarget,
    access: GatewayAccess,
    auth: Option<AuthSession>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Reject if the client sent body bytes alongside the handshake — a
    // compliant client waits for our 101 before sending WS frames.
    if !head.leftover_body.is_empty() {
        tracing::warn!(
            "Rejecting WS upgrade from {} with {} leftover body bytes",
            addr,
            head.leftover_body.len()
        );
        let mut stream = stream;
        let _ = write_status(&mut stream, 400, "Bad Request").await;
        shutdown_cleanly(stream).await;
        return Ok(());
    }

    match target {
        WsTarget::Myko => {
            mcp::ws::handle_myko_ws_upgrade_with_access_and_auth(
                stream, addr, ctx, head, access, auth,
            )
            .await
        }
        WsTarget::Mcp => {
            mcp::ws::handle_mcp_ws_upgrade_with_auth(stream, ctx, server_info, head, auth).await
        }
    }
}

/// Write a bare `HTTP/1.1 <code> <reason>` response with no body and close.
///
/// # Errors
///
/// Returns an error when the response cannot be written.
pub async fn write_status(stream: &mut TcpStream, code: u16, reason: &str) -> std::io::Result<()> {
    write_full(stream, code, reason, &[("Content-Length", "0")], b"").await
}

/// Write a full HTTP/1.1 response with headers and body.
///
/// # Errors
///
/// Returns an error when the response cannot be written.
pub async fn write_full(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {code} {reason}\r\n");
    head.push_str("Connection: close\r\n");
    if !extra_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
    {
        let _ = write!(head, "Content-Length: {}\r\n", body.len());
    }
    for (k, v) in extra_headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

/// Close an HTTP response stream cleanly.
///
/// `TcpStream::drop` calls `close(2)`, and Linux sends a RST instead of a
/// FIN if the socket's receive buffer is non-empty (RFC-defined behavior).
/// HTTP/1.1 clients commonly hold the socket open for keep-alive or
/// pipeline a second request, so by the time we finish writing the
/// response, the kernel often has bytes we never read.
///
/// This helper:
/// 1. Shuts down the write half (sends FIN).
/// 2. Drains the read half until EOF or a short timeout, so the kernel can
///    close cleanly without RST.
pub async fn shutdown_cleanly(mut stream: TcpStream) {
    finish(&mut stream).await;
}

pub(crate) async fn finish(stream: &mut TcpStream) {
    use tokio::io::AsyncReadExt;

    let _ = stream.shutdown().await;
    let mut buf = [0u8; 1024];
    let _ = crate::time_limits::HTTP_SHUTDOWN_DRAIN_TIMEOUT
        .run(async {
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        })
        .await;
}

pub(crate) fn credentials_from_head(head: &HttpRequestHead) -> Result<Credentials, AuthError> {
    let headers: Vec<_> = head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .collect();
    if headers.len() > 1 {
        return Err(AuthError::Unauthenticated);
    }
    let mut bearer = if let Some((_, value)) = headers.first() {
        let (scheme, token) = value.split_once(' ').ok_or(AuthError::Unauthenticated)?;
        if !scheme.eq_ignore_ascii_case("Bearer")
            || token.is_empty()
            || token.chars().any(char::is_whitespace)
        {
            return Err(AuthError::Unauthenticated);
        }
        Some(token.to_string())
    } else {
        None
    };
    for (_, value) in head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-protocol"))
    {
        for protocol in value.split(',').map(str::trim) {
            if let Some(encoded) = protocol.strip_prefix("myko.bearer.") {
                if bearer.is_some() {
                    return Err(AuthError::Unauthenticated);
                }
                let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(encoded)
                    .map_err(|_| AuthError::Unauthenticated)?;
                let token = String::from_utf8(bytes).map_err(|_| AuthError::Unauthenticated)?;
                if token.is_empty() || token.chars().any(char::is_whitespace) {
                    return Err(AuthError::Unauthenticated);
                }
                bearer = Some(token);
            }
        }
    }
    Ok(Credentials { bearer })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::BoxFuture;
    use myko_auth::{AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer};
    use tokio::io::AsyncReadExt as _;

    tokio::task_local! {
        pub(super) static CAME_IN_ON: IpAddr;
    }

    struct Policy;
    impl Authenticator for Policy {
        fn authenticate(
            &self,
            _: Credentials,
        ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
            Box::pin(async { Err(AuthError::Unauthenticated) })
        }
    }
    impl Authorizer for Policy {
        fn authorize(
            &self,
            _: &AuthenticatedIdentity,
            _: AuthorizationRequest<'_>,
        ) -> Result<(), AuthError> {
            Err(AuthError::Forbidden)
        }
    }

    /// The status of a page's upgrade request to a listener on the network.
    async fn upgrade_over_network(
        signed_in: bool,
        own_handler: bool,
        host: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        let (stream, peer) = listener.accept().await?;
        let server = crate::MykoServer::builder().build();
        let (ctx, info) = (Arc::new(server.ctx()), server.server_info());
        client
            .write_all(
                format!(
                    "GET /myko HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\n\
                     Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let serving = CAME_IN_ON.scope([192, 0, 2, 7].into(), async move {
            if own_handler {
                crate::ws_handler::WsHandler::handle_connection(stream, peer, ctx).await
            } else if signed_in {
                let provider = MykoAuthProvider::new(Arc::new(Policy), Arc::new(Policy));
                let access = GatewayAccess::Full;
                route_connection_with_auth(stream, peer, ctx, info, access, provider.into()).await
            } else {
                route_connection(stream, peer, ctx, info).await
            }
        });
        let asking = async move {
            let mut status = [0; 12];
            client.read_exact(&mut status).await?;
            Ok::<_, std::io::Error>(String::from_utf8_lossy(&status).into_owned())
        };
        let (status, _) = tokio::join!(asking, serving);
        Ok(status?)
    }

    #[tokio::test]
    #[allow(clippy::panic_in_result_fn)]
    async fn only_a_listener_with_sign_in_answers_a_page_under_any_name()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        for (signed_in, own_handler, host, expected) in [
            (true, false, "store.example.com", "HTTP/1.1 401"),
            (false, false, "store.example.com", "HTTP/1.1 403"),
            (false, false, "192.0.2.7", "HTTP/1.1 101"),
            (false, true, "store.example.com", "HTTP/1.1 403"),
            (false, true, "store", "HTTP/1.1 101"),
        ] {
            let status = upgrade_over_network(signed_in, own_handler, host).await?;
            assert_eq!(status, expected, "{signed_in} {own_handler} {host}");
        }
        Ok(())
    }

    fn make_head(headers: Vec<(&str, &str)>) -> HttpRequestHead {
        HttpRequestHead {
            method: "GET".to_string(),
            path: "/myko/mcp".to_string(),
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            leftover_body: Vec::new(),
        }
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let head = make_head(vec![("Content-Type", "application/json")]);
        assert_eq!(head.header("content-type"), Some("application/json"));
        assert_eq!(head.header("CONTENT-TYPE"), Some("application/json"));
    }

    #[test]
    fn websocket_upgrade_requires_both_headers() {
        let head = make_head(vec![("Upgrade", "websocket"), ("Connection", "Upgrade")]);
        assert!(head.is_websocket_upgrade());

        let head_no_conn = make_head(vec![("Upgrade", "websocket")]);
        assert!(!head_no_conn.is_websocket_upgrade());

        let head_no_upgrade = make_head(vec![("Connection", "Upgrade")]);
        assert!(!head_no_upgrade.is_websocket_upgrade());
    }

    #[test]
    fn connection_header_accepts_lists() {
        let head = make_head(vec![
            ("Upgrade", "websocket"),
            ("Connection", "keep-alive, Upgrade"),
        ]);
        assert!(head.is_websocket_upgrade());
    }

    #[test]
    fn accept_header_detects_sse() {
        let head = make_head(vec![("Accept", "text/event-stream")]);
        assert!(head.wants_event_stream());

        let head_html = make_head(vec![("Accept", "text/html")]);
        assert!(!head_html.wants_event_stream());

        let head_mixed = make_head(vec![("Accept", "text/html, text/event-stream;q=0.9")]);
        assert!(head_mixed.wants_event_stream());
    }

    #[test]
    fn header_terminator_is_found() {
        let req = b"GET / HTTP/1.1\r\nHost: x\r\n\r\nbody";
        let idx = find_header_terminator(req);
        assert!(idx.is_some(), "terminator must be found");
        let Some(idx) = idx else {
            return;
        };
        assert_eq!(req.get(idx..), Some(b"body".as_slice()));
        assert_eq!(find_header_terminator(b"no terminator here"), None);
    }
}
