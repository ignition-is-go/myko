//! Row-level read gating: two callers with the same operation grants see
//! only the rows their access reaches, through every read surface.
#![allow(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]

use myko::{
    hyphae::{Definite, MapExt, MapQuery, Materialize},
    prelude::Querying,
    report::{ReportContext, ReportHandler},
    request::RequestContext,
    server::MykoServerContext,
    view::{ViewBuildArgs, ViewHandler},
    wire::{
        MykoMessage, WrappedReport,
        query::{QueryChange, QueryWindow, WrappedQuery},
    },
};
use myko_auth::{AuthSession, MykoAuthProvider, ServiceClients, oauth::OAuthServer};
use myko_server::mcp::exec::Executor;
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

mod row_access_fixture;
use row_access_fixture::{
    Policy, RlScene, Socket, TestResult, Tokens, connect, fixture, fixture_with, identity,
    next_message, scene::GetAllRlScenes, send,
};

/// Derived from a query; correct only because the query is gated.
#[myko::myko_view(RlScene)]
pub struct RlScenesView {}
impl ViewHandler for RlScenesView {
    fn build_cell(ctx: ViewBuildArgs<Self>) -> impl MapQuery<Key = Arc<str>, Value = Arc<RlScene>> {
        ctx.view_context.query_map_by_str(GetAllRlScenes {})
    }
}

/// How many scenes are stored, counted by the server for any caller.
#[myko::myko_report(usize)]
pub struct CountStoredRlScenes {}
impl ReportHandler for CountStoredRlScenes {
    type Output = usize;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<usize>, Definite> {
        ctx.as_system("fixture: the server counts every scene")
            .query_map_by_str(GetAllRlScenes {})
            .entries()
            .map(|rows| Arc::new(rows.len()))
            .materialize()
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
async fn a_report_reading_as_the_server_is_not_filtered() -> TestResult {
    let f = fixture().await?;
    let mut bob = connect(&f, "bob").await?;
    assert_eq!(
        report(&mut bob, "CountStoredRlScenes", json!({})).await?,
        json!(4),
        "as_system reads as the server"
    );
    assert_eq!(
        report(&mut bob, "CountAllRlScenes", json!({})).await?,
        json!({ "count": 1 }),
        "the caller's own reads stay filtered"
    );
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

#[tokio::test]
async fn a_caller_who_reads_every_row_shares_the_unrestricted_graph() -> TestResult {
    let f = fixture().await?;
    let ctx: MykoServerContext = f.server.ctx();
    let unrestricted = ctx.query_map_untyped(
        GetAllRlScenes {},
        Arc::new(RequestContext::from_client(
            "tx-anyone".into(),
            "anyone".into(),
            ctx.host_id,
        )),
    );
    let shared = ctx.query_cache_len();
    let admin = ctx.query_map_untyped(
        GetAllRlScenes {},
        Arc::new(
            RequestContext::from_client("tx-admin".into(), "admin".into(), ctx.host_id)
                .with_auth(Some(AuthSession::new(identity("admin")?, Arc::new(Policy)))),
        ),
    );
    assert_eq!(
        ctx.query_cache_len(),
        shared,
        "admin reuses the shared graph"
    );
    assert_eq!(admin.keys_snapshot().len(), 4);
    assert_eq!(unrestricted.keys_snapshot().len(), 4);
    Ok(())
}

#[tokio::test]
async fn search_matches_only_readable_rows_within_its_limit() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    let mut bob = connect(&f, "bob").await?;
    let found = |value: Value| -> BTreeSet<String> {
        value
            .get("ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_str().map(ToString::to_string))
            .collect()
    };
    let alice_found = found(
        report(
            &mut alice,
            "SearchRlScene",
            json!({ "query": "1", "limit": 10 }),
        )
        .await?,
    );
    assert!(alice_found.contains("a1"), "{alice_found:?}");
    assert!(!alice_found.contains("b1"), "{alice_found:?}");
    // Bob's one readable match fills a limit of one, however it ranks.
    assert_eq!(
        found(
            report(
                &mut bob,
                "SearchRlScene",
                json!({ "query": "1", "limit": 1 })
            )
            .await?
        ),
        ids(&["b1"])
    );
    Ok(())
}

/// Apps put the service-client guard in front of their own authorizer; the
/// rows that authorizer limits stay limited behind it.
#[tokio::test]
async fn reads_behind_the_service_client_guard_see_only_readable_rows() -> TestResult {
    let guarded = ServiceClients::none().guard(Policy);
    let f = fixture_with(MykoAuthProvider::new(Arc::new(Tokens), Arc::new(guarded))).await?;
    let mut alice = connect(&f, "alice").await?;
    assert_eq!(
        query(&mut alice, "GetAllRlScenes", "RlScene", None)
            .await?
            .0,
        ids(&["a1", "a2", "a3"])
    );
    Ok(())
}

/// An OAuth server wraps every session's authorizer to admit its handoff
/// command; the rows that authorizer limits stay limited behind it.
#[tokio::test]
async fn reads_with_an_oauth_server_see_only_readable_rows() -> TestResult {
    let oauth = OAuthServer::new(
        "http://localhost:5155/oauth",
        "http://localhost:5155/myko/mcp",
        "http://localhost:8081",
    )?;
    let provider = MykoAuthProvider::new(Arc::new(Tokens), Arc::new(Policy))
        .with_oauth_server(Arc::new(oauth));
    let f = fixture_with(provider).await?;
    let mut alice = connect(&f, "alice").await?;
    assert_eq!(
        query(&mut alice, "GetAllRlScenes", "RlScene", None)
            .await?
            .0,
        ids(&["a1", "a2", "a3"])
    );
    Ok(())
}

#[tokio::test]
async fn a_sparse_read_watches_only_its_candidates_ancestry() -> TestResult {
    use myko::{hyphae::CellMap, query::readable, relationship::AncestryIndex};
    use myko_auth::Content;

    let f = fixture().await?;
    let ctx = f.server.ctx();
    let request = RequestContext::from_client("tx-alice".into(), "alice".into(), ctx.host_id)
        .with_auth(Some(AuthSession::new(identity("alice")?, Arc::new(Policy))));
    let contents = AncestryIndex::new(ctx.registry.clone())
        .contents("RlScene")
        .expect("scenes are protected");
    let Content::Under(unrelated) = contents.get_value(&"b1".into()).expect("b1") else {
        panic!("b1 belongs to project b");
    };
    let before = Arc::strong_count(&unrelated);
    let candidates = CellMap::new();
    let id: Arc<str> = "a1".into();
    let scenes = ctx.registry.get_or_create("RlScene");
    candidates.insert(id.clone(), scenes.get_value(&id).expect("a1"));
    let visible = readable(
        candidates.clone().lock(),
        "RlScene",
        &request.read_access(),
        &ctx.registry,
    );
    assert!(visible.contains_key(&id));
    // A per-query index of the whole ancestry map would retain b1 as well.
    assert_eq!(Arc::strong_count(&unrelated), before);

    // Only ancestry changes here. The query still holds the same candidate.
    for project in ["b", "a"] {
        ctx.set(&RlScene {
            id: "a1".into(),
            project_id: project.into(),
            name: "moved".into(),
        })?;
        assert_eq!(visible.contains_key(&id), project == "a");
    }
    let replacement = scenes.get_value(&id).expect("updated a1");
    candidates.insert(id.clone(), replacement.clone());
    assert!(Arc::ptr_eq(
        &visible.get_value(&id).expect("visible"),
        &replacement
    ));
    candidates.remove(&id);
    assert!(visible.is_empty());
    // A candidate can arrive before its ancestry. It must stay hidden until
    // that ancestry exists, and disappear immediately when it goes away.
    scenes.remove(&id);
    candidates.insert(id.clone(), replacement.clone());
    assert!(visible.is_empty());
    scenes.insert(id.clone(), replacement);
    assert!(visible.contains_key(&id));
    scenes.remove(&id);
    assert!(visible.is_empty());
    Ok(())
}
