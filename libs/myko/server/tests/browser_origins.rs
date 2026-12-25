//! Which requests a server answers, by the page they come from. The rule
//! itself is tested beside `AllowedOrigins`; here it is met at every way in.
#![allow(clippy::panic_in_result_fn)]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use myko::server::{AllowedOrigins, MykoServerContext};
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer, Credentials,
    MykoAuthProvider, OAuthResource,
};
use myko_server::{GatewayAccess, MykoServer, mcp, router, ws_handler::WsHandler};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const LISTED: &str = "https://ui.example.com";
const FOREIGN: &str = "http://other.test:19999";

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

/// The listeners a service can have.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Listener {
    /// The server's own.
    Own,
    /// The service's, through each public function that serves a connection.
    Route,
    RouteWithAccess,
    RouteWithAuth,
    Handler,
    /// The service's, with a dispatch of its own over the handlers.
    Dispatch,
}

struct Running {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start(listener: Listener) -> TestResult<Running> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let addr = socket.local_addr()?;
    let server = Arc::new(
        MykoServer::builder()
            .with_bind_addr(addr)
            .with_allowed_origins(AllowedOrigins::parse(LISTED)?)
            .build(),
    );
    let provider = Arc::new(
        MykoAuthProvider::new(Arc::new(Policy), Arc::new(Policy)).with_oauth(OAuthResource::new(
            format!("http://{addr}"),
            vec!["https://login.example/".into()],
        )?),
    );
    let task = if listener == Listener::Own {
        drop(socket);
        tokio::spawn(async move {
            let _ = server.run_ws_loop().await;
        })
    } else {
        tokio::spawn(async move {
            while let Ok((stream, peer)) = socket.accept().await {
                let (ctx, info) = (Arc::new(server.ctx()), server.server_info());
                let provider = provider.clone();
                let access = GatewayAccess::Full;
                tokio::spawn(async move {
                    match listener {
                        Listener::Own | Listener::Route => {
                            router::route_connection(stream, peer, ctx, info).await
                        }
                        Listener::RouteWithAccess => {
                            router::route_connection_with_access(stream, peer, ctx, info, access)
                                .await
                        }
                        Listener::RouteWithAuth => {
                            router::route_connection_with_auth(
                                stream, peer, ctx, info, access, provider,
                            )
                            .await
                        }
                        Listener::Handler => WsHandler::handle_connection(stream, peer, ctx).await,
                        Listener::Dispatch => dispatch(stream, peer, ctx, info).await,
                    }
                });
            }
        })
    };
    let running = Running { addr, task };
    for _ in 0..200 {
        if TcpStream::connect(addr).await.is_ok() {
            return Ok(running);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err("the server did not start".into())
}

async fn dispatch(
    mut stream: TcpStream,
    peer: SocketAddr,
    ctx: Arc<MykoServerContext>,
    info: Arc<mcp::dispatch::ServerInfo>,
) -> TestResult {
    let Some(head) = router::read_request_head(&mut stream).await? else {
        return Ok(());
    };
    if head.method == "POST" {
        mcp::http::handle_post(stream, ctx, info, head).await
    } else if !head.is_websocket_upgrade() {
        mcp::http::handle_sse(stream, ctx, head).await
    } else if head.path == "/myko" {
        mcp::ws::handle_myko_ws_upgrade(stream, peer, ctx, head).await
    } else {
        mcp::ws::handle_mcp_ws_upgrade(stream, ctx, info, head).await
    }
}

const UPGRADE: &str = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                       Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

/// Every request a server serves, as its first line and its own headers.
fn requests() -> Vec<(&'static str, String)> {
    let post = |media: &str| format!("Content-Type: {media}\r\nContent-Length: 2\r\n");
    vec![
        ("GET /myko", UPGRADE.into()),
        ("GET /myko/mcp", UPGRADE.into()),
        ("GET /myko/mcp", "Accept: text/event-stream\r\n".into()),
        ("GET /myko/mcp", String::new()),
        ("POST /myko/mcp", post("application/json")),
        ("POST /myko/mcp", post("text/plain")),
        ("OPTIONS /myko/mcp", String::new()),
        ("GET /.well-known/oauth-protected-resource", String::new()),
        ("GET /elsewhere", String::new()),
    ]
}

/// The answer's head.
async fn ask(
    addr: SocketAddr,
    line: &str,
    headers: &str,
    host: &str,
    origin: Option<&str>,
) -> TestResult<String> {
    let mut stream = TcpStream::connect(addr).await?;
    let origin = origin.map_or_else(String::new, |origin| format!("Origin: {origin}\r\n"));
    let body = if line.starts_with("POST") { "{}" } else { "" };
    let request = format!("{line} HTTP/1.1\r\nHost: {host}\r\n{origin}{headers}\r\n{body}");
    stream.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !answer.windows(4).any(|end| end == b"\r\n\r\n") {
            if stream.read_buf(&mut answer).await? == 0 {
                break;
            }
        }
        Ok::<_, std::io::Error>(())
    })
    .await??;
    Ok(String::from_utf8(answer)?)
}

fn status(answer: &str) -> &str {
    answer.split(' ').nth(1).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_way_in_refuses_a_page_it_does_not_serve() -> TestResult {
    for listener in [
        Listener::Own,
        Listener::Route,
        Listener::RouteWithAccess,
        Listener::RouteWithAuth,
        Listener::Handler,
        Listener::Dispatch,
    ] {
        let server = start(listener).await?;
        let addr = server.addr;
        let own_host = addr.to_string();
        let own_origin = format!("http://{addr}");
        let foreign_host = format!("other.test:{}", addr.port());
        let foreign_as_own = format!("http://{foreign_host}");
        for (line, headers) in requests() {
            for (host, origin) in [
                (&own_host, Some(FOREIGN)),
                (&own_host, Some("null")),
                (&foreign_host, None),
                (&foreign_host, Some(foreign_as_own.as_str())),
            ] {
                let answer = ask(addr, line, &headers, host, origin).await?;
                assert_eq!(
                    status(&answer),
                    "403",
                    "{listener:?} {line} {host} {origin:?}"
                );
            }
            let socket_origin = format!("ws://{addr}");
            for origin in [
                None,
                Some(own_origin.as_str()),
                Some(LISTED),
                Some(&socket_origin),
            ] {
                let answer = ask(addr, line, &headers, &own_host, origin).await?;
                assert_ne!(status(&answer), "403", "{listener:?} {line} {origin:?}");
                assert!(!answer.is_empty(), "{listener:?} {line} {origin:?}");
            }
        }
        let listed_host = ask(addr, "GET /myko", UPGRADE, "ui.example.com", Some(LISTED)).await?;
        let expected = if listener == Listener::RouteWithAuth {
            "401"
        } else {
            "101"
        };
        assert_eq!(status(&listed_host), expected, "{listener:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_post_that_runs_something_declares_json() -> TestResult {
    for listener in [Listener::Route, Listener::RouteWithAuth] {
        let server = start(listener).await?;
        let host = server.addr.to_string();
        for (header, expected) in [
            ("Content-Type: application/json\r\n", "200"),
            ("Content-Type: Application/JSON; charset=utf-8\r\n", "200"),
            ("Content-Type: text/plain\r\n", "415"),
            ("Content-Type: text/plain; application/json\r\n", "415"),
            ("Content-Type: application/x-www-form-urlencoded\r\n", "415"),
            ("Content-Type: multipart/form-data\r\n", "415"),
            ("", "415"),
        ] {
            let headers = format!("{header}Content-Length: 2\r\n");
            let answer = ask(server.addr, "POST /myko/mcp", &headers, &host, None).await?;
            // The body is no request, and only a server with sign-in says so
            // with a status of its own.
            let answered = match (listener, expected) {
                (Listener::RouteWithAuth, "200") => "401",
                (_, expected) => expected,
            };
            assert_eq!(status(&answer), answered, "{listener:?} {header}");
        }
    }
    Ok(())
}

/// A client sends no frame before the handshake's answer. Bytes that came with
/// the request are not a frame of the connection it opens.
#[tokio::test]
async fn a_handshake_with_bytes_behind_it_is_refused() -> TestResult {
    let server = start(Listener::Handler).await?;
    for (behind, expected) in [("", "101"), ("\u{1}", "400"), ("GET / HTTP/1.1", "400")] {
        let mut stream = TcpStream::connect(server.addr).await?;
        let host = server.addr;
        let request = format!("GET /myko HTTP/1.1\r\nHost: {host}\r\n{UPGRADE}\r\n{behind}");
        stream.write_all(request.as_bytes()).await?;
        let mut answer = [0; 12];
        tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut answer)).await??;
        assert_eq!(status(&String::from_utf8_lossy(&answer)), expected);
    }
    Ok(())
}

/// What a server logs is the process's, so this test runs itself again too.
#[tokio::test]
async fn a_server_without_sign_in_says_once_what_it_refuses() -> TestResult {
    const CHILD: &str = "MYKO_ORIGIN_NOTICE_CHILD";
    if let Ok(case) = std::env::var(CHILD) {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .init();
        let mut builder = MykoServer::builder().with_bind_addr(([127, 0, 0, 1], 0).into());
        if case != "open" {
            let provider = MykoAuthProvider::new(Arc::new(Policy), Arc::new(Policy));
            builder = builder.with_auth_provider(Arc::new(if case == "anonymous" {
                provider.with_anonymous_access()
            } else {
                provider
            }));
        }
        let server = builder.build();
        let ended = tokio::time::timeout(Duration::from_secs(1), server.run_ws_loop()).await;
        assert!(ended.is_err());
        return Ok(());
    }
    for (case, list, told) in [
        ("open", "", 1),
        ("open", LISTED, 0),
        ("anonymous", "", 1),
        ("anonymous", LISTED, 0),
        ("signed in", "", 0),
    ] {
        let child = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "--nocapture"])
            .arg("a_server_without_sign_in_says_once_what_it_refuses")
            .env(CHILD, case)
            .env("NO_COLOR", "1")
            .env(AllowedOrigins::ENV, list)
            .kill_on_drop(true)
            .output();
        let child = tokio::time::timeout(Duration::from_secs(60), child).await??;
        assert!(child.status.success(), "{case}");
        let said = String::from_utf8(child.stderr)?;
        let notices = said
            .matches("without sign-in and MYKO_ALLOWED_ORIGINS is empty")
            .count();
        assert_eq!(notices, told, "{case} {list}: {said}");
    }
    Ok(())
}

/// The operator's list comes from the environment, which a test cannot change
/// for itself alone. So this test runs itself again.
#[tokio::test]
async fn an_operator_lists_origins_in_the_environment() -> TestResult {
    const CHILD: &str = "MYKO_ORIGIN_TEST_CHILD";
    const OPERATORS: &str = "https://operator.example.com";
    match std::env::var(CHILD).as_deref() {
        Ok("listed") => {
            let server = start(Listener::Route).await?;
            let host = server.addr.to_string();
            // The service's own list still counts.
            for origin in [OPERATORS, LISTED] {
                let answer = ask(server.addr, "GET /myko", UPGRADE, &host, Some(origin)).await?;
                assert_eq!(status(&answer), "101", "{origin}");
            }
            return Ok(());
        }
        Ok("wrong") => {
            let server = MykoServer::builder()
                .with_bind_addr(SocketAddr::from(([127, 0, 0, 1], 0)))
                .build();
            for result in [
                tokio::time::timeout(Duration::from_secs(10), server.run()).await?,
                tokio::time::timeout(Duration::from_secs(10), server.run_ws_loop()).await?,
            ] {
                let error = result.err().ok_or("the server ran")?.to_string();
                assert!(error.contains(AllowedOrigins::ENV) && error.contains("\"*\""));
            }
            assert_eq!(server.ctx().allowed_origins(), &AllowedOrigins::default());
            return Ok(());
        }
        _ => {}
    }
    for (case, list) in [("listed", OPERATORS), ("wrong", "https://ok.example.com,*")] {
        let status = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "an_operator_lists_origins_in_the_environment"])
            .env(CHILD, case)
            .env(AllowedOrigins::ENV, list)
            .kill_on_drop(true)
            .status();
        let status = tokio::time::timeout(Duration::from_secs(60), status).await??;
        assert!(status.success(), "{case}");
    }
    Ok(())
}
