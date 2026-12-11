//! Revocation: an open subscription follows the caller's row access when an
//! admin removes or restores an overwrite, without the client resubscribing.
#![allow(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]

use futures_util::{SinkExt, StreamExt};
use myko::{
    hyphae::MapQuery,
    prelude::Querying,
    view::{ViewBuildArgs, ViewHandler},
    wire::{
        MykoMessage, WrappedReport, WrappedView,
        query::{QueryChange, QueryWindow, WrappedQuery},
    },
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

mod row_access_fixture;
use row_access_fixture::{
    RlScene, Socket, TestResult, connect, live_fixture, next_message, scene::GetAllRlScenes, send,
};

#[myko::myko_view(RlScene)]
pub struct RlRevocationView {}
impl ViewHandler for RlRevocationView {
    fn build_cell(ctx: ViewBuildArgs<Self>) -> impl MapQuery<Key = Arc<str>, Value = Arc<RlScene>> {
        ctx.view_context.query_map_by_str(GetAllRlScenes {})
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Frame {
    sequence: u64,
    upserts: BTreeSet<String>,
    deletes: BTreeSet<String>,
    total: Option<usize>,
}

fn ids(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(ToString::to_string).collect()
}

/// The next query or view frame of subscription `tx`.
async fn next_frame(socket: &mut Socket, tx: &str) -> TestResult<Frame> {
    loop {
        let (MykoMessage::QueryResponse(response) | MykoMessage::ViewResponse(response)) =
            next_message(socket).await?
        else {
            continue;
        };
        if &*response.tx != tx {
            continue;
        }
        let mut total = response.total_count;
        for change in &response.changes {
            if let QueryChange::WindowOrder { total_count, .. } = change {
                total = Some(*total_count);
            }
        }
        return Ok(Frame {
            sequence: response.sequence,
            upserts: response
                .upserts
                .iter()
                .map(|wrapped| wrapped.item.id().to_string())
                .collect(),
            deletes: response.deletes.iter().map(ToString::to_string).collect(),
            total,
        });
    }
}

async fn next_report(socket: &mut Socket, tx: &str) -> TestResult<Value> {
    loop {
        if let MykoMessage::ReportResponse(response) = next_message(socket).await?
            && response.tx == tx
        {
            return Ok(response.response);
        }
    }
}

async fn subscribe_scenes(
    socket: &mut Socket,
    tx: &str,
    window: Option<QueryWindow>,
) -> TestResult {
    send(
        socket,
        &MykoMessage::Query(WrappedQuery {
            query: json!({ "tx": tx }),
            query_id: "GetAllRlScenes".into(),
            query_item_type: "RlScene".into(),
            window,
        }),
    )
    .await
}

#[tokio::test]
async fn an_open_query_loses_and_regains_rows_with_the_overwrite() -> TestResult {
    let (f, policy) = live_fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    subscribe_scenes(&mut alice, "scenes", None).await?;
    let first = next_frame(&mut alice, "scenes").await?;
    assert_eq!(first.upserts, ids(&["a1", "a2", "a3"]));

    policy.remove("alice", "a");
    let lost = next_frame(&mut alice, "scenes").await?;
    assert_eq!(lost.upserts, ids(&[]), "{lost:?}");
    assert_eq!(lost.deletes, ids(&["a1", "a2", "a3"]), "{lost:?}");

    // Written while alice may not read project `a`: never sent to her.
    let ctx = f.server.ctx();
    ctx.set(&RlScene {
        id: "a4".into(),
        project_id: "a".into(),
        name: "a4".into(),
    })?;
    ctx.settle();

    policy.restore("alice", "a");
    let regained = next_frame(&mut alice, "scenes").await?;
    assert_eq!(
        regained.upserts,
        ids(&["a1", "a2", "a3", "a4"]),
        "{regained:?}"
    );
    assert_eq!(regained.deletes, ids(&[]));
    Ok(())
}

#[tokio::test]
async fn an_open_window_loses_its_page_and_count() -> TestResult {
    let (f, policy) = live_fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    let window = Some(QueryWindow {
        offset: 0,
        limit: 2,
    });
    subscribe_scenes(&mut alice, "page", window).await?;
    let first = next_frame(&mut alice, "page").await?;
    assert_eq!(first.upserts.len(), 2);
    assert_eq!(first.total, Some(3));

    policy.remove("alice", "a");
    let lost = next_frame(&mut alice, "page").await?;
    assert_eq!(lost.upserts, ids(&[]), "{lost:?}");
    assert_eq!(lost.deletes, first.upserts, "{lost:?}");
    assert_eq!(lost.total, Some(0));

    policy.restore("alice", "a");
    let regained = next_frame(&mut alice, "page").await?;
    assert_eq!(regained.upserts, first.upserts, "{regained:?}");
    assert_eq!(regained.total, Some(3));
    Ok(())
}

#[tokio::test]
async fn an_open_view_follows_the_overwrite() -> TestResult {
    let (f, policy) = live_fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    send(
        &mut alice,
        &MykoMessage::View(WrappedView {
            view: json!({ "tx": "view" }),
            view_id: "RlRevocationView".into(),
            view_item_type: "RlScene".into(),
            window: None,
            sample_rate: None,
        }),
    )
    .await?;
    assert_eq!(
        next_frame(&mut alice, "view").await?.upserts,
        ids(&["a1", "a2", "a3"])
    );
    policy.remove("alice", "a");
    let lost = next_frame(&mut alice, "view").await?;
    assert_eq!(lost.upserts, ids(&[]), "{lost:?}");
    assert_eq!(lost.deletes, ids(&["a1", "a2", "a3"]), "{lost:?}");
    policy.restore("alice", "a");
    assert_eq!(
        next_frame(&mut alice, "view").await?.upserts,
        ids(&["a1", "a2", "a3"])
    );
    Ok(())
}

#[tokio::test]
async fn an_open_report_is_recomputed_for_the_new_access() -> TestResult {
    let (f, policy) = live_fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    send(
        &mut alice,
        &MykoMessage::Report(WrappedReport {
            report: json!({ "tx": "count" }),
            report_id: "CountAllRlScenes".into(),
        }),
    )
    .await?;
    assert_eq!(
        next_report(&mut alice, "count").await?,
        json!({ "count": 3 })
    );
    policy.remove("alice", "a");
    assert_eq!(
        next_report(&mut alice, "count").await?,
        json!({ "count": 0 })
    );
    policy.restore("alice", "a");
    assert_eq!(
        next_report(&mut alice, "count").await?,
        json!({ "count": 3 })
    );
    Ok(())
}

#[tokio::test]
async fn other_subscriptions_of_the_caller_are_untouched() -> TestResult {
    let (f, policy) = live_fixture().await?;
    // dana edits `a` and reads `b`; losing `a` leaves her `b` rows.
    let mut dana = connect(&f, "dana").await?;
    subscribe_scenes(&mut dana, "scenes", None).await?;
    assert_eq!(
        next_frame(&mut dana, "scenes").await?.upserts,
        ids(&["a1", "a2", "a3", "b1"])
    );
    policy.remove("dana", "a");
    let lost = next_frame(&mut dana, "scenes").await?;
    assert_eq!(lost.deletes, ids(&["a1", "a2", "a3"]), "{lost:?}");
    assert_eq!(lost.upserts, ids(&["b1"]), "{lost:?}");
    Ok(())
}

async fn mcp_scene_ids(socket: &mut Socket, id: u64) -> TestResult<BTreeSet<String>> {
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"execute","arguments":{"code":"const r = await myko.query('GetAllRlScenes', {}); return r.items.map((s) => s.id);"}}})
                .to_string()
                .into(),
        ))
        .await?;
    loop {
        let frame = timeout(Duration::from_secs(3), socket.next())
            .await?
            .ok_or("closed")??;
        let value: Value = serde_json::from_str(frame.to_text()?)?;
        if value.get("id") != Some(&json!(id)) {
            continue;
        }
        let text = value
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("no content in {value}"))?;
        let result: Value = serde_json::from_str(text)?;
        let rows = result
            .get("result")
            .unwrap_or(&result)
            .as_array()
            .ok_or_else(|| format!("no ids in {result}"))?;
        return Ok(rows
            .iter()
            .filter_map(|id| id.as_str().map(ToString::to_string))
            .collect());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_mcp_websocket_reads_with_the_current_access() -> TestResult {
    let (f, policy) = live_fixture().await?;
    let mut request = format!("ws://{}/myko/mcp", f.addr).into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", "Bearer alice".parse()?);
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
    assert_eq!(
        mcp_scene_ids(&mut socket, 1).await?,
        ids(&["a1", "a2", "a3"])
    );
    policy.remove("alice", "a");
    assert_eq!(mcp_scene_ids(&mut socket, 2).await?, ids(&[]));
    policy.restore("alice", "a");
    assert_eq!(
        mcp_scene_ids(&mut socket, 3).await?,
        ids(&["a1", "a2", "a3"])
    );
    Ok(())
}
