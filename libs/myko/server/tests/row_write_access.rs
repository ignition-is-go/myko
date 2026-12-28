//! Row-level write gating: every write path refuses a row write the
//! caller's access does not allow, at commit, and persists nothing of it.
#![allow(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]

use myko::{
    prelude::*,
    wire::{MEvent, MEventType, MykoMessage, WrappedCommand},
};
use myko_auth::AuthSession;
use myko_server::mcp::exec::Executor;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

mod row_access_fixture;
use row_access_fixture::{
    Fixture, Policy, RlProjectSource, RlScene, RlSource, RlTake, Socket, TestResult, connect,
    fixture, identity, next_message, project::RlProjectId, scene::GetAllRlScenes,
    scene::GetRlSceneById, scene::RlSceneId, send, send_binary, source::RlSourceId,
};

/// A custom command: no access code, the write gate decides.
#[myko_command]
pub struct MoveRlScene {
    pub id: RlSceneId,
    pub to: RlProjectId,
}
impl CommandHandler for MoveRlScene {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let scene = load_scene(&ctx, &self.id)?;
        ctx.emit_set(&RlScene {
            project_id: self.to,
            ..(*scene).clone()
        })
    }
}

/// The same move, made as the server.
#[myko_command]
pub struct AdoptRlScene {
    pub id: RlSceneId,
    pub to: RlProjectId,
}
impl CommandHandler for AdoptRlScene {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let scene = load_scene(&ctx, &self.id)?;
        ctx.as_system("fixture: adoption is an administrative move")
            .emit_set(&RlScene {
                project_id: self.to,
                ..(*scene).clone()
            })
    }
}

/// How many scenes the caller reads and how many the server holds, and
/// whether each reads the scene `id`.
#[myko_command(SceneReads)]
pub struct ReadRlScenes {
    pub id: RlSceneId,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneReads {
    pub caller: (usize, bool),
    pub server: (usize, bool),
}
impl CommandHandler for ReadRlScenes {
    fn execute(self, ctx: CommandContext) -> Result<SceneReads, CommandError> {
        let reads = |ctx: &CommandContext| -> Result<(usize, bool), CommandError> {
            Ok((
                ctx.exec_query(GetAllRlScenes {})?.len(),
                ctx.exec_report(GetRlSceneById {
                    id: self.id.clone(),
                })?
                .is_some(),
            ))
        };
        Ok(SceneReads {
            caller: reads(&ctx)?,
            server: reads(&ctx.as_system("fixture: the server counts every scene"))?,
        })
    }
}

/// A source and the join that lists it, created in one write.
#[myko_command]
pub struct CreateRlSourceIn {
    pub id: RlSourceId,
    pub project: RlProjectId,
}
impl CommandHandler for CreateRlSourceIn {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let source: Arc<dyn AnyItem> = Arc::new(RlSource {
            id: self.id.clone(),
            url: "new".into(),
        });
        let join: Arc<dyn AnyItem> = Arc::new(RlProjectSource {
            id: format!("{}-{}", self.project, self.id).into(),
            project_id: self.project,
            source_id: self.id,
        });
        ctx.emit_set_any_batch([source, join])
    }
}

fn load_scene(ctx: &CommandContext, id: &RlSceneId) -> Result<Arc<RlScene>, CommandError> {
    ctx.exec_report(GetRlSceneById { id: id.clone() })?
        .ok_or_else(|| CommandError::new(ctx.tx(), ctx.command_id.to_string(), "not found"))
}

/// The command's result, or the message of its error.
async fn command(
    socket: &mut Socket,
    command_id: &str,
    mut args: Value,
) -> TestResult<Result<Value, String>> {
    let tx = format!("{command_id}-{args}");
    args.as_object_mut()
        .ok_or("args")?
        .insert("tx".into(), json!(tx));
    send(
        socket,
        &MykoMessage::Command(WrappedCommand {
            command: args,
            command_id: command_id.into(),
        }),
    )
    .await?;
    loop {
        match next_message(socket).await? {
            MykoMessage::CommandResponse(response) if response.tx == tx => {
                return Ok(Ok(response.response));
            }
            MykoMessage::CommandError(error) if error.tx == tx => return Ok(Err(error.message)),
            _ => {}
        }
    }
}

fn project_of(f: &Fixture, scene: &str) -> Option<Value> {
    f.stored("RlScene", scene)?.get("projectId").cloned()
}

async fn eventually(mut done: impl FnMut() -> bool) -> TestResult {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

fn refused_as_forbidden(result: Result<Value, String>) -> String {
    let message = result.expect_err("the write was refused");
    assert!(message.contains("forbidden: "), "{message}");
    message
}

fn refused_as_missing(result: Result<Value, String>, row: &str) {
    let message = result.expect_err("the write was refused");
    assert!(
        message.contains("not found") && !message.contains("forbidden"),
        "{message}"
    );
    assert!(message.contains(row), "{message}");
}

#[tokio::test]
async fn a_custom_command_cannot_move_a_row_into_a_project_the_caller_cannot_edit() -> TestResult {
    let f = fixture().await?;
    // dana reads `b` but cannot edit it: she is told why.
    let mut dana = connect(&f, "dana").await?;
    let message = refused_as_forbidden(
        command(&mut dana, "MoveRlScene", json!({ "id": "a1", "to": "b" })).await?,
    );
    assert!(message.contains("Destination"), "{message}");
    // alice cannot read `b`: the refusal does not reveal it.
    let mut alice = connect(&f, "alice").await?;
    refused_as_missing(
        command(&mut alice, "MoveRlScene", json!({ "id": "a1", "to": "b" })).await?,
        "a1",
    );
    assert_eq!(project_of(&f, "a1"), Some(json!("a")), "nothing persisted");
    Ok(())
}

#[tokio::test]
async fn generated_setters_and_deletes_are_refused_on_rows_the_caller_cannot_edit() -> TestResult {
    let f = fixture().await?;
    let mut dana = connect(&f, "dana").await?;
    refused_as_forbidden(
        command(
            &mut dana,
            "SetRlSceneName",
            json!({ "id": "b1", "name": "x" }),
        )
        .await?,
    );
    refused_as_forbidden(command(&mut dana, "DeleteRlScene", json!({ "id": "b1" })).await?);
    refused_as_forbidden(command(&mut dana, "DeleteRlScenes", json!({ "ids": ["b1"] })).await?);
    let b1 = f.stored("RlScene", "b1").expect("b1 survives");
    assert_eq!(b1.get("name"), Some(&json!("b1")));
    Ok(())
}

/// Access to a root is changed by whoever may write the row that is the root.
/// This server is joined to no network, so a caller who passes the gate is
/// told that, and one who does not is told what the gate says.
#[tokio::test]
async fn access_to_a_root_is_changed_only_by_who_may_write_its_row() -> TestResult {
    let f = fixture().await?;
    let to = "ed25519:0000000000000000000000000000000000000000000000000000000000000000";
    let give =
        |root: &str| json!({ "rootType": "RlProject", "rootId": root, "to": to, "write": true });
    let remove = |root: &str| json!({ "rootType": "RlProject", "rootId": root, "to": to });
    // dana reads `b` and cannot edit it.
    let mut dana = connect(&f, "dana").await?;
    refused_as_forbidden(command(&mut dana, "GiveRootAccess", give("b")).await?);
    refused_as_forbidden(command(&mut dana, "RemoveRootAccess", remove("b")).await?);
    // alice cannot read `b`: the refusal does not reveal it.
    let mut alice = connect(&f, "alice").await?;
    refused_as_missing(command(&mut alice, "GiveRootAccess", give("b")).await?, "b");
    refused_as_missing(
        command(&mut alice, "RemoveRootAccess", remove("b")).await?,
        "b",
    );
    refused_as_missing(
        command(&mut alice, "GiveRootAccess", give("none")).await?,
        "none",
    );
    // Who may write the row passes the gate: alice on `a`, and an administrator.
    let mut admin = connect(&f, "admin").await?;
    for result in [
        command(&mut alice, "GiveRootAccess", give("a")).await?,
        command(&mut alice, "RemoveRootAccess", remove("a")).await?,
        command(&mut admin, "GiveRootAccess", give("b")).await?,
    ] {
        let message = result.expect_err("no network");
        assert!(message.contains("not joined to a network"), "{message}");
    }
    Ok(())
}

#[tokio::test]
async fn allowed_writes_succeed() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    command(
        &mut alice,
        "SetRlSceneName",
        json!({ "id": "a1", "name": "renamed" }),
    )
    .await?
    .expect("alice edits a");
    assert_eq!(
        f.stored("RlScene", "a1")
            .and_then(|row| row.get("name").cloned()),
        Some(json!("renamed"))
    );
    command(&mut alice, "DeleteRlScene", json!({ "id": "a2" }))
        .await?
        .expect("alice deletes in a");
    assert!(f.stored("RlScene", "a2").is_none());
    let mut erin = connect(&f, "erin").await?;
    command(&mut erin, "MoveRlScene", json!({ "id": "a3", "to": "b" }))
        .await?
        .expect("erin edits both projects");
    assert_eq!(project_of(&f, "a3"), Some(json!("b")));
    Ok(())
}

#[tokio::test]
async fn a_system_write_is_not_checked() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    command(&mut alice, "AdoptRlScene", json!({ "id": "a1", "to": "b" }))
        .await?
        .expect("as_system writes as the server");
    assert_eq!(project_of(&f, "a1"), Some(json!("b")));
    Ok(())
}

#[tokio::test]
async fn a_system_read_is_not_filtered() -> TestResult {
    let f = fixture().await?;
    // alice reads the three scenes of `a` and not `b1`.
    let mut alice = connect(&f, "alice").await?;
    let reads = command(&mut alice, "ReadRlScenes", json!({ "id": "b1" }))
        .await?
        .expect("the command runs");
    assert_eq!(
        reads,
        json!({ "caller": [3, false], "server": [4, true] }),
        "as_system reads as the server; the caller's own reads stay filtered"
    );
    Ok(())
}

#[tokio::test]
async fn a_shared_row_needs_every_project_that_lists_it() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    refused_as_forbidden(
        command(
            &mut alice,
            "SetRlSourceUrl",
            json!({ "id": "shared", "url": "x" }),
        )
        .await?,
    );
    assert_eq!(
        f.stored("RlSource", "shared")
            .and_then(|row| row.get("url").cloned()),
        Some(json!("shared"))
    );
    let mut erin = connect(&f, "erin").await?;
    command(
        &mut erin,
        "SetRlSourceUrl",
        json!({ "id": "shared", "url": "x" }),
    )
    .await?
    .expect("erin edits both projects");

    // A new source is placed by the join written with it.
    command(
        &mut alice,
        "CreateRlSourceIn",
        json!({ "id": "fresh", "project": "a" }),
    )
    .await?
    .expect("the join in the same write places the source in a");
    assert!(f.stored("RlSource", "fresh").is_some());
    refused_as_missing(
        command(
            &mut alice,
            "CreateRlSourceIn",
            json!({ "id": "stray", "project": "b" }),
        )
        .await?,
        "stray",
    );
    assert!(f.stored("RlSource", "stray").is_none());
    assert!(f.stored("RlProjectSource", "b-stray").is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_reports_an_unreadable_target_as_missing() -> TestResult {
    let f = fixture().await?;
    let session = |who: &str| -> TestResult<Executor> {
        Ok(Executor::External {
            ctx: Arc::new(f.server.ctx()),
            session: AuthSession::new(identity(who)?, Arc::new(Policy)),
        })
    };
    let args = json!({ "id": "a1", "to": "b" });
    refused_as_missing(
        session("alice")?
            .execute_command("MoveRlScene", args.clone())
            .await,
        "a1",
    );
    refused_as_forbidden(session("dana")?.execute_command("MoveRlScene", args).await);
    assert_eq!(project_of(&f, "a1"), Some(json!("a")));
    Ok(())
}

fn scene(id: &str, project: &str) -> RlScene {
    RlScene {
        id: id.into(),
        project_id: project.into(),
        name: id.into(),
    }
}

fn set(item: &impl Eventable) -> MykoMessage {
    MykoMessage::Event(MEvent::from_item(item, MEventType::SET, "client"))
}

#[tokio::test]
async fn client_events_are_refused_on_rows_the_caller_cannot_edit() -> TestResult {
    let f = fixture().await?;
    let mut dana = connect(&f, "dana").await?;
    for binary in [false, true] {
        let deliver = async |socket: &mut Socket, message: MykoMessage| {
            if binary {
                send_binary(socket, &message).await
            } else {
                send(socket, &message).await
            }
        };
        let denied = format!("dana-{binary}");
        deliver(&mut dana, set(&scene("b1", "a"))).await?;
        deliver(&mut dana, set(&scene(&denied, "b"))).await?;
        deliver(
            &mut dana,
            MykoMessage::Event(MEvent::del(&scene("b1", "b"), "client")),
        )
        .await?;
        let allowed = format!("allowed-{binary}");
        deliver(&mut dana, set(&scene(&allowed, "a"))).await?;
        eventually(|| f.stored("RlScene", &allowed).is_some()).await?;
        assert!(f.stored("RlScene", &denied).is_none(), "binary={binary}");
        assert_eq!(project_of(&f, "b1"), Some(json!("b")), "binary={binary}");
    }
    Ok(())
}

#[tokio::test]
async fn buffered_client_events_are_checked_for_their_own_writer() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    let mut bob = connect(&f, "bob").await?;
    let take = |id: &str, project: &str| RlTake {
        id: id.into(),
        project_id: project.into(),
    };
    send(&mut alice, &set(&take("alice-in-b", "b"))).await?;
    send(&mut bob, &set(&take("bob-in-b", "b"))).await?;
    eventually(|| f.stored("RlTake", "bob-in-b").is_some()).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.stored("RlTake", "alice-in-b").is_none());
    Ok(())
}
