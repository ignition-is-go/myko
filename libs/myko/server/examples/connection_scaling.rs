//! Measures what a server pays for each extra connection of one principal.
//!
//! `SCALE_CONNECTIONS` WebSocket connections authenticate as the same
//! principal and subscribe to the same `SCALE_GROUPS` reports over
//! `SCALE_ROWS` rows. Each report reads one nested query whose predicate scans
//! every row, so an unshared build costs `SCALE_ROWS` predicate calls per
//! report. One JSON line reports the live cache entries, the resident set and
//! the time until the slowest connection holds every first snapshot.
//!
//! Run one process per sample, because the resident set never shrinks:
//! `SCALE_CONNECTIONS=8 cargo run --release -p myko-server --example connection_scaling`
//!
//! `SCALE_AUTH=0` serves the same load without an auth provider.

use std::{
    env,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use myko::{
    hyphae::{Definite, MapExt, Materialize},
    prelude::*,
    report::{ReportContext, ReportHandler},
    wire::{MykoMessage, WrappedReport},
};
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer, Credentials,
    MykoAuthProvider, Principal, PrincipalKind,
};
use myko_server::{
    GatewayAccess, MykoServer, NullPersister,
    router::{route_connection, route_connection_with_auth},
};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

type AnyResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[myko_item]
pub struct ScaleRow {
    pub group: u32,
    pub value: u32,
}

#[myko_query(ScaleRow)]
pub struct ScaleRowsInGroup {
    pub group: u32,
}

impl myko::query::QueryHandler for ScaleRowsInGroup {
    fn test_entity(ctx: myko::query::QueryTestContext<Self>) -> bool {
        ctx.item.group == ctx.query.group
    }
}

#[myko_report(usize)]
pub struct ScaleGroupSize {
    pub group: u32,
}

impl ReportHandler for ScaleGroupSize {
    type Output = usize;

    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<usize>, Definite> {
        ctx.query_map(ScaleRowsInGroup { group: self.group })
            .len()
            .map(|size| Arc::new(*size))
    }
}

struct OnePrincipal;

impl Authenticator for OnePrincipal {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            credentials.bearer.ok_or(AuthError::Unauthenticated)?;
            Ok(AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: "scale".into(),
                    subject: "operator".into(),
                    kind: PrincipalKind::User,
                },
                client_id: None,
                scopes: Vec::new(),
                delegation: Vec::new(),
                claims: serde_json::Value::Null,
                expires_at: SystemTime::UNIX_EPOCH
                    .checked_add(Duration::from_secs(u32::MAX.into()))
                    .ok_or(AuthError::Unavailable)?,
            })
        })
    }
}

struct AllowAll;

impl Authorizer for AllowAll {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
}

fn setting(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn resident_kib() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

async fn first_snapshots(
    addr: std::net::SocketAddr,
    connection: usize,
    groups: usize,
    authenticated: bool,
) -> AnyResult<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    let mut request = format!("ws://{addr}/myko").into_client_request()?;
    if authenticated {
        request
            .headers_mut()
            .insert("Authorization", "Bearer operator".parse()?);
    }
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
    for group in 0..groups {
        let message = MykoMessage::Report(WrappedReport {
            report: serde_json::json!({"tx": format!("c{connection}-g{group}"), "group": group}),
            report_id: "ScaleGroupSize".into(),
        });
        socket
            .send(Message::Text(serde_json::to_string(&message)?.into()))
            .await?;
    }
    let mut pending = groups;
    while pending > 0 {
        let frame = socket
            .next()
            .await
            .ok_or("closed before first snapshots")??;
        let message: MykoMessage = match frame {
            Message::Text(text) => serde_json::from_str(&text)?,
            Message::Binary(bytes) => ciborium::de::from_reader(bytes.as_ref())?,
            _ => continue,
        };
        match message {
            MykoMessage::ReportResponse(_) => pending = pending.saturating_sub(1),
            MykoMessage::ReportError(error) => return Err(error.message.into()),
            _ => {}
        }
    }
    Ok(socket)
}

#[tokio::main]
async fn main() -> AnyResult {
    let connections = setting("SCALE_CONNECTIONS", 1);
    let rows = setting("SCALE_ROWS", 4000);
    let groups = setting("SCALE_GROUPS", 400);
    let authenticated = setting("SCALE_AUTH", 1) != 0;

    let server = Arc::new(
        MykoServer::builder()
            .with_default_persister(Arc::new(NullPersister))
            .build(),
    );
    let ctx = server.ctx();
    for row in 0..rows {
        ctx.set(&ScaleRow {
            id: format!("row-{row}").into(),
            group: u32::try_from(row.checked_rem(groups).unwrap_or(0))?,
            value: u32::try_from(row)?,
        })?;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let provider = Arc::new(
        MykoAuthProvider::new(Arc::new(OnePrincipal), Arc::new(AllowAll)).with_live_permissions(),
    );
    let runtime = server.clone();
    let accept = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let ctx = Arc::new(runtime.ctx());
            let info = runtime.server_info();
            let provider = provider.clone();
            tokio::spawn(async move {
                if authenticated {
                    route_connection_with_auth(
                        stream,
                        peer,
                        ctx,
                        info,
                        GatewayAccess::Full,
                        provider,
                    )
                    .await
                } else {
                    route_connection(stream, peer, ctx, info).await
                }
            });
        }
    });

    let baseline_kib = resident_kib();
    let started = Instant::now();
    let pending: Vec<_> = (0..connections)
        .map(|connection| {
            tokio::spawn(async move {
                let socket = first_snapshots(addr, connection, groups, authenticated).await;
                (socket, started.elapsed())
            })
        })
        .collect();
    let mut sockets = Vec::with_capacity(connections);
    let mut slowest = Duration::ZERO;
    for task in pending {
        let (socket, elapsed) = task.await?;
        sockets.push(socket?);
        slowest = slowest.max(elapsed);
    }

    println!(
        "{}",
        serde_json::json!({
            "authenticated": authenticated,
            "connections": connections,
            "rows": rows,
            "groups": groups,
            "lastFirstSnapshotMs": slowest.as_secs_f64() * 1000.0,
            "liveReports": ctx.report_cache_live_count(),
            "liveQueryMaps": ctx.query_cache_live_count(),
            "residentKib": resident_kib(),
            "residentBeforeConnectionsKib": baseline_kib,
        })
    );
    drop(sockets);
    accept.abort();
    Ok(())
}
