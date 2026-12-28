//! Revocation: an open subscription follows the caller's row access when an
//! admin removes or restores a grant, without the client resubscribing.
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::panic_in_result_fn
)]

use futures_util::{SinkExt, StreamExt};
use myko::{
    hyphae::{Definite, MapExt, MapQuery, Materialize},
    prelude::{AnyItem, Eventable, Querying, ToValue as _},
    report::{ReportContext, ReportHandler},
    view::{ViewBuildArgs, ViewHandler},
    wire::{
        MEvent, MykoMessage, WrappedReport, WrappedView,
        query::{QueryChange, QueryWindow, WrappedQuery},
    },
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

mod row_access_fixture;
use row_access_fixture::{
    RlProjectSource, RlScene, RlSource, Socket, TestResult, connect, live_fixture, next_message,
    scene::GetAllRlScenes, send,
};

#[myko::myko_view(RlScene)]
pub struct RlRevocationView {}
impl ViewHandler for RlRevocationView {
    fn build_cell(ctx: ViewBuildArgs<Self>) -> impl MapQuery<Key = Arc<str>, Value = Arc<RlScene>> {
        ctx.view_context.query_map_by_str(GetAllRlScenes {})
    }
}

/// The names of the scenes, from a report.
#[myko::myko_report(Vec<String>)]
pub struct RlSceneNames {}
impl ReportHandler for RlSceneNames {
    type Output = Vec<String>;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<Vec<String>>, Definite> {
        ctx.query_map_by_str(GetAllRlScenes {})
            .entries()
            .map(|rows| Arc::new(rows.iter().map(|(_, row)| row.name.clone()).collect()))
            .materialize()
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
async fn an_open_query_loses_and_regains_rows_with_the_grant() -> TestResult {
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
async fn an_open_view_follows_the_grant() -> TestResult {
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
    // She holds `b1` already, so it is not sent again.
    assert_eq!(lost.upserts, ids(&[]), "{lost:?}");
    assert_ne!(lost.sequence, 0, "{lost:?}");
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

fn peer_set<T: Eventable + AnyItem>(item: &T) -> MEvent {
    MEvent::set_from_value(T::ENTITY_NAME_STATIC, item.to_value(), "another-node")
}

fn scene(id: &str, project: &str) -> RlScene {
    RlScene {
        id: id.into(),
        project_id: project.into(),
        name: id.into(),
    }
}

/// Rows another node wrote reach each client as far as its rights go.
#[tokio::test]
async fn an_open_query_gets_the_rows_of_a_peer_that_its_caller_may_read() -> TestResult {
    let (f, _policy) = live_fixture().await?;
    let peers = f.server.ctx().peer_rows();
    let mut alice = connect(&f, "alice").await?;
    let mut bob = connect(&f, "bob").await?;
    // One is new in `a`, one is new in `b`, and one moves from `a` to `b`.
    let rows = [
        peer_set(&scene("a4", "a")),
        peer_set(&scene("b2", "b")),
        peer_set(&scene("a1", "b")),
    ];
    let mut held = Vec::new();
    for socket in [&mut alice, &mut bob] {
        subscribe_scenes(socket, "scenes", None).await?;
        held.push(next_frame(socket, "scenes").await?.upserts);
    }
    assert_eq!(peers.show(&rows, |_, _| false)?.shown, 3);
    let ends = [ids(&["a2", "a3", "a4"]), ids(&["b1", "b2", "a1"])];
    for ((socket, mut held), end) in [&mut alice, &mut bob].into_iter().zip(held).zip(ends) {
        while held != end {
            let frame = next_frame(socket, "scenes").await?;
            held.extend(frame.upserts);
            held.retain(|id| !frame.deletes.contains(id));
            assert!(end.contains("b2") || !held.contains("b2"), "{held:?}");
        }
    }
    Ok(())
}

/// A join row of a peer opens a source to those who read its project.
#[tokio::test]
async fn a_row_of_a_peer_that_gives_access_shows_what_is_under_it() -> TestResult {
    let (f, _policy) = live_fixture().await?;
    let peers = f.server.ctx().peer_rows();
    let mut alice = connect(&f, "alice").await?;
    let query = WrappedQuery {
        query: json!({ "tx": "sources" }),
        query_id: "GetAllRlSources".into(),
        query_item_type: "RlSource".into(),
        window: None,
    };
    send(&mut alice, &MykoMessage::Query(query)).await?;
    let first = next_frame(&mut alice, "sources").await?;
    assert_eq!(first.upserts, ids(&["shared"]));
    let join = RlProjectSource {
        id: "a-b-only".into(),
        project_id: "a".into(),
        source_id: "b-only".into(),
    };
    peers.show(&[peer_set(&join)], |_, _| false)?;
    let gained = next_frame(&mut alice, "sources").await?;
    assert_eq!(gained.upserts, ids(&["b-only"]), "{gained:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mcp_read_has_the_rows_of_a_peer_that_its_caller_may_read() -> TestResult {
    let (f, _policy) = live_fixture().await?;
    let mut request = format!("ws://{}/myko/mcp", f.addr).into_client_request()?;
    let headers = request.headers_mut();
    headers.insert("Authorization", "Bearer alice".parse()?);
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
    let rows = [peer_set(&scene("a4", "a")), peer_set(&scene("b2", "b"))];
    f.server.ctx().peer_rows().show(&rows, |_, _| false)?;
    let read = mcp_scene_ids(&mut socket, 1).await?;
    assert_eq!(read, ids(&["a1", "a2", "a3", "a4"]));
    Ok(())
}

/// Every upsert and delete of subscription `tx` until `end` holds, as the
/// names it carried.
async fn frames_until(
    socket: &mut Socket,
    tx: &str,
    marker: &str,
) -> TestResult<Vec<(Vec<Value>, BTreeSet<String>)>> {
    let mut frames = Vec::new();
    loop {
        let (MykoMessage::QueryResponse(response) | MykoMessage::ViewResponse(response)) =
            next_message(socket).await?
        else {
            continue;
        };
        if &*response.tx != tx {
            continue;
        }
        let upserts: Vec<Value> = response
            .upserts
            .iter()
            .map(|wrapped| wrapped.item.to_value())
            .collect();
        let done = upserts.iter().any(|row| row["id"] == marker);
        frames.push((
            upserts,
            response.deletes.iter().map(ToString::to_string).collect(),
        ));
        if done {
            return Ok(frames);
        }
    }
}

fn holds(frames: &[(Vec<Value>, BTreeSet<String>)], text: &str) -> bool {
    frames
        .iter()
        .flat_map(|(upserts, _)| upserts)
        .any(|row| row.to_string().contains(text))
}

/// A row that leaves what its reader may read goes away. Its new content is
/// never sent, whichever call wrote it.
#[tokio::test]
async fn a_row_that_moves_out_of_reach_takes_its_new_content_along() -> TestResult {
    for way in ["set", "batch_set", "show"] {
        let (f, _policy) = live_fixture().await?;
        let ctx = f.server.ctx();
        let mut alice = connect(&f, "alice").await?;
        subscribe_scenes(&mut alice, "scenes", None).await?;
        next_frame(&mut alice, "scenes").await?;
        let moved = RlScene {
            name: "SECRET".into(),
            ..scene("a1", "b")
        };
        match way {
            "set" => ctx.set(&moved)?,
            "batch_set" => ctx.batch_set(&[moved, scene("b2", "b")])?,
            _ => {
                ctx.peer_rows().show(&[peer_set(&moved)], |_, _| false)?;
            }
        }
        ctx.set(&scene("a9", "a"))?;
        let frames = frames_until(&mut alice, "scenes", "a9").await?;
        assert!(!holds(&frames, "SECRET"), "{way}: {frames:?}");
        assert!(!holds(&frames, "b2"), "{way}: {frames:?}");
        let gone: BTreeSet<_> = frames.iter().flat_map(|(_, gone)| gone.clone()).collect();
        assert_eq!(gone, ids(&["a1"]), "{way}: {frames:?}");
    }
    Ok(())
}

/// The same when the row stays where it is and another row of the same step
/// takes the right away.
#[tokio::test]
async fn a_step_that_takes_the_right_away_does_not_send_what_it_wrote() -> TestResult {
    let (f, _policy) = live_fixture().await?;
    let ctx = f.server.ctx();
    let mut alice = connect(&f, "alice").await?;
    let query = WrappedQuery {
        query: json!({ "tx": "sources" }),
        query_id: "GetAllRlSources".into(),
        query_item_type: "RlSource".into(),
        window: None,
    };
    send(&mut alice, &MykoMessage::Query(query)).await?;
    next_frame(&mut alice, "sources").await?;
    let join = RlProjectSource {
        id: "a-shared".into(),
        project_id: "a".into(),
        source_id: "shared".into(),
    };
    let mut removed = peer_set(&join);
    removed.change_type = myko::wire::MEventType::DEL;
    let source = |id: &str, url: &str| RlSource {
        id: id.into(),
        url: url.into(),
    };
    let step = [removed, peer_set(&source("shared", "SECRET"))];
    assert_eq!(ctx.peer_rows().show(&step, |_, _| false)?.shown, 2);
    ctx.set(&source("a-new", "a-new"))?;
    ctx.set(&RlProjectSource {
        id: "a-a-new".into(),
        source_id: "a-new".into(),
        ..join
    })?;
    let frames = frames_until(&mut alice, "sources", "a-new").await?;
    assert!(!holds(&frames, "SECRET"), "{frames:?}");
    let gone: BTreeSet<_> = frames.iter().flat_map(|(_, gone)| gone.clone()).collect();
    assert_eq!(gone, ids(&["shared"]), "{frames:?}");
    Ok(())
}

/// Every kind of answer that a client can keep open, over scenes.
async fn open_all(socket: &mut Socket) -> TestResult {
    subscribe_scenes(socket, "query", None).await?;
    for (tx, offset) in [("window", 0), ("second", 1)] {
        let window = QueryWindow { offset, limit: 2 };
        subscribe_scenes(socket, tx, Some(window)).await?;
    }
    for (tx, query) in [
        ("links", "RlSceneLinkGraphFrom"),
        ("ends", "RlSceneLinkGraphTargetsFrom"),
    ] {
        let item = if tx == "links" {
            "RlSceneLink"
        } else {
            "RlScene"
        };
        send(
            socket,
            &MykoMessage::Query(WrappedQuery {
                query: json!({ "tx": tx, "endpoint": "a1" }),
                query_id: query.into(),
                query_item_type: item.into(),
                window: None,
            }),
        )
        .await?;
    }
    send(
        socket,
        &MykoMessage::View(WrappedView {
            view: json!({ "tx": "view" }),
            view_id: "RlRevocationView".into(),
            view_item_type: "RlScene".into(),
            window: None,
            sample_rate: None,
        }),
    )
    .await?;
    for (tx, report, args) in [
        ("count", "CountAllRlScenes", json!({})),
        ("names", "RlSceneNames", json!({})),
        ("by-id", "GetRlSceneById", json!({ "id": "a1" })),
        (
            "search",
            "SearchRlScene",
            json!({ "query": "SECRET", "limit": 9 }),
        ),
        (
            "tree",
            "ExportEntityTree",
            json!({ "rootType": "RlProject", "rootId": "a" }),
        ),
    ] {
        let mut args = args;
        args["tx"] = tx.into();
        send(
            socket,
            &MykoMessage::Report(WrappedReport {
                report: args,
                report_id: report.into(),
            }),
        )
        .await?;
    }
    Ok(())
}

/// All text that arrives until nothing has for a while.
async fn all_text(socket: &mut Socket) -> TestResult<Vec<String>> {
    let mut texts = Vec::new();
    while let Ok(frame) = timeout(Duration::from_millis(250), socket.next()).await {
        if let Message::Text(text) = frame.ok_or("closed")?? {
            texts.push(text.to_string());
        }
    }
    Ok(texts)
}

/// The frames about scenes. An exported tree has links as plain rows, and a
/// link names both of its ends.
fn about_scenes(texts: &[String]) -> Vec<String> {
    let tree = |text: &&String| text.contains("\"tx\":\"tree\"");
    texts.iter().filter(|text| !tree(text)).cloned().collect()
}

fn mentions(texts: &[String], what: &str) -> usize {
    texts.iter().filter(|text| text.contains(what)).count()
}

/// Whichever way a row leaves what its reader may read, and whichever kind
/// of answer is open, no frame carries what the step wrote.
#[tokio::test]
async fn no_kind_of_open_answer_carries_what_its_reader_may_not_read() -> TestResult {
    for way in ["set", "batch_set", "show", "client", "parent", "grant"] {
        let (f, policy) = live_fixture().await?;
        let ctx = f.server.ctx();
        let mut alice = connect(&f, "alice").await?;
        open_all(&mut alice).await?;
        let first = all_text(&mut alice).await?;
        for tx in [
            "query", "window", "second", "links", "ends", "view", "count", "names", "by-id",
        ] {
            let opened = mentions(&first, &format!("\"{tx}\""));
            assert!(opened > 0, "{tx} did not open: {first:?}");
        }
        assert_eq!(mentions(&about_scenes(&first), "\"b1\""), 0, "{first:?}");

        let moved = RlScene {
            name: "SECRET".into(),
            ..scene("a1", "b")
        };
        let stays = RlScene {
            name: "SECRET".into(),
            ..scene("a1", "a")
        };
        match way {
            "set" => ctx.set(&moved)?,
            "batch_set" => ctx.batch_set(&[moved, scene("b2", "b")])?,
            "show" => {
                ctx.peer_rows().show(&[peer_set(&moved)], |_, _| false)?;
            }
            "client" => {
                let mut erin = connect(&f, "erin").await?;
                let events = vec![peer_set(&moved)];
                send(&mut erin, &MykoMessage::EventBatch(events)).await?;
                assert_eq!(mentions(&all_text(&mut erin).await?, "rror"), 0);
            }
            "parent" => {
                let mut gone = peer_set(&row_access_fixture::RlProject {
                    id: "a".into(),
                    name: "a".into(),
                });
                gone.change_type = myko::wire::MEventType::DEL;
                let step = [gone, peer_set(&stays)];
                assert_eq!(ctx.peer_rows().show(&step, |_, _| false)?.shown, 2);
            }
            _ => {
                policy.remove("alice", "a");
                ctx.set(&stays)?;
            }
        }
        assert_eq!(
            f.stored("RlScene", "a1").ok_or("no scene")?["name"],
            "SECRET",
            "{way}"
        );
        let texts = all_text(&mut alice).await?;
        assert!(!texts.is_empty(), "{way}");
        assert_eq!(mentions(&texts, "SECRET"), 0, "{way}: {texts:?}");
        for id in ["\"b1\"", "\"b2\""] {
            assert_eq!(mentions(&about_scenes(&texts), id), 0, "{way}: {texts:?}");
        }

        // What the reader never had, comes and goes without a word.
        ctx.set(&scene("b7", "b"))?;
        ctx.del(&scene("b7", "b"))?;
        let texts = all_text(&mut alice).await?;
        assert_eq!(texts, Vec::<String>::new(), "{way}");
    }
    Ok(())
}

/// The other way round: a row that comes into reach arrives once, with its
/// newest content, and what it held before is never sent.
#[tokio::test]
async fn a_row_that_comes_into_reach_arrives_once_with_its_newest_content() -> TestResult {
    for way in ["set", "batch_set", "show"] {
        let (f, _policy) = live_fixture().await?;
        let ctx = f.server.ctx();
        ctx.set(&RlScene {
            name: "BEFORE".into(),
            ..scene("b1", "b")
        })?;
        let mut alice = connect(&f, "alice").await?;
        subscribe_scenes(&mut alice, "query", None).await?;
        all_text(&mut alice).await?;
        let moved = RlScene {
            name: "AFTER".into(),
            ..scene("b1", "a")
        };
        match way {
            "set" => ctx.set(&moved)?,
            "batch_set" => ctx.batch_set(&[moved, scene("b2", "b")])?,
            _ => {
                ctx.peer_rows().show(&[peer_set(&moved)], |_, _| false)?;
            }
        }
        let texts = all_text(&mut alice).await?;
        assert_eq!(mentions(&texts, "BEFORE"), 0, "{way}: {texts:?}");
        assert_eq!(mentions(&texts, "AFTER"), 1, "{way}: {texts:?}");
        assert_eq!(texts.len(), 1, "{way}: {texts:?}");
    }
    Ok(())
}
