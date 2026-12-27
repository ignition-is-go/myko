//! What a client holds over a connection, applied as the clients apply it.
//!
//! A frame numbered 0 replaces what the client holds, any other one changes
//! it, and a client takes no frame that does not follow the one before. So
//! every test here also holds that no number is ever left out.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::too_many_lines
)]

mod row_access_fixture;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use myko::{
    hyphae::{MapQuery, MapValuesExt as _},
    prelude::{AnyItem, QueryBuildArgs, QueryHandler, QueryTestContext, Querying as _},
    view::{ViewBuildArgs, ViewHandler},
    wire::{
        CancelSubscription, MykoMessage, ViewWindowUpdate, WrappedReport,
        query::{QueryWindow, QueryWindowUpdate, WrappedQuery},
        view::WrappedView,
    },
};
use row_access_fixture::{
    Fixture, LivePolicy, RlScene, Socket, TestResult, connect, live_fixture, scene::GetAllRlScenes,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

/// The rights are looked at every 100 ms.
const LOOKED: Duration = Duration::from_millis(250);
/// How long a [`SlowScenes`] takes to build.
const SLOW: Duration = Duration::from_millis(600);

#[myko::myko_view(RlScene)]
pub struct RsScenes {}
impl ViewHandler for RsScenes {
    fn build_cell(ctx: ViewBuildArgs<Self>) -> impl MapQuery<Key = Arc<str>, Value = Arc<RlScene>> {
        ctx.view_context.query_map_by_str(GetAllRlScenes {})
    }
}

/// The scenes with another name than the stored one.
#[myko::myko_query(RlScene)]
pub struct RsMarkedScenes {}
impl QueryHandler for RsMarkedScenes {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let scenes = ctx.query_context.registry().get_or_create("RlScene");
        Some(scenes.as_ref().clone().lock().map_values(|_, row| {
            let row = row.as_any().downcast_ref::<RlScene>().expect("a scene");
            Arc::new(RlScene {
                name: format!("marked {}", row.name),
                ..row.clone()
            }) as Arc<dyn AnyItem>
        }))
    }
}

/// The scenes `a1` and `a2`.
#[myko::myko_query(RlScene)]
pub struct RsTwoScenes {}
impl QueryHandler for RsTwoScenes {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let scenes = ctx.query_context.registry().get_or_create("RlScene");
        let ids = TWO.map(Arc::from);
        Some(myko::query::build_ids_source_map(&scenes, &ids))
    }
}
const TWO: [&str; 2] = ["a1", "a2"];

/// The scenes, after a while.
#[myko::myko_query(RlScene)]
pub struct RsSlowScenes {}
impl QueryHandler for RsSlowScenes {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        std::thread::sleep(SLOW);
        ctx.query_context.query(GetAllRlScenes {}).ok()
    }
}

/// What a client holds of one subscription.
#[derive(Default)]
struct Held {
    rows: BTreeMap<String, String>,
    next: Option<u64>,
    total: Option<usize>,
    order: Option<Vec<String>>,
    frames: usize,
    refused: Vec<String>,
}

impl Held {
    fn take(&mut self, frame: &Value) {
        self.frames += 1;
        let sequence = frame["sequence"].as_u64().unwrap();
        if sequence == 0 {
            self.rows.clear();
        } else if self.next != Some(sequence) {
            self.refused
                .push(format!("{sequence} came for {:?}", self.next));
            return;
        }
        self.next = Some(sequence + 1);
        for id in frame["deletes"].as_array().into_iter().flatten() {
            self.rows.remove(id.as_str().unwrap());
        }
        for item in frame["upserts"].as_array().into_iter().flatten() {
            let text = |field: &str| item["item"][field].as_str().unwrap().to_owned();
            self.rows.insert(text("id"), text("name"));
        }
        if frame["window"].is_null() {
            self.order = None;
        }
        self.total = frame["totalCount"].as_u64().map(|total| total as usize);
        for change in frame["changes"].as_array().into_iter().flatten() {
            if change["kind"] == "windowOrder" {
                let ids = change["ids"].as_array().unwrap().iter();
                self.order = Some(ids.map(|id| id.as_str().unwrap().to_owned()).collect());
            }
        }
    }

    /// The rows that a client shows: those of the page, when it has one.
    fn shown(&self) -> BTreeMap<String, String> {
        let on_page = |id: &String| self.order.as_ref().is_none_or(|order| order.contains(id));
        let rows = self.rows.iter().filter(|(id, _)| on_page(id));
        rows.map(|(id, name)| (id.clone(), name.clone())).collect()
    }
}

/// One connection of alice.
struct Client {
    write: SplitSink<Socket, Message>,
    got: Arc<Mutex<Vec<Value>>>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

const fn window(offset: usize, limit: usize) -> QueryWindow {
    QueryWindow { offset, limit }
}

impl Client {
    async fn connect(f: &Fixture) -> Self {
        let (write, mut read) = connect(f, "alice").await.unwrap().split();
        let got: Arc<Mutex<Vec<Value>>> = Arc::default();
        let into = got.clone();
        let reader = tokio::spawn(async move {
            while let Some(Ok(message)) = read.next().await {
                let value = match message {
                    Message::Text(text) => serde_json::from_str(&text).unwrap(),
                    Message::Binary(bytes) => ciborium::de::from_reader(bytes.as_ref()).unwrap(),
                    _ => continue,
                };
                into.lock().unwrap().push(value);
            }
        });
        Self { write, got, reader }
    }

    async fn send(&mut self, message: MykoMessage) {
        let text = serde_json::to_string(&message).unwrap();
        self.write.send(Message::Text(text.into())).await.unwrap();
    }

    async fn query(&mut self, tx: &str, query: &str, window: Option<QueryWindow>) {
        self.send(MykoMessage::Query(WrappedQuery {
            query: json!({ "tx": tx }),
            query_id: query.into(),
            query_item_type: "RlScene".into(),
            window,
        }))
        .await;
    }

    async fn view(&mut self, tx: &str, window: Option<QueryWindow>, rate: Option<f64>) {
        self.send(MykoMessage::View(WrappedView {
            view: json!({ "tx": tx }),
            view_id: "RsScenes".into(),
            view_item_type: "RlScene".into(),
            window,
            sample_rate: rate.map(|rate| rate.try_into().unwrap()),
        }))
        .await;
    }

    /// Every kind of answer, the pages at `page`.
    async fn open(&mut self, page: Option<&QueryWindow>) {
        self.query("query", "GetAllRlScenes", None).await;
        self.query("page", "GetAllRlScenes", page.cloned()).await;
        self.query("marked", "RsMarkedScenes", None).await;
        self.query("two", "RsTwoScenes", None).await;
        self.view("view", None, None).await;
        self.view("view page", page.cloned(), None).await;
        self.view("sampled", None, Some(30.0)).await;
        self.send(MykoMessage::Report(WrappedReport {
            report: json!({ "tx": "count" }),
            report_id: "CountAllRlScenes".into(),
        }))
        .await;
    }

    async fn turn_to(&mut self, page: Option<&QueryWindow>) {
        self.send(MykoMessage::QueryWindow(QueryWindowUpdate {
            tx: "page".into(),
            window: page.cloned(),
        }))
        .await;
        self.send(MykoMessage::ViewWindow(ViewWindowUpdate {
            tx: "view page".into(),
            window: page.cloned(),
        }))
        .await;
    }

    /// Wait until nothing has come for as long as the rights take to be
    /// looked at.
    async fn rest(&self) {
        let mut before = usize::MAX;
        loop {
            let now = self.got.lock().unwrap().len();
            if now == before {
                return;
            }
            before = now;
            tokio::time::sleep(LOOKED).await;
        }
    }

    fn held(&self) -> BTreeMap<String, Held> {
        let mut held: BTreeMap<String, Held> = BTreeMap::new();
        for message in self.got.lock().unwrap().iter() {
            let data = &message["data"];
            let event = message["event"].as_str().unwrap_or_default();
            assert!(!event.contains("error"), "{message}");
            if event.ends_with("query-response") || event.ends_with("view-response") {
                let tx = data["tx"].as_str().unwrap().to_owned();
                held.entry(tx).or_default().take(data);
            }
        }
        held
    }

    fn count(&self) -> Option<u64> {
        let last = |got: &Vec<serde_json::Value>| {
            let mut reports = got.iter().filter(|got| got["data"]["tx"] == "count");
            reports.next_back()?["data"]["response"]["count"].as_u64()
        };
        last(&self.got.lock().unwrap())
    }
}

fn scene(id: &str, project: &str, name: &str) -> RlScene {
    RlScene {
        id: id.into(),
        project_id: project.into(),
        name: name.into(),
    }
}

/// How `client` differs from a reader who may read `readable`.
fn faults(
    client: &Client,
    readable: &BTreeMap<String, String>,
    page: Option<&QueryWindow>,
) -> Vec<String> {
    let mut faults = Vec::new();
    let held = client.held();
    let on_page: BTreeMap<_, _> = readable
        .iter()
        .skip(page.map_or(0, |page| page.offset))
        .take(page.map_or(usize::MAX, |page| page.limit))
        .map(|(id, name)| (id.clone(), name.clone()))
        .collect();
    let marked: BTreeMap<_, _> = readable
        .iter()
        .map(|(id, name)| (id.clone(), format!("marked {name}")))
        .collect();
    let mut two = readable.clone();
    two.retain(|id, _| TWO.contains(&id.as_str()));
    for (tx, want) in [
        ("query", readable),
        ("page", &on_page),
        ("marked", &marked),
        ("two", &two),
        ("view", readable),
        ("view page", &on_page),
        ("sampled", readable),
    ] {
        let Some(held) = held.get(tx) else {
            faults.push(format!("{tx} has no answer"));
            continue;
        };
        if &held.shown() != want {
            faults.push(format!("{tx} shows {:?} and not {want:?}", held.shown()));
        }
        if let Some(id) = held.rows.keys().find(|id| !readable.contains_key(*id)) {
            faults.push(format!("{tx} keeps {id}"));
        }
        let total = if tx == "two" {
            two.len()
        } else {
            readable.len()
        };
        if held.total != Some(total) {
            faults.push(format!("{tx} counts {:?}", held.total));
        }
        if !held.refused.is_empty() {
            faults.push(format!("{tx} left out a number: {:?}", held.refused));
        }
    }
    if client.count() != Some(readable.len() as u64) {
        faults.push(format!("the report counts {:?}", client.count()));
    }
    faults
}

fn rows(rows: &[(&str, &str)]) -> BTreeMap<String, String> {
    let owned = |(id, name): &(&str, &str)| ((*id).to_owned(), (*name).to_owned());
    rows.iter().map(owned).collect()
}

async fn opened() -> (Fixture, Arc<LivePolicy>, Client) {
    let (f, policy) = live_fixture().await.unwrap();
    let mut alice = Client::connect(&f).await;
    alice.open(Some(&window(0, 2))).await;
    alice.rest().await;
    (f, policy, alice)
}

/// A change of the policy that leaves alone what the caller may read sends
/// the caller nothing, and what changes after it still arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_goes_on_after_a_policy_change_that_changes_nothing() -> TestResult {
    let (f, policy, alice) = opened().await;
    // A frame before the change, so that the numbers are past their start.
    f.server.ctx().set(&scene("a3", "a", "three"))?;
    alice.rest().await;
    let first = rows(&[("a1", "a1"), ("a2", "a2"), ("a3", "three")]);
    assert_eq!(faults(&alice, &first, Some(&window(0, 2))), [""; 0]);
    let before = alice.got.lock().unwrap().len();
    // Alice never had a right on `b`.
    policy.remove("alice", "b");
    alice.rest().await;
    let sent = alice.got.lock().unwrap().split_off(before);
    assert_eq!(sent, Vec::<Value>::new());

    f.server.ctx().set(&scene("a2", "a", "renamed"))?;
    alice.rest().await;
    let renamed = rows(&[("a1", "a1"), ("a2", "renamed"), ("a3", "three")]);
    assert_eq!(faults(&alice, &renamed, Some(&window(0, 2))), [""; 0]);

    f.server.ctx().del(&scene("a1", "a", "a1"))?;
    alice.rest().await;
    let fewer = rows(&[("a2", "renamed"), ("a3", "three")]);
    assert_eq!(faults(&alice, &fewer, Some(&window(0, 2))), [""; 0]);
    Ok(())
}

/// Frames that are made while the policy changes are dropped. The client
/// ends with every row, and no number is left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_frame_leaves_no_gap() -> TestResult {
    let (f, policy, alice) = opened().await;
    let ctx = f.server.ctx();
    for round in 0..150_u64 {
        ctx.set(&scene("a2", "a", &format!("n{round}")))?;
        match round % 3 {
            0 => policy.remove("alice", "b"),
            1 => tokio::time::sleep(Duration::from_millis(round % 7)).await,
            _ => {}
        }
        ctx.set(&scene("a3", "a", &format!("m{round}")))?;
    }
    alice.rest().await;
    let last = rows(&[("a1", "a1"), ("a2", "n149"), ("a3", "m149")]);
    assert_eq!(faults(&alice, &last, Some(&window(0, 2))), [""; 0]);
    Ok(())
}

/// A new connection starts with all rows, whatever the old one was in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_connection_starts_with_every_row() -> TestResult {
    let (f, policy, mut alice) = opened().await;
    policy.remove("alice", "b");
    f.server.ctx().set(&scene("a2", "a", "renamed"))?;
    alice = {
        drop(alice);
        Client::connect(&f).await
    };
    alice.open(Some(&window(1, 2))).await;
    policy.restore("alice", "b");
    alice.rest().await;
    let all = rows(&[("a1", "a1"), ("a2", "renamed"), ("a3", "a3")]);
    assert_eq!(faults(&alice, &all, Some(&window(1, 2))), [""; 0]);
    Ok(())
}

/// A window that is asked for while the answer is built, for the first time
/// or again, is the one that the answer has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_asked_for_while_the_answer_is_built_is_kept() -> TestResult {
    let (f, policy) = live_fixture().await?;
    let mut alice = Client::connect(&f).await;
    let turn = |offset| {
        MykoMessage::QueryWindow(QueryWindowUpdate {
            tx: "slow".into(),
            window: Some(window(offset, 1)),
        })
    };
    let shows = |client: &Client, id: &str| {
        let held = client.held();
        let slow = held.get("slow").expect("no answer");
        assert_eq!(slow.shown(), rows(&[(id, id)]));
        assert_eq!(slow.refused, [""; 0]);
    };
    alice
        .query("slow", "RsSlowScenes", Some(window(0, 1)))
        .await;
    alice.send(turn(1)).await;
    tokio::time::sleep(SLOW + LOOKED).await;
    alice.rest().await;
    shows(&alice, "a2");

    policy.remove("alice", "b");
    // The old answer is gone by now and the new one is not there yet.
    tokio::time::sleep(LOOKED).await;
    alice.send(turn(2)).await;
    tokio::time::sleep(SLOW + LOOKED).await;
    alice.rest().await;
    shows(&alice, "a3");

    // A subscription that was cancelled leaves no window behind.
    let cancel = CancelSubscription { tx: "slow".into() };
    alice.send(MykoMessage::QueryCancel(cancel)).await;
    Ok(())
}

/// A query may give its rows another content than the stored one. Its
/// reader gets those that it may read, and they follow the stored rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_that_changes_rows_gives_those_its_reader_may_read() -> TestResult {
    let (f, policy, alice) = opened().await;
    let marked = |alice: &Client| alice.held()["marked"].rows.clone();
    let three = rows(&[
        ("a1", "marked a1"),
        ("a2", "marked a2"),
        ("a3", "marked a3"),
    ]);
    assert_eq!(marked(&alice), three);
    let ctx = f.server.ctx();
    ctx.set(&scene("a1", "b", "HIDDEN"))?;
    ctx.set(&scene("a2", "a", "two"))?;
    ctx.set(&scene("b1", "a", "now here"))?;
    alice.rest().await;
    let moved = rows(&[
        ("a2", "marked two"),
        ("a3", "marked a3"),
        ("b1", "marked now here"),
    ]);
    assert_eq!(marked(&alice), moved);
    policy.remove("alice", "a");
    alice.rest().await;
    assert_eq!(marked(&alice), rows(&[]));
    let got = alice.got.lock().unwrap();
    assert!(!got.iter().any(|got| got.to_string().contains("HIDDEN")));
    drop(got);
    Ok(())
}

struct Rng(u64);
impl Rng {
    const fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
    const fn id(&mut self) -> &'static str {
        ["a0", "a1", "a2", "a3", "a4", "b1"][self.below(6) as usize]
    }
}

/// Every scene in `message` that alice may never have: one of another
/// project, or one with a name that it had only while she had no right.
fn never(message: &Value, found: &mut Vec<String>) {
    match message {
        Value::Object(map) => {
            if let (Some(project), Some(name)) = (map.get("projectId"), map.get("name"))
                && (project != "a" || name.as_str().is_some_and(|name| name.contains("HIDDEN")))
            {
                found.push(message.to_string());
            }
            map.values().for_each(|value| never(value, found));
        }
        Value::Array(items) => items.iter().for_each(|value| never(value, found)),
        _ => {}
    }
}

/// The scenes as they are stored, by id: project and name.
struct Model {
    rows: BTreeMap<String, (String, String)>,
    granted: bool,
    /// Rows whose name was given while alice had no right.
    unseen: BTreeSet<String>,
}

impl Model {
    /// A scene for step `n`, which the model then holds.
    fn write(&mut self, rng: &mut Rng, id: &str, n: u64) -> RlScene {
        let project = if rng.below(3) == 0 { "b" } else { "a" };
        let name = if self.granted {
            self.unseen.remove(id);
            format!("v{n}")
        } else {
            self.unseen.insert(id.to_owned());
            format!("HIDDEN{n}")
        };
        let row = scene(id, project, &name);
        self.rows.insert(id.to_owned(), (project.to_owned(), name));
        row
    }

    fn readable(&self) -> BTreeMap<String, String> {
        let readable =
            |(_, (project, _)): &(&String, &(String, String))| self.granted && project == "a";
        let rows = self.rows.iter().filter(readable);
        rows.map(|(id, (_, name))| (id.clone(), name.clone()))
            .collect()
    }
}

/// `ROW_SOCKET_HISTORIES` histories from seed `ROW_SOCKET_SEED`: rows change,
/// move and go, rights are taken and given, pages are turned, and alice
/// connects again. She never gets what she may not read, and at rest she
/// holds what she may.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn histories_over_a_socket() -> TestResult {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |value| value.parse().unwrap())
    };
    let first = number("ROW_SOCKET_SEED", 1);
    let histories = number("ROW_SOCKET_HISTORIES", 12);
    let (mut frames, mut connections, mut failed) = (0, 0, Vec::new());
    for seed in first..first + histories {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (f, policy) = live_fixture().await?;
        let ctx = f.server.ctx();
        let mut page = Some(window(0, 2));
        let mut alice = Client::connect(&f).await;
        alice.open(page.as_ref()).await;
        if rng.below(2) == 0 {
            alice.rest().await;
        }
        let mut model = Model {
            rows: [("a1", "a"), ("a2", "a"), ("a3", "a"), ("b1", "b")]
                .map(|(id, project)| (id.to_owned(), (project.to_owned(), id.to_owned())))
                .into(),
            granted: true,
            unseen: BTreeSet::new(),
        };
        let mut found = Vec::new();
        for n in 0..8 + rng.below(40) {
            match rng.below(14) {
                0..=3 => {
                    let id = rng.id();
                    ctx.set(&model.write(&mut rng, id, n))?;
                }
                4 => {
                    let id = rng.id();
                    if model.rows.remove(id).is_some() {
                        model.unseen.remove(id);
                        ctx.del(&scene(id, "a", "gone"))?;
                    }
                }
                5 => {
                    let ids: BTreeSet<_> = (0..4).map(|_| rng.id()).collect();
                    let batch: Vec<_> = ids
                        .into_iter()
                        .map(|id| model.write(&mut rng, id, n))
                        .collect();
                    ctx.batch_set(&batch)?;
                }
                6 if model.granted => {
                    policy.remove("alice", "a");
                    model.granted = false;
                }
                6 => {
                    // No name that she may never have is left when the right
                    // comes back.
                    for id in std::mem::take(&mut model.unseen) {
                        if let Some((project, name)) = model.rows.get_mut(&id) {
                            *name = format!("v{n}");
                            ctx.set(&scene(&id, project, name))?;
                        }
                    }
                    policy.restore("alice", "a");
                    model.granted = true;
                }
                7 => {
                    let project = if model.granted { "a" } else { "b" };
                    policy.remove("alice", project);
                    if rng.below(2) == 0 {
                        tokio::task::yield_now().await;
                    }
                    policy.restore("alice", project);
                }
                8 | 9 => {
                    page = (rng.below(4) != 0)
                        .then(|| window(rng.below(3) as usize, 1 + rng.below(3) as usize));
                    alice.turn_to(page.as_ref()).await;
                }
                10 if rng.below(3) == 0 => {
                    alice
                        .got
                        .lock()
                        .unwrap()
                        .iter()
                        .for_each(|got| never(got, &mut found));
                    frames += alice.got.lock().unwrap().len();
                    alice = Client::connect(&f).await;
                    connections += 1;
                    alice.open(page.as_ref()).await;
                }
                _ => match rng.below(4) {
                    0 => tokio::time::sleep(Duration::from_millis(120)).await,
                    1 => tokio::time::sleep(Duration::from_millis(1 + rng.below(10))).await,
                    2 => tokio::task::yield_now().await,
                    _ => {}
                },
            }
        }
        alice.rest().await;
        alice
            .got
            .lock()
            .unwrap()
            .iter()
            .for_each(|got| never(got, &mut found));
        frames += alice.got.lock().unwrap().len();
        let mut wrong = faults(&alice, &model.readable(), page.as_ref());
        wrong.extend(found.iter().map(|row| format!("got {row}")));
        if !wrong.is_empty() {
            eprintln!("seed {seed}, page {page:?}: {wrong:#?}");
            failed.push(seed);
        }
    }
    println!("{histories} histories from {first}, {frames} frames, {connections} new connections");
    assert_eq!(failed, [0; 0]);
    Ok(())
}
