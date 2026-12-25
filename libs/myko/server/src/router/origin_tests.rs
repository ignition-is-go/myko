//! Who is served at which name, on a listener that other machines reach.
//! `tests/browser_origins.rs` holds what a test over loopback can show.
#![allow(clippy::panic_in_result_fn)]

use super::*;
use futures_util::future::BoxFuture;
use myko_auth::{
    AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use std::time::{Duration, SystemTime};
use tokio::io::AsyncReadExt as _;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

tokio::task_local! {
    pub(super) static CAME_IN_ON: IpAddr;
}

/// Knows the bearer `user`, and the caller without one when `everyone`.
struct Callers {
    everyone: bool,
    lifetime: Duration,
}
impl Authenticator for Callers {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            let known = credentials
                .bearer
                .map_or(self.everyone, |token| token == "user");
            Ok(AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: "test".into(),
                    subject: known
                        .then(|| "user".into())
                        .ok_or(AuthError::Unauthenticated)?,
                    kind: PrincipalKind::User,
                },
                client_id: None,
                scopes: vec![],
                delegation: vec![],
                claims: serde_json::Value::Null,
                expires_at: SystemTime::now()
                    .checked_add(self.lifetime)
                    .ok_or(AuthError::Unavailable)?,
            })
        })
    }
}
struct Anything;
impl Authorizer for Anything {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Listener {
    /// No provider.
    Open,
    /// No provider, through [`crate::ws_handler::WsHandler::handle_connection`].
    Handler,
    /// Everybody signs in.
    SignIn,
    /// A caller without credentials is anonymous.
    Public,
    /// A caller without credentials gets an identity all the same.
    Everyone,
    /// A service that admits with its provider, authenticates by itself and
    /// calls the handlers with what came of it.
    Service(Option<Caller>),
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Caller {
    Anonymous,
    User,
}

fn provider(listener: Listener) -> MykoAuthProvider {
    let callers = Callers {
        everyone: listener == Listener::Everyone,
        lifetime: Duration::from_mins(1),
    };
    let provider = MykoAuthProvider::new(Arc::new(callers), Arc::new(Anything));
    match listener {
        Listener::Public | Listener::Service(_) => provider.with_anonymous_access(),
        _ => provider,
    }
}

async fn serve(
    listener: Listener,
    mut stream: TcpStream,
    peer: SocketAddr,
    ctx: Arc<MykoServerContext>,
    info: Arc<ServerInfo>,
) -> TestResult {
    let access = GatewayAccess::Full;
    let provider = provider(listener);
    let caller = match listener {
        Listener::Open => return route_connection(stream, peer, ctx, info).await,
        Listener::Handler => {
            return crate::ws_handler::WsHandler::handle_connection(stream, peer, ctx).await;
        }
        Listener::SignIn | Listener::Public | Listener::Everyone => {
            return route_connection_with_auth(stream, peer, ctx, info, access, provider.into())
                .await;
        }
        Listener::Service(caller) => caller,
    };
    let bearer = match caller {
        None => None,
        Some(Caller::Anonymous) => Some(None),
        Some(Caller::User) => Some(Some("user".to_owned())),
    };
    let session = match bearer {
        Some(bearer) => Some(provider.admit(Credentials { bearer }).await?),
        None => None,
    };
    let Some(head) = read_request_head(&mut stream).await? else {
        return Ok(());
    };
    let Some(head) = admit(&mut stream, peer, &ctx, head, Some(&provider)).await? else {
        return Ok(());
    };
    if head.method == "POST" {
        mcp::http::handle_post_with_auth(stream, ctx, info, head, session).await
    } else if head.wants_event_stream() {
        mcp::http::handle_sse_with_auth(stream, ctx, head, session).await
    } else if head.path == "/myko" {
        let served = mcp::ws::handle_myko_ws_upgrade_with_access_and_auth(
            stream, peer, ctx, head, access, session,
        );
        served.await
    } else {
        mcp::ws::handle_mcp_ws_upgrade_with_auth(stream, ctx, info, head, session).await
    }
}

const UPGRADE: &str = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                       Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
const EVENTS: &str = "Accept: text/event-stream\r\n";
const JSON: &str = "Content-Type: application/json\r\n";
const USER: &str = "Authorization: Bearer user\r\n";
const WRONG: &str = "Authorization: Bearer other\r\n";

/// The ways to be served something, as a first line, headers and a body.
const GATEWAY: Request = ("GET /myko", UPGRADE, "");
const MCP_SOCKET: Request = ("GET /myko/mcp", UPGRADE, "");
const MCP_EVENTS: Request = ("GET /myko/mcp", EVENTS, "");
const MCP_CALL: Request = (
    "POST /myko/mcp",
    JSON,
    r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#,
);
const MCP_START: Request = (
    "POST /myko/mcp",
    JSON,
    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
);
type Request = (&'static str, &'static str, &'static str);

const DOTTED: &str = "store.example.com";

struct Asked {
    _client: TcpStream,
    status: String,
    serving: tokio::task::JoinHandle<TestResult>,
}

/// Ask a `listener` on the network. The connection stays open.
async fn open(
    listener: Listener,
    (line, headers, body): Request,
    more: &str,
    host: &str,
    origin: Option<&str>,
) -> TestResult<Asked> {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut client = TcpStream::connect(socket.local_addr()?).await?;
    let (stream, peer) = socket.accept().await?;
    let origins = AllowedOrigins::parse("https://listed.example.com")?;
    let server = crate::MykoServer::builder()
        .with_allowed_origins(origins)
        .build();
    let (ctx, info) = (Arc::new(server.ctx()), server.server_info());
    let origin = origin.map_or_else(String::new, |origin| format!("Origin: {origin}\r\n"));
    let length = body.len();
    let request = format!(
        "{line} HTTP/1.1\r\nHost: {host}\r\n{origin}{headers}{more}Content-Length: {length}\r\n\r\n{body}"
    );
    client.write_all(request.as_bytes()).await?;
    let serving = tokio::spawn(CAME_IN_ON.scope([192, 0, 2, 7].into(), async move {
        let _server = server;
        serve(listener, stream, peer, ctx, info).await
    }));
    let mut status = [0; 12];
    tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut status)).await??;
    let status = String::from_utf8_lossy(&status).replace("HTTP/1.1 ", "");
    Ok(Asked {
        _client: client,
        status,
        serving,
    })
}

/// The status that a page at its own origin on `host` gets.
async fn page(listener: Listener, request: Request, more: &str, host: &str) -> TestResult<String> {
    let origin = format!("http://{host}");
    let asked = open(listener, request, more, host, Some(&origin)).await?;
    asked.serving.abort();
    Ok(asked.status)
}

#[tokio::test]
async fn only_a_listener_with_sign_in_answers_a_page_under_any_name() -> TestResult {
    for (listener, more, host, expected) in [
        (Listener::SignIn, "", DOTTED, "401"),
        (Listener::SignIn, USER, DOTTED, "101"),
        (Listener::Open, "", DOTTED, "403"),
        (Listener::Open, "", "192.0.2.7", "101"),
        (Listener::Handler, "", DOTTED, "403"),
        (Listener::Handler, "", "store", "101"),
        // Without a provider nobody looks at the credentials.
        (Listener::Open, USER, DOTTED, "403"),
    ] {
        let status = page(listener, GATEWAY, more, host).await?;
        assert_eq!(status, expected, "{listener:?} {more} {host}");
    }
    Ok(())
}

#[tokio::test]
async fn a_caller_that_did_not_sign_in_is_served_only_at_a_name_no_stranger_can_point_here()
-> TestResult {
    for listener in [
        Listener::Public,
        Listener::Everyone,
        Listener::Service(None),
        Listener::Service(Some(Caller::Anonymous)),
    ] {
        for (request, served) in [
            (GATEWAY, "101"),
            (MCP_SOCKET, "101"),
            (MCP_CALL, "200"),
            (MCP_START, "200"),
            (MCP_EVENTS, "200"),
            (("GET /myko/mcp", "", ""), "200"),
        ] {
            let service = matches!(listener, Listener::Service(_));
            if service && request.1.is_empty() {
                continue;
            }
            // The router offers no events to a caller without credentials.
            if !service && request == MCP_EVENTS {
                continue;
            }
            for (host, expected) in [
                (DOTTED, "403"),
                ("192.0.2.7", served),
                ("store", served),
                ("listed.example.com", served),
            ] {
                let status = page(listener, request, "", host).await?;
                assert_eq!(status, expected, "{listener:?} {request:?} {host}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_signed_in_caller_is_served_under_any_name() -> TestResult {
    for (listener, more) in [
        (Listener::SignIn, USER),
        (Listener::Public, USER),
        (Listener::Everyone, USER),
        (Listener::Service(Some(Caller::User)), ""),
    ] {
        for (request, served) in [
            (GATEWAY, "101"),
            (MCP_SOCKET, "101"),
            (MCP_CALL, "200"),
            (MCP_START, "200"),
            (MCP_EVENTS, "200"),
        ] {
            let status = page(listener, request, more, DOTTED).await?;
            assert_eq!(status, served, "{listener:?} {request:?}");
        }
    }
    Ok(())
}

/// A page that is asked to sign in must be told so, not that it is refused.
#[tokio::test]
async fn a_listener_that_wants_a_sign_in_says_so_under_any_name() -> TestResult {
    for (listener, request, more, expected) in [
        (Listener::SignIn, GATEWAY, "", "401"),
        (Listener::SignIn, MCP_SOCKET, "", "401"),
        (Listener::SignIn, MCP_CALL, "", "401"),
        // What MCP answers before the sign-in is served to nobody in
        // particular, so the name counts.
        (Listener::SignIn, MCP_START, "", "403"),
        (Listener::Public, GATEWAY, WRONG, "401"),
        (Listener::Public, MCP_CALL, WRONG, "401"),
        (Listener::Public, MCP_START, WRONG, "401"),
    ] {
        let status = page(listener, request, more, DOTTED).await?;
        assert_eq!(status, expected, "{listener:?} {request:?} {more}");
    }
    let status = page(Listener::SignIn, MCP_START, "", "store").await?;
    assert_eq!(status, "200");
    Ok(())
}

#[tokio::test]
async fn a_program_is_served_by_any_name_without_sign_in() -> TestResult {
    let own = format!("ws://{DOTTED}");
    for listener in [Listener::Open, Listener::Handler, Listener::Public] {
        for origin in [None, Some(own.as_str()), Some("wss://proxy.example.com")] {
            let asked = open(listener, GATEWAY, "", DOTTED, origin).await?;
            asked.serving.abort();
            assert_eq!(asked.status, "101", "{listener:?} {origin:?}");
        }
    }
    let asked = open(Listener::SignIn, GATEWAY, "", DOTTED, Some(&own)).await?;
    assert_eq!(asked.status, "401");
    Ok(())
}

/// A session is fixed when a connection opens. One that ends takes the
/// connection with it, so nobody stays on as an anonymous caller.
#[tokio::test]
async fn a_session_that_expires_ends_its_connection() -> TestResult {
    let callers = Callers {
        everyone: false,
        lifetime: Duration::from_millis(500),
    };
    let provider = MykoAuthProvider::new(Arc::new(callers), Arc::new(Anything));
    let provider = Arc::new(provider.with_anonymous_access());
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut client = TcpStream::connect(socket.local_addr()?).await?;
    let (stream, peer) = socket.accept().await?;
    let server = crate::MykoServer::builder().build();
    let (ctx, info) = (Arc::new(server.ctx()), server.server_info());
    let request = format!(
        "GET /myko HTTP/1.1\r\nHost: {DOTTED}\r\nOrigin: http://{DOTTED}\r\n{UPGRADE}{USER}\r\n"
    );
    client.write_all(request.as_bytes()).await?;
    let serving = CAME_IN_ON.scope([192, 0, 2, 7].into(), async move {
        route_connection_with_auth(stream, peer, ctx, info, GatewayAccess::Full, provider).await
    });
    let reading = async {
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await?;
        Ok::<_, std::io::Error>(answer)
    };
    let both = async { tokio::join!(reading, serving) };
    let (answer, _) = tokio::time::timeout(Duration::from_secs(10), both).await?;
    assert!(answer?.starts_with(b"HTTP/1.1 101 "));
    Ok(())
}

/// A service that performs the handshake itself serves nobody whom the check
/// refuses, though it is too late for a 403 then.
#[tokio::test]
async fn a_connection_upgraded_elsewhere_ends_for_a_caller_who_did_not_sign_in() -> TestResult {
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
    for (caller, host, served) in [
        (None, DOTTED, false),
        (Some(Caller::Anonymous), DOTTED, false),
        (Some(Caller::Anonymous), "store", true),
        (Some(Caller::User), DOTTED, true),
    ] {
        let provider = provider(Listener::Service(caller));
        let bearer = (caller == Some(Caller::User)).then(|| "user".to_owned());
        let session = match caller {
            Some(_) => Some(provider.admit(Credentials { bearer }).await?),
            None => None,
        };
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(socket.local_addr()?).await?;
        let (mut stream, peer) = socket.accept().await?;
        let server = crate::MykoServer::builder().build();
        let ctx = Arc::new(server.ctx());
        let request = format!("GET /own HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\n\r\n");
        client.write_all(request.as_bytes()).await?;
        let mut serving = tokio::spawn(CAME_IN_ON.scope([192, 0, 2, 7].into(), async move {
            let head = read_request_head(&mut stream).await?.ok_or("no request")?;
            let head = admit(&mut stream, peer, &ctx, head, Some(&provider)).await?;
            let head = head.ok_or("refused too early")?;
            let socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
            let access = GatewayAccess::Full;
            crate::ws_handler::WsHandler::handle_upgraded_with_access_and_auth(
                socket, &head, peer, ctx, access, session,
            )
            .await
        }));
        let ended = tokio::time::timeout(Duration::from_millis(500), &mut serving).await;
        serving.abort();
        match ended {
            Ok(result) => {
                result??;
                assert!(!served, "{caller:?} {host}");
            }
            Err(_) => assert!(served, "{caller:?} {host}"),
        }
    }
    Ok(())
}
