//! The history of a protected row goes to who may read the row now. For
//! everybody else it is the history of a row that never was.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::missing_panics_doc
)]

mod row_access_fixture;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::StreamExt as _;
use myko::{
    core::capability::HistoryReading as _,
    hyphae::{Cell, CellImmutable},
    prelude::Eventable,
    query::EntityHistory,
    report::{ExportEntityTree, ReportContext},
    request::RequestContext,
    server::{
        CommittedHistoryEvent, HandlerRegistry, HistoryEntityKey, HistoryPage,
        HistoryReplayProvider,
    },
    store::StoreRegistry,
    wire::{
        MEventType, MykoMessage,
        query::{QueryWindow, QueryWindowUpdate, WrappedQuery},
    },
};
use myko_auth::{AuthSession, MykoAuthProvider};
use myko_server::MykoServer;
use row_access_fixture::{
    Fixture, LivePolicy, RlProject, RlScene, Socket, TestResult, Tokens, connect, fixture_on,
    history::MemoryHistory, identity, send,
};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

/// Longer than the rights of a connection wait to be looked at.
const LOOKED: Duration = Duration::from_millis(400);

struct Test {
    f: Fixture,
    policy: Arc<LivePolicy>,
    history: Arc<MemoryHistory>,
}

/// The rows of the fixture, each with a history of one event.
async fn start() -> TestResult<Test> {
    let history = Arc::new(MemoryHistory::default());
    start_on(history.clone(), history).await
}

/// `provider` gives the server what is recorded in `history`.
async fn start_on(
    history: Arc<MemoryHistory>,
    provider_of_history: Arc<dyn HistoryReplayProvider>,
) -> TestResult<Test> {
    let policy = Arc::new(LivePolicy::default());
    let provider = MykoAuthProvider::new(Arc::new(Tokens), policy.clone()).with_live_permissions();
    let server = MykoServer::builder()
        .with_history_replay(provider_of_history)
        .build();
    let f = fixture_on(provider, server).await?;
    for (id, project) in [("a1", "a"), ("a2", "a"), ("a3", "a"), ("b1", "b")] {
        history.record(&scene(id, project, id), MEventType::SET);
    }
    for id in ["a", "b"] {
        history.record(&project(id), MEventType::SET);
    }
    Ok(Test { f, policy, history })
}

impl Test {
    fn put(&self, row: &RlScene) -> TestResult {
        self.f.server.ctx().set(row)?;
        self.history.record(row, MEventType::SET);
        Ok(())
    }

    fn take_away(&self, row: &RlScene) -> TestResult {
        self.f.server.ctx().del(row)?;
        self.history.record(row, MEventType::DEL);
        Ok(())
    }
}

fn scene(id: &str, project: &str, name: &str) -> RlScene {
    RlScene {
        id: id.into(),
        project_id: project.into(),
        name: name.into(),
    }
}

fn project(id: &str) -> RlProject {
    RlProject {
        id: id.into(),
        name: id.into(),
    }
}

/// What one frame says: the total, the window and the names of the page in
/// its order.
#[derive(Debug, PartialEq, Eq)]
struct Page {
    total: u64,
    window: Option<(u64, u64)>,
    names: Vec<String>,
}

/// One subscription to the history of one row, on a connection of its own.
struct Reader {
    socket: Socket,
    rows: std::collections::HashMap<String, String>,
}

impl Reader {
    async fn open(t: &Test, who: &str, item_type: &str, id: &str) -> TestResult<Self> {
        Self::open_at(t, who, item_type, id, 0, 10).await
    }

    async fn open_at(
        t: &Test,
        who: &str,
        item_type: &str,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> TestResult<Self> {
        let mut socket = connect(&t.f, who).await?;
        let mut query = serde_json::to_value(EntityHistory {
            item_type: item_type.into(),
            item_id: id.into(),
        })?;
        query["tx"] = "history".into();
        let query = WrappedQuery {
            query,
            query_id: "EntityHistory".into(),
            query_item_type: "HistoryEvent".into(),
            window: Some(QueryWindow { offset, limit }),
        };
        send(&mut socket, &MykoMessage::Query(query)).await?;
        Ok(Self {
            socket,
            rows: std::collections::HashMap::new(),
        })
    }

    async fn turn_to(&mut self, offset: usize, limit: usize) -> TestResult {
        let update = QueryWindowUpdate {
            tx: "history".into(),
            window: Some(QueryWindow { offset, limit }),
        };
        send(&mut self.socket, &MykoMessage::QueryWindow(update)).await
    }

    /// The next answer.
    async fn page(&mut self) -> TestResult<Page> {
        loop {
            let message = match self.socket.next().await.ok_or("socket closed")?? {
                Message::Text(text) => serde_json::from_str::<Value>(&text)?,
                Message::Binary(bytes) => ciborium::de::from_reader(bytes.as_ref())?,
                _ => continue,
            };
            let data = &message["data"];
            let event = message["event"].as_str().unwrap_or_default();
            assert!(!event.contains("error"), "{message}");
            if event.ends_with("query-response") {
                return Ok(self.take(data));
            }
        }
    }

    fn take(&mut self, data: &Value) -> Page {
        if data["sequence"] == 0 {
            self.rows.clear();
        }
        for id in data["deletes"].as_array().into_iter().flatten() {
            self.rows.remove(id.as_str().unwrap());
        }
        for upsert in data["upserts"].as_array().into_iter().flatten() {
            let event = &upsert["item"];
            let kind = event["event"]["changeType"].as_str().unwrap();
            let name = event["event"]["item"]["name"].as_str().unwrap();
            self.rows
                .insert(event["id"].to_string(), format!("{kind} {name}"));
        }
        let order = data["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|change| change["kind"] == "windowOrder");
        let names = order
            .and_then(|order| order["ids"].as_array())
            .into_iter()
            .flatten()
            .map(|id| self.rows[id.as_str().unwrap()].clone())
            .collect();
        Page {
            total: data["totalCount"].as_u64().unwrap(),
            window: data["window"]["offset"]
                .as_u64()
                .zip(data["window"]["limit"].as_u64()),
            names,
        }
    }

    /// The last answer once nothing more comes, `None` when none came.
    async fn at_rest(&mut self) -> TestResult<Option<Page>> {
        let mut last = None;
        while let Ok(page) = tokio::time::timeout(LOOKED, self.page()).await {
            last = Some(page?);
        }
        Ok(last)
    }

    async fn close(mut self) -> TestResult {
        self.socket.close(None).await?;
        while self.socket.next().await.is_some() {}
        Ok(())
    }
}

/// The answer of `events` at the first window of [`Reader::open`].
fn page(names: &[&str]) -> Page {
    Page {
        total: u64::try_from(names.len()).unwrap(),
        window: Some((0, 10)),
        names: names.iter().map(|name| (*name).to_owned()).collect(),
    }
}

const SCENE: &str = "RlScene";

#[tokio::test]
async fn a_history_goes_to_who_may_read_the_row() -> TestResult {
    let t = start().await?;
    for (who, id, want) in [
        ("alice", "a1", page(&["SET a1"])),
        ("alice", "b1", page(&[])),
        ("alice", "no-such-row", page(&[])),
        ("bob", "a1", page(&[])),
        ("bob", "b1", page(&["SET b1"])),
        ("admin", "b1", page(&["SET b1"])),
    ] {
        let mut reader = Reader::open(&t, who, SCENE, id).await?;
        assert_eq!(reader.page().await?, want, "{who} asks for {id}");
        reader.close().await?;
    }
    for (who, id, want) in [("alice", "b", page(&[])), ("bob", "b", page(&["SET b"]))] {
        let mut reader = Reader::open(&t, who, RlProject::ENTITY_NAME_STATIC, id).await?;
        assert_eq!(reader.page().await?, want, "{who} asks for project {id}");
    }
    Ok(())
}

/// Neither the totals nor the frames tell of events that the reader does not
/// get. A window is answered as for a row that never was.
#[tokio::test]
async fn nothing_tells_of_a_history_that_is_kept_back() -> TestResult {
    let t = start().await?;
    let mut reader = Reader::open(&t, "alice", SCENE, "b1").await?;
    let mut nothing = Reader::open(&t, "alice", SCENE, "no-such-row").await?;
    assert_eq!(reader.page().await?, page(&[]));
    assert_eq!(nothing.page().await?, page(&[]));
    t.put(&scene("b1", "b", "second"))?;
    t.take_away(&scene("b1", "b", "second"))?;
    t.put(&scene("b1", "b", "third"))?;
    assert_eq!(reader.at_rest().await?, None, "a frame tells of a change");
    for asked in [&mut reader, &mut nothing] {
        asked.turn_to(1, 2).await?;
        let want = Page {
            window: Some((1, 2)),
            ..page(&[])
        };
        assert_eq!(asked.at_rest().await?, Some(want));
    }
    Ok(())
}

/// A page away from the first one is judged by the newest state too.
#[tokio::test]
async fn every_window_is_judged() -> TestResult {
    let t = start().await?;
    t.put(&scene("a1", "a", "second"))?;
    t.put(&scene("b1", "b", "second"))?;
    for (who, id, total) in [("alice", "a1", 2), ("alice", "b1", 0), ("bob", "b1", 2)] {
        let mut reader = Reader::open_at(&t, who, SCENE, id, 1, 5).await?;
        let names = if total == 0 {
            vec![]
        } else {
            vec![format!("SET {id}")]
        };
        let want = Page {
            total,
            window: Some((1, 5)),
            names,
        };
        assert_eq!(reader.page().await?, want, "{who} asks for {id}");
        let mut empty = Reader::open_at(&t, who, SCENE, id, 0, 0).await?;
        let want = Page {
            total,
            window: Some((0, 0)),
            names: vec![],
        };
        assert_eq!(
            empty.page().await?,
            want,
            "{who} asks for the total of {id}"
        );
    }
    Ok(())
}

/// The history of a deleted row goes to who could read the row as it was
/// last stored.
#[tokio::test]
async fn a_deleted_row_is_judged_as_it_was_last_stored() -> TestResult {
    let t = start().await?;
    let mut alice = Reader::open(&t, "alice", SCENE, "a1").await?;
    let mut bob = Reader::open(&t, "bob", SCENE, "a1").await?;
    assert_eq!(alice.page().await?, page(&["SET a1"]));
    assert_eq!(bob.page().await?, page(&[]));
    t.take_away(&scene("a1", "a", "a1"))?;
    assert_eq!(alice.at_rest().await?, Some(page(&["DEL a1", "SET a1"])));
    assert_eq!(bob.at_rest().await?, None);

    // The event of a deletion carries what its writer gave it.
    t.f.server.ctx().del(&scene("b1", "b", "b1"))?;
    t.history.record(&scene("b1", "a", "b1"), MEventType::DEL);
    t.history.record(&scene("b1", "a", "b1"), MEventType::DEL);
    t.history.record(&scene("b1", "a", "b1"), MEventType::DEL);
    let mut alice = Reader::open(&t, "alice", SCENE, "b1").await?;
    assert_eq!(alice.page().await?, page(&[]));
    let mut bob = Reader::open(&t, "bob", SCENE, "b1").await?;
    let want = page(&["DEL b1", "DEL b1", "DEL b1", "SET b1"]);
    assert_eq!(bob.page().await?, want);
    Ok(())
}

/// The parents of a deleted row are those of now.
#[tokio::test]
async fn a_deleted_row_without_its_parent_goes_to_who_reads_every_row() -> TestResult {
    let t = start().await?;
    t.take_away(&scene("a1", "a", "a1"))?;
    let mut alice = Reader::open(&t, "alice", SCENE, "a1").await?;
    let mut admin = Reader::open(&t, "admin", SCENE, "a1").await?;
    let whole = ["DEL a1", "SET a1"];
    assert_eq!(alice.page().await?, page(&whole));
    assert_eq!(admin.page().await?, page(&whole));
    t.f.server.ctx().del(&project("a"))?;
    assert_eq!(alice.at_rest().await?, Some(page(&[])));
    assert_eq!(admin.at_rest().await?, None);
    Ok(())
}

/// A right is of now and is for the whole history. What was written while
/// the row was out of reach comes with the row, and all of it goes with it.
#[tokio::test]
async fn a_history_moves_with_its_row() -> TestResult {
    let t = start().await?;
    let mut alice = Reader::open(&t, "alice", SCENE, "a1").await?;
    let mut bob = Reader::open(&t, "bob", SCENE, "a1").await?;
    assert_eq!(alice.page().await?, page(&["SET a1"]));
    assert_eq!(bob.page().await?, page(&[]));
    t.put(&scene("a1", "b", "moved"))?;
    assert_eq!(alice.at_rest().await?, Some(page(&[])));
    assert_eq!(bob.at_rest().await?, Some(page(&["SET moved", "SET a1"])));
    t.put(&scene("a1", "b", "hidden"))?;
    assert_eq!(alice.at_rest().await?, None);
    t.put(&scene("a1", "a", "back"))?;
    let whole = ["SET back", "SET hidden", "SET moved", "SET a1"];
    assert_eq!(alice.at_rest().await?, Some(page(&whole)));
    assert_eq!(bob.at_rest().await?, Some(page(&[])));
    Ok(())
}

#[tokio::test]
async fn an_answer_follows_a_right_that_is_taken_and_given() -> TestResult {
    let t = start().await?;
    t.policy.remove("alice", "a");
    let mut alice = Reader::open(&t, "alice", SCENE, "a1").await?;
    assert_eq!(alice.page().await?, page(&[]));
    t.policy.restore("alice", "a");
    assert_eq!(alice.at_rest().await?, Some(page(&["SET a1"])));
    t.policy.remove("alice", "a");
    t.put(&scene("a1", "a", "hidden"))?;
    assert_eq!(alice.at_rest().await?, Some(page(&[])));
    Ok(())
}

/// The history and the stores do not take a step at one moment. While they
/// differ the row has to be in reach in both.
#[tokio::test]
async fn a_history_ahead_of_the_stores_or_behind_them_is_kept_back() -> TestResult {
    let t = start().await?;
    let mut alice = Reader::open(&t, "alice", SCENE, "a1").await?;
    let mut bob = Reader::open(&t, "bob", SCENE, "a1").await?;
    assert_eq!(alice.page().await?, page(&["SET a1"]));
    assert_eq!(bob.page().await?, page(&[]));
    let moved = scene("a1", "b", "moved");
    t.history.record(&moved, MEventType::SET);
    assert_eq!(alice.at_rest().await?, Some(page(&[])));
    assert_eq!(bob.at_rest().await?, None);
    t.f.server.ctx().set(&moved)?;
    assert_eq!(alice.at_rest().await?, None);
    assert_eq!(bob.at_rest().await?, Some(page(&["SET moved", "SET a1"])));

    // The stores have deleted the row, and the history does not say yet
    // where it was last.
    t.f.server.ctx().del(&moved)?;
    assert_eq!(bob.at_rest().await?, Some(page(&[])));
    t.history.record(&moved, MEventType::DEL);
    let whole = ["DEL moved", "SET moved", "SET a1"];
    assert_eq!(bob.at_rest().await?, Some(page(&whole)));
    Ok(())
}

/// Only events that this server can read as a row say where the row was.
#[tokio::test]
async fn a_history_that_cannot_be_judged_is_kept_back() -> TestResult {
    let t = start().await?;
    let broken = serde_json::json!({ "id": "gone", "name": "gone" });
    t.history
        .record_value(SCENE, broken.clone(), MEventType::SET);
    t.history
        .record_value(SCENE, broken.clone(), MEventType::DEL);
    t.history
        .record_value("RlNoSuchType", broken, MEventType::SET);
    for (who, item_type, names) in [
        ("alice", SCENE, &[][..]),
        ("bob", SCENE, &[]),
        ("admin", SCENE, &["DEL gone", "SET gone"]),
        ("alice", "RlNoSuchType", &[]),
        ("admin", "RlNoSuchType", &["SET gone"]),
    ] {
        let mut reader = Reader::open(&t, who, item_type, "gone").await?;
        assert_eq!(
            reader.page().await?,
            page(names),
            "{who} asks for a {item_type}"
        );
    }
    Ok(())
}

/// What a report of `who` reads with.
fn report_of(t: &Test, who: &str) -> TestResult<ReportContext> {
    let ctx = Arc::new(t.f.server.ctx());
    let auth = AuthSession::new(identity(who)?, t.policy.clone());
    let request = RequestContext::from_client("report".into(), who.into(), ctx.host_id);
    Ok(ReportContext::new(
        Arc::new(request.with_auth(Some(auth))),
        ctx,
    ))
}

#[tokio::test]
async fn a_page_that_a_report_reads_is_judged() -> TestResult {
    let t = start().await?;
    let key = HistoryEntityKey::new(SCENE, "b1");
    let first = QueryWindow {
        offset: 0,
        limit: 10,
    };
    for (who, total) in [("alice", 0), ("bob", 1), ("admin", 1)] {
        let page = report_of(&t, who)?.entity_history_page(&key, &first)?;
        assert_eq!(
            (page.total_count, page.events.len()),
            (total, total),
            "{who}"
        );
    }
    let system = report_of(&t, "alice")?.as_system("the report shows a count of its own");
    assert_eq!(system.entity_history_page(&key, &first)?.total_count, 1);
    Ok(())
}

/// The ids of the tree under `a` as it was after the event `until`.
fn tree(t: &Test, who: &str, until: i64) -> TestResult<Vec<String>> {
    let export = ExportEntityTree {
        root_type: "RlProject".into(),
        root_id: "a".into(),
        as_of: Some(until.to_string().into()),
    };
    let rows = export.try_export(&report_of(t, who)?, &[])?;
    let mut ids: Vec<_> = rows
        .iter()
        .map(|row| row.data["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

/// A row of the past goes to who may read it now, wherever it sat then.
#[tokio::test]
async fn a_tree_of_the_past_is_judged_by_the_rights_of_now() -> TestResult {
    let t = start().await?;
    let start = 6;
    assert_eq!(tree(&t, "alice", start)?, ["a", "a1", "a2", "a3"]);
    assert!(tree(&t, "bob", start).is_err());

    t.take_away(&scene("a1", "a", "a1"))?;
    assert_eq!(tree(&t, "alice", start)?, ["a", "a1", "a2", "a3"]);

    t.put(&scene("a2", "b", "a2"))?;
    assert!(tree(&t, "alice", start).is_err(), "a row that is in b now");
    assert_eq!(tree(&t, "admin", start)?, ["a", "a1", "a2", "a3"]);
    assert_eq!(tree(&t, "alice", start + 2)?, ["a", "a3"]);

    t.take_away(&scene("a2", "b", "a2"))?;
    assert!(
        tree(&t, "alice", start).is_err(),
        "a row that was in b last"
    );
    Ok(())
}

type Hook = Box<dyn FnOnce() + Send>;

/// The history of the fixture, which remembers what was read of it.
#[derive(Default)]
struct Watched {
    history: Arc<MemoryHistory>,
    asked: Mutex<Vec<(usize, usize)>>,
    /// The row whose history cannot be read.
    fails: Mutex<Option<&'static str>>,
    /// Runs once, before the next read of a page of ten.
    before: Mutex<Option<Hook>>,
}

impl Watched {
    fn asked(&self) -> Vec<(usize, usize)> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

impl HistoryReplayProvider for Watched {
    fn committed_history_event(&self) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
        self.history.committed_history_event()
    }
    fn entity_history_page(
        &self,
        key: &HistoryEntityKey,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        if window.limit == 10 {
            let before = self.before.lock().unwrap().take();
            if let Some(before) = before {
                before();
            }
        }
        self.asked
            .lock()
            .unwrap()
            .push((window.offset, window.limit));
        if *self.fails.lock().unwrap() == Some(&*key.item_id) {
            return Err(format!("event 7 of {} does not read", key.item_id));
        }
        self.history.entity_history_page(key, window)
    }
    fn replay_to_store(
        &self,
        until: &str,
        handlers: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        self.history.replay_to_store(until, handlers)
    }
}

async fn watched() -> TestResult<(Test, Arc<Watched>)> {
    let watched = Arc::new(Watched::default());
    let t = start_on(watched.history.clone(), watched.clone()).await?;
    Ok((t, watched))
}

/// The page of a history is read only for who gets it. For the others the
/// same is read as for a row that never was, and that has no size.
#[tokio::test]
async fn a_history_that_is_kept_back_is_not_read() -> TestResult {
    let (t, watched) = watched().await?;
    for n in 0..50 {
        t.put(&scene("b1", "b", &n.to_string()))?;
    }
    let mut asked = Vec::new();
    for id in ["no-such-row", "b1"] {
        let mut reader = Reader::open_at(&t, "alice", SCENE, id, 3, 10).await?;
        assert_eq!(reader.page().await?.total, 0);
        assert_eq!(reader.at_rest().await?, None);
        reader.close().await?;
        asked.push(watched.asked());
    }
    assert_eq!(asked[0], asked[1]);
    assert!(only_the_newest(&asked[0]), "{asked:?}");
    // Nor when it goes on.
    let mut reader = Reader::open(&t, "alice", SCENE, "b1").await?;
    assert_eq!(reader.page().await?, page(&[]));
    t.put(&scene("b1", "b", "more"))?;
    assert_eq!(reader.at_rest().await?, None);
    let asked = watched.asked();
    assert!(only_the_newest(&asked), "{asked:?}");
    Ok(())
}

fn only_the_newest(asked: &[(usize, usize)]) -> bool {
    !asked.is_empty() && asked.iter().all(|window| *window == (0, 1))
}

/// The page is read after its caller was judged. An event that comes between
/// the two is judged as well.
#[tokio::test]
async fn an_event_that_comes_before_the_page_is_judged_with_it() -> TestResult {
    for offset in [0, 1] {
        let (t, watched) = watched().await?;
        t.put(&scene("a1", "a", "second"))?;
        let history = watched.history.clone();
        *watched.before.lock().unwrap() = Some(Box::new(move || {
            history.record(&scene("a1", "b", "SECRET"), MEventType::SET);
        }));
        // A page that a report reads is judged once. Nothing corrects it.
        let window = QueryWindow { offset, limit: 10 };
        let key = HistoryEntityKey::new(SCENE, "a1");
        let got = report_of(&t, "alice")?.entity_history_page(&key, &window)?;
        assert_eq!(got, NONE, "from {offset} on");
    }
    Ok(())
}

/// A page away from the first one does not have the newest state. It is
/// judged by a read of its own.
#[tokio::test]
async fn a_later_page_of_a_history_that_is_ahead_is_kept_back() -> TestResult {
    let t = start().await?;
    t.put(&scene("a1", "b", "SECRET"))?;
    t.put(&scene("a1", "a", "back"))?;
    t.history
        .record(&scene("a1", "b", "ahead"), MEventType::SET);
    for offset in 0..5 {
        let mut reader = Reader::open_at(&t, "alice", SCENE, "a1", offset, 10).await?;
        assert_eq!(reader.page().await?.total, 0, "from {offset} on");
    }
    Ok(())
}

/// The error of a history can name an event. It goes to who may read the row
/// as it is stored.
#[tokio::test]
async fn the_error_of_a_history_goes_to_who_may_read_the_stored_row() -> TestResult {
    let (t, watched) = watched().await?;
    t.take_away(&scene("a2", "a", "a2"))?;
    let first = QueryWindow {
        offset: 0,
        limit: 10,
    };
    for (who, id, told) in [
        ("alice", "a1", true),
        ("alice", "a2", false),
        ("alice", "b1", false),
        ("alice", "no-such-row", false),
        ("bob", "b1", true),
        ("bob", "a1", false),
        ("admin", "a2", true),
        ("admin", "b1", true),
    ] {
        *watched.fails.lock().unwrap() = Some(id);
        let key = HistoryEntityKey::new(SCENE, id);
        let got = report_of(&t, who)?.entity_history_page(&key, &first);
        if told {
            assert!(got.unwrap_err().contains("event 7"), "{who} asks for {id}");
        } else {
            assert_eq!(got, Ok(NONE), "{who} asks for {id}");
        }
    }
    Ok(())
}

const NONE: HistoryPage = HistoryPage {
    events: Vec::new(),
    total_count: 0,
};

/// A policy can limit a reader who had no limits while a page is read for it.
#[tokio::test]
async fn a_reader_who_is_limited_during_a_read_gets_what_it_may_have() -> TestResult {
    let (t, watched) = watched().await?;
    let first = QueryWindow {
        offset: 0,
        limit: 10,
    };
    for (id, total) in [("a1", 1), ("b1", 0)] {
        let report = report_of(&t, "alice")?;
        t.policy.unlimited("alice", true);
        let policy = t.policy.clone();
        *watched.before.lock().unwrap() = Some(Box::new(move || policy.unlimited("alice", false)));
        let got = report.entity_history_page(&HistoryEntityKey::new(SCENE, id), &first)?;
        assert_eq!(got.total_count, total, "{id}");
    }
    Ok(())
}
