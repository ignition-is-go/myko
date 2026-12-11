//! Row-level read gating: two callers with the same operation grants see
//! only the rows their access reaches, through every read surface.
#![allow(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use myko::{
    hyphae::MapQuery,
    prelude::Querying,
    request::RequestContext,
    server::MykoServerContext,
    view::{ViewBuildArgs, ViewHandler},
    wire::{
        MykoMessage, WrappedReport,
        query::{QueryChange, QueryWindow, WrappedQuery},
    },
};
use myko_auth::{
    Access, AuthError, AuthSession, AuthenticatedIdentity, Authenticator, AuthorizationRequest,
    Authorizer, Capability, Credentials, EntityAction, EntityScope, MykoAuthProvider, Principal,
    PrincipalKind, ResourceRef, RoleKey, SubjectRef, Who,
};
use myko_server::{
    GatewayAccess, MykoServer, mcp::exec::Executor, router::route_connection_with_auth,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub mod project {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct RlProject {
        pub name: String,
    }
}
pub mod scene {
    use super::project::{RlProject, RlProjectId};
    use myko::prelude::*;
    #[myko_item]
    pub struct RlScene {
        #[belongs_to(RlProject)]
        pub project_id: RlProjectId,
    }
}
pub mod source {
    use myko::prelude::*;
    #[myko_item]
    #[securable_via(super::join::RlProjectSource, source_id -> project_id)]
    pub struct RlSource {
        pub url: String,
    }
}
pub mod join {
    use super::{
        project::{RlProject, RlProjectId},
        source::{RlSource, RlSourceId},
    };
    use myko::prelude::*;
    #[myko_item]
    pub struct RlProjectSource {
        #[belongs_to(RlProject)]
        pub project_id: RlProjectId,
        #[belongs_to(RlSource)]
        pub source_id: RlSourceId,
    }
}
use join::RlProjectSource;
use project::RlProject;
use scene::{GetAllRlScenes, RlScene};
use source::RlSource;

/// Derived from a query; correct only because the query is gated.
#[myko::myko_view(RlScene)]
pub struct RlScenesView {}
impl ViewHandler for RlScenesView {
    fn build_cell(ctx: ViewBuildArgs<Self>) -> impl MapQuery<Key = Arc<str>, Value = Arc<RlScene>> {
        ctx.view_context.query_map_by_str(GetAllRlScenes {})
    }
}

/// Bearer token = principal. Everyone is an editor; alice and carol hold
/// the same per-user overwrite on project `a`, bob holds one on `b`.
struct Tokens;
impl Authenticator for Tokens {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, std::result::Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move { identity(&credentials.bearer.ok_or(AuthError::Unauthenticated)?) })
    }
}

fn identity(subject: &str) -> Result<AuthenticatedIdentity, AuthError> {
    Ok(AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "fixture".into(),
            kind: PrincipalKind::User,
            subject: subject.into(),
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(5))
            .ok_or(AuthError::Unavailable)?,
    })
}

/// Same operation grants for every caller; rows differ only by overwrite.
struct Policy;
impl Authorizer for Policy {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        let subject = identity?.principal.subject.clone();
        let project = if subject == "bob" { "b" } else { "a" };
        let read = |entity_type| EntityScope {
            entity_type,
            action: EntityAction::Read,
        };
        let editor = RoleKey("editor".into());
        Some(Access::compile(
            Who {
                principal: subject.clone().into(),
                roles: Arc::from([editor.clone()]),
            },
            [(SubjectRef::Role(editor), Capability::default())],
            [(
                ResourceRef {
                    entity_type: "RlProject",
                    id: project.into(),
                },
                SubjectRef::Principal(subject.into()),
                Capability::new(
                    vec![read("RlProject"), read("RlScene"), read("RlSource")],
                    vec![],
                )
                .ok()?,
            )],
        ))
    }
}

struct Fixture {
    server: Arc<MykoServer>,
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Project `a` holds scenes a1..a3, `b` holds b1. Source `shared` is listed
/// by both projects, `b-only` by `b`.
async fn fixture() -> TestResult<Fixture> {
    let server = Arc::new(MykoServer::builder().build());
    let ctx = server.ctx();
    for p in ["a", "b"] {
        ctx.set(&RlProject {
            id: p.into(),
            name: p.into(),
        })?;
    }
    for (id, project) in [("a1", "a"), ("a2", "a"), ("a3", "a"), ("b1", "b")] {
        ctx.set(&RlScene {
            id: id.into(),
            project_id: project.into(),
        })?;
    }
    for id in ["shared", "b-only"] {
        ctx.set(&RlSource {
            id: id.into(),
            url: id.into(),
        })?;
    }
    for (project, source) in [("a", "shared"), ("b", "shared"), ("b", "b-only")] {
        ctx.set(&RlProjectSource {
            id: format!("{project}-{source}").into(),
            project_id: project.into(),
            source_id: source.into(),
        })?;
    }
    ctx.settle();

    let provider = Arc::new(MykoAuthProvider::new(Arc::new(Tokens), Arc::new(Policy)));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let runtime = server.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let ctx = Arc::new(runtime.ctx());
            let info = runtime.server_info();
            let provider = provider.clone();
            tokio::spawn(async move {
                route_connection_with_auth(stream, peer, ctx, info, GatewayAccess::Full, provider)
                    .await
            });
        }
    });
    Ok(Fixture { server, addr, task })
}

async fn connect(f: &Fixture, token: &str) -> TestResult<Socket> {
    let mut request = format!("ws://{}/myko", f.addr).into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    Ok(tokio_tungstenite::connect_async(request).await?.0)
}

async fn send(socket: &mut Socket, message: &MykoMessage) -> TestResult {
    socket
        .send(Message::Text(serde_json::to_string(message)?.into()))
        .await?;
    Ok(())
}

async fn next_message(socket: &mut Socket) -> TestResult<MykoMessage> {
    match timeout(Duration::from_secs(3), socket.next())
        .await?
        .ok_or("socket closed")??
    {
        Message::Text(text) => Ok(serde_json::from_str(&text)?),
        Message::Binary(bytes) => Ok(ciborium::de::from_reader(bytes.as_ref())?),
        other => Err(format!("unexpected frame {other:?}").into()),
    }
}

/// Ids and `total_count` of the first response to a query subscription.
async fn query(
    socket: &mut Socket,
    query_id: &str,
    item_type: &str,
    window: Option<QueryWindow>,
) -> TestResult<(BTreeSet<String>, Option<usize>)> {
    send(
        socket,
        &MykoMessage::Query(WrappedQuery {
            query: json!({ "tx": query_id }),
            query_id: query_id.into(),
            query_item_type: item_type.into(),
            window,
        }),
    )
    .await?;
    loop {
        let MykoMessage::QueryResponse(response) = next_message(socket).await? else {
            continue;
        };
        if &*response.tx != query_id {
            continue;
        }
        let mut ids: BTreeSet<String> = response
            .upserts
            .iter()
            .map(|wrapped| wrapped.item.id().to_string())
            .collect();
        let mut total = response.total_count;
        for change in &response.changes {
            match change {
                QueryChange::Upsert { item } => {
                    ids.insert(item.item.id().to_string());
                }
                QueryChange::WindowOrder { total_count, .. } => total = Some(*total_count),
                QueryChange::Delete { .. } => {}
            }
        }
        return Ok((ids, total));
    }
}

async fn report(socket: &mut Socket, report_id: &str, args: Value) -> TestResult<Value> {
    let tx = format!("{report_id}-{args}");
    let mut report = args;
    if let Some(object) = report.as_object_mut() {
        object.insert("tx".into(), json!(tx));
    }
    send(
        socket,
        &MykoMessage::Report(WrappedReport {
            report,
            report_id: report_id.into(),
        }),
    )
    .await?;
    loop {
        if let MykoMessage::ReportResponse(response) = next_message(socket).await?
            && response.tx == tx
        {
            return Ok(response.response);
        }
    }
}

fn ids(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(ToString::to_string).collect()
}

#[tokio::test]
async fn websocket_reads_see_only_rows_the_caller_may_read() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    let mut bob = connect(&f, "bob").await?;

    assert_eq!(
        query(&mut alice, "GetAllRlScenes", "RlScene", None)
            .await?
            .0,
        ids(&["a1", "a2", "a3"])
    );
    assert_eq!(
        query(&mut bob, "GetAllRlScenes", "RlScene", None).await?.0,
        ids(&["b1"])
    );
    assert_eq!(
        query(&mut alice, "GetAllRlSources", "RlSource", None)
            .await?
            .0,
        ids(&["shared"])
    );
    assert_eq!(
        query(&mut bob, "GetAllRlSources", "RlSource", None)
            .await?
            .0,
        ids(&["shared", "b-only"])
    );
    Ok(())
}

#[tokio::test]
async fn a_window_pages_and_counts_only_readable_rows() -> TestResult {
    let f = fixture().await?;
    let window = Some(QueryWindow {
        offset: 0,
        limit: 2,
    });
    let mut alice = connect(&f, "alice").await?;
    let (page, total) = query(&mut alice, "GetAllRlScenes", "RlScene", window.clone()).await?;
    assert_eq!(page.len(), 2);
    assert!(page.iter().all(|id| id.starts_with('a')), "{page:?}");
    assert_eq!(total, Some(3));

    let mut bob = connect(&f, "bob").await?;
    let (page, total) = query(&mut bob, "GetAllRlScenes", "RlScene", window).await?;
    assert_eq!(page, ids(&["b1"]));
    assert_eq!(total, Some(1));
    Ok(())
}

#[tokio::test]
async fn generated_reports_count_and_hide_unreadable_rows() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    let mut bob = connect(&f, "bob").await?;
    assert_eq!(
        report(&mut alice, "CountAllRlScenes", json!({})).await?,
        json!({ "count": 3 })
    );
    assert_eq!(
        report(&mut bob, "CountAllRlScenes", json!({})).await?,
        json!({ "count": 1 })
    );
    let readable = report(&mut alice, "GetRlSceneById", json!({ "id": "a1" })).await?;
    assert_eq!(readable.get("id"), Some(&json!("a1")));
    // Denied reads as missing: the same answer as an id that does not exist.
    assert_eq!(
        report(&mut alice, "GetRlSceneById", json!({ "id": "b1" })).await?,
        report(&mut alice, "GetRlSceneById", json!({ "id": "nope" })).await?
    );
    Ok(())
}

async fn mcp_ids(
    executor: &Executor,
    run: impl AsyncFnOnce(&Executor) -> Result<Value, String>,
) -> BTreeSet<String> {
    let value = run(executor).await.expect("mcp read");
    value
        .pointer("/items")
        .or_else(|| value.pointer("/result"))
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("no rows in {value}"))
        .iter()
        .filter_map(|row| {
            row.get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_queries_and_views_read_through_the_same_gate() -> TestResult {
    let f = fixture().await?;
    for (who, expected) in [("alice", ids(&["a1", "a2", "a3"])), ("bob", ids(&["b1"]))] {
        let executor = Executor::External {
            ctx: Arc::new(f.server.ctx()),
            session: AuthSession::new(identity(who)?, Arc::new(Policy)),
        };
        let query = mcp_ids(&executor, async |e| {
            e.execute_query("GetAllRlScenes", json!({})).await
        })
        .await;
        assert_eq!(query, expected, "{who} query");
        let view = mcp_ids(&executor, async |e| {
            e.execute_view("RlScenesView", json!({})).await
        })
        .await;
        assert_eq!(view, expected, "{who} view");
    }
    Ok(())
}

#[tokio::test]
async fn callers_with_identical_access_share_one_graph() -> TestResult {
    let f = fixture().await?;
    let ctx: MykoServerContext = f.server.ctx();
    let request = |who: &str| -> TestResult<Arc<RequestContext>> {
        Ok(Arc::new(
            RequestContext::from_client(format!("tx-{who}").into(), who.into(), ctx.host_id)
                .with_auth(Some(AuthSession::new(identity(who)?, Arc::new(Policy)))),
        ))
    };
    let base = ctx.query_cache_len();
    let alice = ctx.query_map_untyped(GetAllRlScenes {}, request("alice")?);
    let after_alice = ctx.query_cache_len();
    assert!(after_alice > base);
    let carol = ctx.query_map_untyped(GetAllRlScenes {}, request("carol")?);
    assert_eq!(
        ctx.query_cache_len(),
        after_alice,
        "carol reuses alice's graph"
    );
    assert_eq!(alice.keys_snapshot().len(), 3);
    assert_eq!(carol.keys_snapshot().len(), 3);
    let bob = ctx.query_map_untyped(GetAllRlScenes {}, request("bob")?);
    assert!(
        ctx.query_cache_len() > after_alice,
        "bob gets his own graph"
    );
    assert_eq!(bob.keys_snapshot().len(), 1);
    // One-shot reads, as command handlers take them, go through the point gate.
    assert_eq!(
        ctx.query_snapshot(GetAllRlScenes {}, request("bob")?).len(),
        1
    );
    Ok(())
}
