//! Spike only. Two server processes on this machine, each on its own journal
//! and with types of its own, share one root: rows cross, a grant that is
//! removed at one stops a read at the other, and both come back after a
//! kill.
//!
//! `JOIN_SPIKE_SCRATCH` names the folder for the journals and the logs.

use std::{
    collections::BTreeSet,
    io::Write as _,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use futures_util::{SinkExt as _, StreamExt as _};
use join_spike_project::{SpikeNote, SpikeProject};
use join_spike_shelf::ShelfClip;
use join_spike_stage::StageCue;
use myko::{
    common::to_value::ToValue as _,
    item::Eventable,
    wire::{MEvent, MEventType, MykoMessage, query::WrappedQuery},
};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() % 100_000_000)
}

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A server process. Dropping it kills it.
struct Server {
    child: Child,
    folder: PathBuf,
    ws: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Server {
    fn start(binary: &str, folder: &Path, ws: u16, iroh: u16, more: &[String]) -> Outcome<Self> {
        std::fs::create_dir_all(folder)?;
        std::fs::remove_file(folder.join("status.json")).ok();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(folder.join("log"))?;
        let mut command = Command::new(binary);
        command
            .args(["--folder", &folder.to_string_lossy()])
            .args(["--ws", &format!("127.0.0.1:{ws}")])
            .args(["--iroh-port", &iroh.to_string()])
            .args(more)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log);
        // It ends with this process, writes no core and no file past 1 GiB,
        // and has ten minutes of processor time.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                let limit = |what, most| {
                    let limit = libc::rlimit {
                        rlim_cur: most,
                        rlim_max: most,
                    };
                    libc::setrlimit(what, &limit);
                };
                limit(libc::RLIMIT_CORE, 0);
                limit(libc::RLIMIT_FSIZE, 1 << 30);
                limit(libc::RLIMIT_CPU, 600);
                Ok(())
            });
        }
        Ok(Self {
            child: command.spawn()?,
            folder: folder.to_owned(),
            ws,
        })
    }

    fn status(&self) -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(self.folder.join("status.json")).ok()?).ok()
    }

    /// Waits until the status says so.
    async fn until(&self, what: &str, check: impl Fn(&Value) -> bool) -> Outcome<Value> {
        let since = Instant::now();
        loop {
            if let Some(status) = self.status()
                && check(&status)
            {
                return Ok(status);
            }
            if since.elapsed() > Duration::from_secs(40) {
                return Err(format!("not within 40 s: {what}. Status: {:?}", self.status()).into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn order(&mut self, line: &str) -> Outcome {
        let stdin = self.child.stdin.as_mut().ok_or("no stdin")?;
        writeln!(stdin, "{line}")?;
        Ok(stdin.flush()?)
    }

    fn kill(mut self) -> Outcome {
        // SIGKILL, with nothing flushed and nothing closed.
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    async fn connect(&self, token: &str) -> Outcome<Socket> {
        let since = Instant::now();
        loop {
            let mut request = format!("ws://127.0.0.1:{}/myko", self.ws).into_client_request()?;
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse()?);
            match tokio_tungstenite::connect_async(request).await {
                Ok((socket, _)) => return Ok(socket),
                Err(error) if since.elapsed() > Duration::from_secs(10) => return Err(error.into()),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }

    async fn set(&self, token: &str, item: &impl Eventable) -> Outcome {
        self.event(token, MEvent::from_item(item, MEventType::SET, "client"))
            .await
    }

    async fn del(&self, token: &str, item: &impl Eventable) -> Outcome {
        self.event(token, MEvent::del(item, "client")).await
    }

    async fn event(&self, token: &str, event: MEvent) -> Outcome {
        let mut socket = self.connect(token).await?;
        let message = MykoMessage::Event(event);
        send(&mut socket, &message).await?;
        // A frame that is sent is not a frame that was taken.
        tokio::time::sleep(Duration::from_millis(100)).await;
        socket.close(None).await.ok();
        Ok(())
    }

    /// What one query shows `token` now: the rows by id.
    async fn rows(&self, token: &str, query: &str, ty: &str) -> Outcome<Vec<Value>> {
        let mut socket = self.connect(token).await?;
        subscribe(&mut socket, query, ty, "once").await?;
        let (rows, _) = next_frame(&mut socket, "once").await?;
        socket.close(None).await.ok();
        Ok(rows)
    }

    /// Waits until the query shows what `check` wants.
    async fn until_rows(
        &self,
        token: &str,
        query: &str,
        ty: &str,
        what: &str,
        check: impl Fn(&[Value]) -> bool,
    ) -> Outcome<(Vec<Value>, Duration)> {
        let since = Instant::now();
        loop {
            let rows = self.rows(token, query, ty).await?;
            if check(&rows) {
                return Ok((rows, since.elapsed()));
            }
            if since.elapsed() > Duration::from_secs(30) {
                return Err(format!("not within 30 s: {what}. Rows: {rows:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn send(socket: &mut Socket, message: &MykoMessage) -> Outcome {
    socket
        .send(Message::Text(serde_json::to_string(message)?.into()))
        .await?;
    Ok(())
}

async fn subscribe(socket: &mut Socket, query: &str, ty: &str, tx: &str) -> Outcome {
    send(
        socket,
        &MykoMessage::Query(WrappedQuery {
            query: json!({ "tx": tx }),
            query_id: query.into(),
            query_item_type: ty.into(),
            window: None,
        }),
    )
    .await
}

/// The next frame of subscription `tx`: the rows it adds, and the ids it
/// takes away.
async fn next_frame(socket: &mut Socket, tx: &str) -> Outcome<(Vec<Value>, BTreeSet<String>)> {
    loop {
        let frame = timeout(Duration::from_secs(20), socket.next())
            .await?
            .ok_or("socket closed")??;
        let message: MykoMessage = match frame {
            Message::Text(text) => serde_json::from_str(&text)?,
            Message::Binary(bytes) => ciborium_free(&bytes)?,
            _ => continue,
        };
        let MykoMessage::QueryResponse(response) = message else {
            continue;
        };
        if &*response.tx != tx {
            continue;
        }
        return Ok((
            response
                .upserts
                .iter()
                .map(|wrapped| wrapped.item.to_value())
                .collect(),
            response.deletes.iter().map(ToString::to_string).collect(),
        ));
    }
}

/// The spike asks for text frames, so a binary one is not read.
fn ciborium_free(_: &[u8]) -> Outcome<MykoMessage> {
    Err("a binary frame".into())
}

fn ids(rows: &[Value]) -> BTreeSet<String> {
    rows.iter()
        .filter_map(|row| row.get("id")?.as_str().map(ToOwned::to_owned))
        .collect()
}

fn free_port() -> Outcome<u16> {
    Ok(std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn text(status: &Value, name: &str) -> Outcome<String> {
    Ok(status
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("the status has no {name}"))?
        .to_owned())
}

fn count(status: &Value, ty: &str) -> u64 {
    status["rows_in_node"][ty].as_u64().unwrap_or(0)
}

fn is_joined(status: &Value) -> bool {
    status["ready"] == true
        && status["complete"] == true
        && status["peers"]
            .as_array()
            .is_some_and(|peers| peers.iter().any(|peer| peer["connected"] == true))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn two_servers_share_one_root() -> Outcome {
    let scratch = std::env::var_os("JOIN_SPIKE_SCRATCH")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from)
        .join(format!("join-spike-{}", std::process::id()));
    std::fs::create_dir_all(&scratch)?;
    let (stage_bin, shelf_bin) = (
        env!("CARGO_BIN_EXE_stage_server"),
        env!("CARGO_BIN_EXE_shelf_server"),
    );
    let (stage_folder, shelf_folder) = (scratch.join("stage"), scratch.join("shelf"));
    let (stage_ws, shelf_ws) = (free_port()?, free_port()?);
    let (stage_iroh, shelf_iroh) = (free_port()?, free_port()?);

    // The key of the second node, which the first puts on the owner's list.
    let printed = Command::new(shelf_bin)
        .args(["--folder", &shelf_folder.to_string_lossy(), "--print-key"])
        .output()?;
    let printed = String::from_utf8(printed.stdout)?;
    let mut printed = printed.split_whitespace();
    let shelf_key = printed.next().ok_or("no node key")?.to_owned();
    let shelf_endpoint = printed.next().ok_or("no endpoint id")?.to_owned();

    // Each is told where the other is, so whichever starts later dials.
    let one_sided = std::env::var_os("JOIN_SPIKE_ONE_DIALS").is_some();
    let mut stage_args = vec!["--member".to_owned(), shelf_key.clone()];
    if !one_sided {
        stage_args.push("--peer".to_owned());
        stage_args.push(format!("{shelf_key},{shelf_endpoint},{shelf_iroh}"));
    }
    let mut stage = Server::start(stage_bin, &stage_folder, stage_ws, stage_iroh, &stage_args)?;
    let founded = stage.until("the first server is ready", |s| s["ready"] == true).await?;
    let (owner, project) = (text(&founded, "owner")?, text(&founded, "project")?);
    let shelf_args = vec![
        "--roots".to_owned(),
        format!("{owner},{project}"),
        "--peer".to_owned(),
        format!(
            "{},{},{stage_iroh}",
            text(&founded, "node")?,
            text(&founded, "endpoint")?
        ),
    ];
    let shelf = Server::start(shelf_bin, &shelf_folder, shelf_ws, shelf_iroh, &shelf_args)?;
    let joined = Instant::now();
    shelf.until("the second server joined", is_joined).await?;
    println!("joined after {:?}", joined.elapsed());

    // 1. A row written at one shows in a query at the other.
    let show = |name: &str, stage_note: Option<&str>, shelf_note: Option<&str>| SpikeProject {
        id: project.as_str().into(),
        name: name.into(),
        stage_note: stage_note.map(Into::into),
        shelf_note: shelf_note.map(Into::into),
    };
    stage.set("alice", &show("show", None, None)).await?;
    let cue = |id: &str| StageCue {
        id: id.into(),
        project_id: project.as_str().into(),
        name: id.into(),
    };
    stage.set("alice", &cue("cue-1")).await?;
    let (_, took) = shelf
        .until_rows("alice", "GetAllSpikeProjects", "SpikeProject", "the project at the second", |rows| {
            rows.iter().any(|row| row["name"] == "show")
        })
        .await?;
    println!("the project showed at the second server after {took:?}");

    // 2. Each has a type that the other does not know.
    let clip = |id: &str| ShelfClip {
        id: id.into(),
        project_id: project.as_str().into(),
        title: id.into(),
    };
    shelf.set("alice", &clip("clip-1")).await?;
    let at_stage = stage
        .until("the first holds the other's row", |s| count(s, "ShelfClip") == 1)
        .await?;
    let at_shelf = shelf
        .until("the second holds the other's row", |s| count(s, "StageCue") == 1)
        .await?;
    println!(
        "rows of a type that is not linked: held in the node {} and {}, handed to the server {} and {}",
        count(&at_stage, "ShelfClip"),
        count(&at_shelf, "StageCue"),
        at_stage["applied_of_unknown_type"],
        at_shelf["applied_of_unknown_type"],
    );
    assert_eq!(
        ids(&shelf.rows("alice", "GetAllShelfClips", "ShelfClip").await?),
        BTreeSet::from(["clip-1".to_owned()])
    );
    assert_eq!(
        ids(&stage.rows("alice", "GetAllStageCues", "StageCue").await?),
        BTreeSet::from(["cue-1".to_owned()])
    );

    // 3. Both write the one row that both know, each a field of its own, at
    // the same time and as whole rows.
    let from_stage = show("show", Some("from the stage"), None);
    let from_shelf = show("show", None, Some("from the shelf"));
    let (one, other) = tokio::join!(
        stage.set("alice", &from_stage),
        shelf.set("alice", &from_shelf),
    );
    one?;
    other?;
    let both = |rows: &[Value]| {
        rows.iter().any(|row| {
            row["stageNote"] == "from the stage" && row["shelfNote"] == "from the shelf"
        })
    };
    let merged_at_stage = stage
        .until_rows("alice", "GetAllSpikeProjects", "SpikeProject", "both notes at the first", both)
        .await;
    let merged_at_shelf = shelf
        .until_rows("alice", "GetAllSpikeProjects", "SpikeProject", "both notes at the second", both)
        .await;
    println!(
        "two writers of one row keep both fields: {} and {}",
        merged_at_stage.is_ok(),
        merged_at_shelf.is_ok()
    );
    if let (Err(first), Err(second)) = (&merged_at_stage, &merged_at_shelf) {
        println!("  first: {first}\n  second: {second}");
    }

    // 4. A grant written at the first lets bob read at the second, and its
    // removal stops him, on a subscription that stays open.
    let mut bob = shelf.connect("bob").await?;
    subscribe(&mut bob, "GetAllSpikeProjects", "SpikeProject", "bob").await?;
    let (first, _) = next_frame(&mut bob, "bob").await?;
    assert!(first.is_empty(), "bob read before any grant: {first:?}");
    let granted = Instant::now();
    println!("[{:>8} ms] the grant is ordered", now_ms());
    stage.order("grant-bob")?;
    let (rows, _) = next_frame(&mut bob, "bob").await?;
    println!("[{:>8} ms] the open query shows the project", now_ms());
    assert_eq!(ids(&rows), BTreeSet::from([project.clone()]));
    println!("the grant reached the open query at the second after {:?}", granted.elapsed());
    let removed = Instant::now();
    println!("[{:>8} ms] the removal is ordered", now_ms());
    stage.order("remove-bob")?;
    let (rows, gone) = next_frame(&mut bob, "bob").await?;
    println!("[{:>8} ms] the open query lost the project", now_ms());
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(gone, BTreeSet::from([project.clone()]));
    println!("the removal stopped the open query at the second after {:?}", removed.elapsed());
    assert!(
        shelf
            .rows("bob", "GetAllSpikeProjects", "SpikeProject")
            .await?
            .is_empty(),
        "a new query of bob still reads"
    );
    bob.close(None).await.ok();

    // 5. The first is killed. The second writes on. The first comes back
    // behind, and catches up.
    stage.kill()?;
    shelf.set("alice", &clip("clip-2")).await?;
    shelf
        .set("alice", &show("renamed while the first was down", Some("from the stage"), Some("from the shelf")))
        .await?;
    let stage = Server::start(stage_bin, &stage_folder, stage_ws, stage_iroh, &stage_args)?;
    let back = Instant::now();
    stage.until("the first is back and joined", is_joined).await?;
    println!("the first server was connected again {:?} after its start", back.elapsed());
    let (rows, _) = stage
        .until_rows("alice", "GetAllSpikeProjects", "SpikeProject", "the first caught up", |rows| {
            rows.iter().any(|row| row["name"] == "renamed while the first was down")
        })
        .await?;
    println!("the first server caught up {:?} after its start: {rows:?}", back.elapsed());
    assert_eq!(
        ids(&stage.rows("alice", "GetAllStageCues", "StageCue").await?),
        BTreeSet::from(["cue-1".to_owned()]),
        "the first lost its own row in the kill"
    );
    stage
        .until("the first holds what the second wrote meanwhile", |s| count(s, "ShelfClip") == 2)
        .await?;
    assert!(
        stage.rows("bob", "GetAllSpikeProjects", "SpikeProject").await?.is_empty(),
        "the removal did not hold over the kill"
    );

    // 6. The second is killed. The first writes on. The second comes back.
    shelf.kill()?;
    stage.set("alice", &cue("cue-2")).await?;
    let shelf = Server::start(shelf_bin, &shelf_folder, shelf_ws, shelf_iroh, &shelf_args)?;
    let back = Instant::now();
    shelf.until("the second is back and joined", is_joined).await?;
    println!("the second server was connected again {:?} after its start", back.elapsed());
    shelf
        .until("the second holds what the first wrote meanwhile", |s| count(s, "StageCue") == 2)
        .await?;
    assert_eq!(
        ids(&shelf.rows("alice", "GetAllShelfClips", "ShelfClip").await?),
        BTreeSet::from(["clip-1".to_owned(), "clip-2".to_owned()]),
        "the second lost its own rows in the kill"
    );
    for (name, server) in [("first", &stage), ("second", &shelf)] {
        let status = server.status().ok_or("no status")?;
        assert_eq!(status["writes_failed"], 0, "{name}");
    }

    // 7. A probe, with no assertion: a second project row has a child of
    // each type, and is deleted at the first. Which node writes which
    // removals?
    let second = SpikeProject {
        id: "project-2".into(),
        name: "a project to delete".into(),
        stage_note: None,
        shelf_note: None,
    };
    stage.set("alice", &second).await?;
    shelf
        .until_rows("alice", "GetAllSpikeProjects", "SpikeProject", "the second project", |rows| {
            rows.len() == 2
        })
        .await?;
    stage
        .set(
            "alice",
            &SpikeNote {
                id: "note-x".into(),
                project_id: "project-2".into(),
                text: "a child that both know".into(),
            },
        )
        .await?;
    stage
        .set(
            "alice",
            &StageCue {
                id: "cue-x".into(),
                project_id: "project-2".into(),
                name: "a child that only the first knows".into(),
            },
        )
        .await?;
    shelf
        .set(
            "alice",
            &ShelfClip {
                id: "clip-x".into(),
                project_id: "project-2".into(),
                title: "a child that only the second knows".into(),
            },
        )
        .await?;
    shelf
        .until_rows("alice", "GetAllSpikeNotes", "SpikeNote", "the note at the second", |rows| {
            rows.len() == 1
        })
        .await?;
    stage
        .until("the first holds the clip", |s| count(s, "ShelfClip") == 3)
        .await?;
    let wrote_before: Vec<Value> = [&stage, &shelf]
        .iter()
        .map(|server| server.status().map_or(Value::Null, |status| status["wrote"].clone()))
        .collect();
    stage.del("alice", &second).await?;
    let emptied = shelf
        .until("the clip of the deleted project is gone from both nodes", |s| {
            count(s, "ShelfClip") == 2 && count(s, "SpikeNote") == 0 && count(s, "StageCue") == 2
        })
        .await;
    println!("probe, cascade: every child is gone at the second: {}", emptied.is_ok());
    tokio::time::sleep(Duration::from_secs(3)).await;
    for ((name, server), before) in [("first", &stage), ("second", &shelf)].into_iter().zip(wrote_before) {
        let status = server.status().ok_or("no status")?;
        println!(
            "probe, cascade, {name}: wrote before {before} and after {}, rows left in the node {}",
            status["wrote"], status["rows_in_node"]
        );
    }

    // 8. A probe, with no assertion: the first is put back to an older copy
    // of its journal, and then writes.
    stage.kill()?;
    let old = scratch.join("stage-old.redb");
    std::fs::copy(stage_folder.join("journal.redb"), &old)?;
    let stage = Server::start(stage_bin, &stage_folder, stage_ws, stage_iroh, &stage_args)?;
    stage.until("the first is back", is_joined).await?;
    stage.set("alice", &cue("cue-3")).await?;
    shelf
        .until("the second holds the row that the first will lose", |s| count(s, "StageCue") == 3)
        .await?;
    stage.kill()?;
    std::fs::copy(&old, stage_folder.join("journal.redb"))?;
    let stage = Server::start(stage_bin, &stage_folder, stage_ws, stage_iroh, &stage_args)?;
    let restored = stage.until("the first is back on the older copy", is_joined).await;
    println!("probe, older copy: started and joined: {}", restored.is_ok());
    let got_back = stage
        .until("the first has its lost row from the second", |s| count(s, "StageCue") == 3)
        .await;
    println!("probe, older copy: its own lost row came back from the peer: {}", got_back.is_ok());
    stage.set("alice", &cue("cue-4")).await?;
    let crossed = shelf
        .until("the write after the restore reached the second", |s| count(s, "StageCue") == 4)
        .await;
    println!("probe, older copy: a write after the restore reached the peer: {}", crossed.is_ok());
    for (name, server) in [("first", &stage), ("second", &shelf)] {
        let status = server.status().ok_or("no status")?;
        println!(
            "probe, older copy, {name}: refused {} failed {} peers {} rows {}",
            status["refused"], status["writes_failed"], status["peers"], status["rows_in_node"]
        );
    }

    // 9. The same, and the first writes at once, before it has heard from
    // the second what it lost.
    stage.kill()?;
    std::fs::copy(&old, stage_folder.join("journal.redb"))?;
    let stage = Server::start(stage_bin, &stage_folder, stage_ws, stage_iroh, &stage_args)?;
    stage.until("the first serves again", |s| s["ready"] == true).await?;
    let before = stage.status().ok_or("no status")?;
    stage.set("alice", &cue("cue-5")).await?;
    println!(
        "probe, older copy and a write at once: the node held {} cues and was connected {} when the write was sent",
        count(&before, "StageCue"),
        before["peers"][0]["connected"]
    );
    let crossed = shelf
        .until("the early write reached the second", |s| count(s, "StageCue") == 5)
        .await;
    let whole = stage
        .until("the first has all five", |s| count(s, "StageCue") == 5)
        .await;
    println!(
        "probe, older copy and a write at once: the write reached the peer: {}, the first holds all rows: {}",
        crossed.is_ok(),
        whole.is_ok()
    );
    for (name, server) in [("first", &stage), ("second", &shelf)] {
        let status = server.status().ok_or("no status")?;
        println!(
            "probe, older copy and a write at once, {name}: refused {} failed {} gaps {} held and not shown {} peers {} rows {}",
            status["refused"], status["writes_failed"], status["gaps"], status["held_and_not_shown"], status["peers"], status["rows_in_node"]
        );
    }

    assert!(merged_at_stage.is_ok() && merged_at_shelf.is_ok(), "two writers lost a field");
    Ok(())
}
