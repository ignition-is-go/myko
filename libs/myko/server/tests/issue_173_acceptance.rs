//! The acceptance example of issue #173, end to end.
//!
//! alice and bob hold identical operation grants. alice may edit project `a`,
//! bob project `b`, and both projects list the source `shared`. Each sees only
//! the rows their project reaches, over WebSocket and over MCP. An open
//! subscription stops delivering a project's rows once access to it is
//! revoked, and a write that would move a row into a project the caller
//! cannot edit is refused.
#![allow(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]

use futures_util::{SinkExt, StreamExt};
use myko::{
    prelude::*,
    wire::{MykoMessage, WrappedCommand, query::WrappedQuery},
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Duration};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

mod row_access_fixture;
use row_access_fixture::{
    Fixture, RlScene, Socket, TestResult, connect, live_fixture, next_message,
    project::RlProjectId,
    scene::{GetRlSceneById, RlSceneId},
    send,
};

/// A custom command with no access code of its own: the write gate decides.
#[myko_command]
pub struct MoveRlSceneTo {
    pub id: RlSceneId,
    pub to: RlProjectId,
}
impl CommandHandler for MoveRlSceneTo {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let scene = ctx
            .exec_report(GetRlSceneById {
                id: self.id.clone(),
            })?
            .ok_or_else(|| CommandError::new(ctx.tx(), ctx.command_id.to_string(), "not found"))?;
        ctx.emit_set(&RlScene {
            project_id: self.to,
            ..(*scene).clone()
        })
    }
}

fn ids(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(ToString::to_string).collect()
}

/// Opens a query subscription and returns its first frame's ids.
async fn ws_subscribe(
    socket: &mut Socket,
    tx: &str,
    query_id: &str,
    item_type: &str,
) -> TestResult<BTreeSet<String>> {
    send(
        socket,
        &MykoMessage::Query(WrappedQuery {
            query: json!({ "tx": tx }),
            query_id: query_id.into(),
            query_item_type: item_type.into(),
            window: None,
        }),
    )
    .await?;
    Ok(ws_next(socket, tx).await?.0)
}

/// The upserted and deleted ids of subscription `tx`'s next frame.
async fn ws_next(
    socket: &mut Socket,
    tx: &str,
) -> TestResult<(BTreeSet<String>, BTreeSet<String>)> {
    loop {
        let MykoMessage::QueryResponse(response) = next_message(socket).await? else {
            continue;
        };
        if &*response.tx != tx {
            continue;
        }
        return Ok((
            response
                .upserts
                .iter()
                .map(|wrapped| wrapped.item.id().to_string())
                .collect(),
            response.deletes.iter().map(ToString::to_string).collect(),
        ));
    }
}

async fn mcp_connect(f: &Fixture, who: &str) -> TestResult<Socket> {
    let mut request = format!("ws://{}/myko/mcp", f.addr).into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {who}").parse()?);
    Ok(tokio_tungstenite::connect_async(request).await?.0)
}

/// Runs `code` through the MCP `execute` tool and returns its JSON result.
async fn mcp_execute(socket: &mut Socket, id: u64, code: &str) -> TestResult<Value> {
    let call = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"execute","arguments":{"code":code}}});
    socket.send(Message::Text(call.to_string().into())).await?;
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
        return Ok(result.get("result").cloned().unwrap_or(result));
    }
}

async fn mcp_ids(socket: &mut Socket, id: u64, query: &str) -> TestResult<BTreeSet<String>> {
    let code =
        format!("const r = await myko.query('{query}', {{}}); return r.items.map((x) => x.id);");
    let result = mcp_execute(socket, id, &code).await?;
    Ok(result
        .as_array()
        .ok_or_else(|| format!("no ids in {result}"))?
        .iter()
        .filter_map(|id| id.as_str().map(ToString::to_string))
        .collect())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_users_with_identical_grants_see_and_change_only_their_projects() -> TestResult {
    let (f, policy) = live_fixture().await?;

    // WebSocket: each user reads only their own project's scenes, and the
    // shared source through the project that lists it.
    let mut alice = connect(&f, "alice").await?;
    let mut bob = connect(&f, "bob").await?;
    assert_eq!(
        ws_subscribe(&mut alice, "scenes", "GetAllRlScenes", "RlScene").await?,
        ids(&["a1", "a2", "a3"])
    );
    assert_eq!(
        ws_subscribe(&mut bob, "scenes", "GetAllRlScenes", "RlScene").await?,
        ids(&["b1"])
    );
    assert_eq!(
        ws_subscribe(&mut alice, "sources", "GetAllRlSources", "RlSource").await?,
        ids(&["shared"])
    );
    assert_eq!(
        ws_subscribe(&mut bob, "sources", "GetAllRlSources", "RlSource").await?,
        ids(&["shared", "b-only"])
    );

    // MCP: the same answers through the agent surface.
    let mut alice_mcp = mcp_connect(&f, "alice").await?;
    let mut bob_mcp = mcp_connect(&f, "bob").await?;
    assert_eq!(
        mcp_ids(&mut alice_mcp, 1, "GetAllRlScenes").await?,
        ids(&["a1", "a2", "a3"])
    );
    assert_eq!(
        mcp_ids(&mut bob_mcp, 1, "GetAllRlScenes").await?,
        ids(&["b1"])
    );
    assert_eq!(
        mcp_ids(&mut alice_mcp, 2, "GetAllRlSources").await?,
        ids(&["shared"])
    );
    assert_eq!(
        mcp_ids(&mut bob_mcp, 2, "GetAllRlSources").await?,
        ids(&["shared", "b-only"])
    );

    // A move into a project the caller cannot edit is refused and persists
    // nothing. alice cannot read `b`, so the refusal does not reveal it.
    let tx = "move-a1";
    send(
        &mut alice,
        &MykoMessage::Command(WrappedCommand {
            command: json!({ "tx": tx, "id": "a1", "to": "b" }),
            command_id: "MoveRlSceneTo".into(),
        }),
    )
    .await?;
    let refusal = loop {
        match next_message(&mut alice).await? {
            MykoMessage::CommandError(error) if error.tx == tx => break error.message,
            MykoMessage::CommandResponse(response) if response.tx == tx => {
                panic!("the move was accepted: {:?}", response.response)
            }
            _ => {}
        }
    };
    assert!(refusal.contains("not found"), "{refusal}");
    assert_eq!(
        f.stored("RlScene", "a1")
            .and_then(|row| row.get("projectId").cloned()),
        Some(json!("a")),
        "a1 stays in project a"
    );

    // Revocation: alice's open subscription drops project `a`'s rows and
    // then stays silent about writes to it. MCP reads follow at once.
    policy.remove("alice", "a");
    let (upserts, deletes) = ws_next(&mut alice, "scenes").await?;
    assert_eq!((upserts, deletes), (ids(&[]), ids(&["a1", "a2", "a3"])));
    assert_eq!(
        mcp_ids(&mut alice_mcp, 3, "GetAllRlScenes").await?,
        ids(&[])
    );

    let ctx = f.server.ctx();
    ctx.set(&RlScene {
        id: "a4".into(),
        project_id: "a".into(),
        name: "a4".into(),
    })?;
    ctx.settle();
    // bob's subscription is a later-ordered witness: once his frame for
    // b2 arrives, any frame alice would get for a4 has been sent.
    ctx.set(&RlScene {
        id: "b2".into(),
        project_id: "b".into(),
        name: "b2".into(),
    })?;
    ctx.settle();
    assert_eq!(ws_next(&mut bob, "scenes").await?.0, ids(&["b2"]));
    let silent = timeout(Duration::from_millis(300), ws_next(&mut alice, "scenes")).await;
    assert!(
        silent.is_err(),
        "alice received {silent:?} after revocation"
    );
    Ok(())
}
