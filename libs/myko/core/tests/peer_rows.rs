//! Rows another node wrote are shown here, and nothing is done twice for them.
//!
//! They follow the list in `myko::server::peer_rows`. Clients, MCP and the
//! rights of readers are in `row_revocation.rs` of the server, sagas that run
//! in its `saga_event_delivery.rs`, and policy rows in `tailed_changes.rs` of
//! the permissions.

#![allow(
    clippy::as_conversions,
    clippy::significant_drop_tightening,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};

use hyphae::{JoinExt as _, MapDiff, Materialize as _, Watchable as _};
// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;
use myko::{
    auth::{
        AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
        PrincipalKind,
    },
    command::{CommandContext, CommandError, CommandHandler as _},
    entities::undo::UndoTransaction,
    graph::EntityRef,
    prelude::{AnyItem, EventPublishing as _, Eventable, ToValue as _},
    request::RequestContext,
    saga::{SagaCommand, SagaContext, SagaHandler},
    server::{
        EventRecord, HandlerRegistry, HistoryEntityKey, HistoryReplayProvider, MutationReplacement,
        MutationRewriterRegistration, MutationValidatorRegistration, MykoServerContext,
        MykoServerRuntime, NotLoaded, OperationProvenance, PartitionKey, PartitionSchema,
        PeerRowsShown, PersistError, ProposedState, RelationshipManager, SagaEvent,
        TransactionChange, TransactionHistory,
        persister::{Persister, PersisterRouter},
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;

/// Root's tick is shared by the process, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

pub mod project {
    use std::sync::Arc;

    use myko::prelude::*;

    #[myko_item]
    pub struct PwProject {
        #[searchable]
        pub name: String,
        #[indexed]
        pub kind: Arc<str>,
    }
}

pub mod note {
    use myko::prelude::*;

    use super::project::{PwProject, PwProjectId};

    #[myko_item]
    pub struct PwNote {
        #[belongs_to(PwProject)]
        pub project_id: PwProjectId,
        #[searchable]
        pub text: String,
        pub local: u64,
        pub peer: u64,
    }
}

pub mod plan {
    use myko::prelude::*;

    use super::project::{PwProject, PwProjectId};

    /// There is one for each project.
    #[myko_item]
    pub struct PwPlan {
        #[ensure_for(PwProject)]
        pub project_id: PwProjectId,
    }
}

pub mod folder {
    use myko::prelude::*;

    use super::paper::PwPaperId;

    #[myko_item]
    pub struct PwFolder {
        #[owns_many(PwPaper)]
        pub papers: Vec<PwPaperId>,
    }
}

pub mod paper {
    use myko::prelude::*;

    #[myko_item]
    pub struct PwPaper {
        pub text: String,
    }
}

pub mod sheet {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct PwSheet {
        pub text: String,
    }
}

pub mod link {
    use myko::prelude::*;

    use super::paper::{PwPaper, PwPaperId};

    /// Goes with the paper it points at, and keeps the one it comes from.
    #[myko_item]
    pub struct PwLink {
        pub from_id: PwPaperId,
        pub to_id: PwPaperId,
    }

    #[myko_edge]
    impl GraphEdge for PwLink {
        type Ends = Directed<ConcreteEndpoint<PwPaper>, ConcreteEndpoint<PwPaper>>;

        fn ends(&self) -> (PwPaperId, PwPaperId) {
            (self.from_id.clone(), self.to_id.clone())
        }

        const ADJACENCY: AdjacencyPolicy = AdjacencyPolicy::Eager;
        const PAIR_POLICY: PairPolicy = PairPolicy::Unique;
        const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RestrictEndpointDelete;
    }
}

pub mod room {
    use myko::prelude::*;

    /// Opens the partition of its id.
    #[myko_item]
    pub struct PwRoom {
        pub label: String,
    }
}

pub mod seat {
    use myko::prelude::*;

    use super::room::{PwRoom, PwRoomId};

    /// In the partition of the room it is ensured for.
    #[myko_item]
    pub struct PwSeat {
        #[ensure_for(PwRoom)]
        pub room_id: PwRoomId,
    }
}

pub mod owner {
    use std::sync::Arc;

    use myko::prelude::*;

    #[myko_item]
    pub struct PwOwner {
        pub room: Arc<str>,
    }
}

pub mod badge {
    use myko::prelude::*;

    use super::owner::{PwOwner, PwOwnerId};

    /// In the room its owner names.
    #[myko_item]
    pub struct PwBadge {
        #[belongs_to(PwOwner)]
        pub owner_id: PwOwnerId,
    }
}

use badge::PwBadge;
use folder::PwFolder;
use link::PwLink;
use note::{GetAllPwNotes, PwNote};
use owner::PwOwner;
use paper::PwPaper;
use plan::PwPlan;
use project::{GetAllPwProjects, GetPwProjectsByQuery, PwProject, PwProjectQuery};
use room::PwRoom;
use seat::PwSeat;
use sheet::PwSheet;

const PROJECT: &str = PwProject::ENTITY_NAME_STATIC;
const NOTE: &str = PwNote::ENTITY_NAME_STATIC;
const PAPER: &str = PwPaper::ENTITY_NAME_STATIC;

myko::submit! {
    MutationValidatorRegistration {
        validate_reversal_deletes: true,
        entity_types: &[PwProject::ENTITY_NAME_STATIC],
        validate: |proposed, _| {
            let bad = |item: &Arc<dyn AnyItem>| item.to_value()["name"] == "refused here";
            if proposed.upserts.iter().any(bad) {
                return Err("no project has this name".into());
            }
            Ok(())
        },
    }
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "the registration gives the signature"
)]
fn rename(proposed: &ProposedState<'_>) -> Result<Option<MutationReplacement>, String> {
    let raw = |item: &Arc<dyn AnyItem>| item.to_value()["name"] == "raw";
    if !proposed.upserts.iter().any(raw) {
        return Ok(None);
    }
    let upserts = proposed.upserts.iter().map(|item| {
        if raw(item) {
            Arc::new(project(&item.id(), "rewritten")) as Arc<dyn AnyItem>
        } else {
            Arc::clone(item)
        }
    });
    Ok(Some(MutationReplacement {
        upserts: upserts.collect(),
        deletes: proposed.deletes.to_vec(),
    }))
}

myko::submit! {
    MutationRewriterRegistration {
        entity_types: &[PwProject::ENTITY_NAME_STATIC],
        rewrite: rename,
    }
}

pub struct Nothing;

impl SagaCommand for Nothing {
    fn execute_boxed(self: Box<Self>, _ctx: CommandContext) -> Result<(), CommandError> {
        Ok(())
    }

    fn command_name(&self) -> &'static str {
        "Nothing"
    }
}

/// Says nothing about peers, on notes.
#[myko_saga]
struct NoteSaga;

impl SagaHandler for NoteSaga {
    type EventItem = PwNote;
    type Command = Nothing;
    const EVENT_TYPE: MEventType = MEventType::SET;

    fn handle(_: PwNote, _: MEvent, _: Arc<SagaContext>) -> Option<Nothing> {
        None
    }
}

macro_rules! peer_saga {
    ($name:ident, $change:ident) => {
        #[myko_saga]
        struct $name;

        impl SagaHandler for $name {
            type EventItem = PwPaper;
            type Command = Nothing;
            const EVENT_TYPE: MEventType = MEventType::$change;
            const PEER_ROWS: bool = true;

            fn handle(_: PwPaper, _: MEvent, _: Arc<SagaContext>) -> Option<Nothing> {
                None
            }
        }
    };
}
peer_saga!(PaperSetSaga, SET);
peer_saga!(PaperDelSaga, DEL);

/// Everything the server hands to its store, whatever for.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<MEvent>>>);

impl Persister for Log {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0.lock().push(event);
        Ok(())
    }

    fn persist_record(&self, record: EventRecord) -> Result<(), PersistError> {
        self.persist(record.event)
    }

    fn supports_provenance(&self) -> bool {
        true
    }

    fn wants_undo_preview(&self) -> bool {
        true
    }

    fn flush(&self) -> Result<(), String> {
        Ok(())
    }

    fn tails_own_rows(&self) -> bool {
        true
    }
}

struct Server {
    ctx: MykoServerContext,
    log: Log,
    sagas: flume::Receiver<SagaEvent>,
}

fn context(store: Arc<dyn Persister>) -> (MykoServerContext, flume::Receiver<SagaEvent>) {
    context_with(store, None)
}

fn context_with(
    store: Arc<dyn Persister>,
    history_replay: Option<Arc<dyn HistoryReplayProvider>>,
) -> (MykoServerContext, flume::Receiver<SagaEvent>) {
    let mut persisters = PersisterRouter::default();
    persisters.set_default(Some(store));
    let (sink, sagas) = flume::unbounded();
    let ctx = MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(persisters),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: Some(sink),
            history_replay,
        },
    );
    (ctx, sagas)
}

fn server() -> Server {
    let log = Log::default();
    let (ctx, sagas) = context(Arc::new(log.clone()));
    // Lets the server hold its rows from the start.
    drop(ctx.peer_rows());
    Server { ctx, log, sagas }
}

impl Server {
    fn show(&self, rows: &[MEvent]) -> PeerRowsShown {
        let shown = self.ctx.peer_rows().show(rows, |_, _| false);
        shown.expect("show")
    }

    /// What was written and what sagas got since the last call.
    fn effects(&self) -> (usize, usize) {
        let written = std::mem::take(&mut *self.log.0.lock()).len();
        (written, self.sagas.try_iter().count())
    }

    fn has(&self, ty: &str, id: &str) -> bool {
        has(&self.ctx, ty, id)
    }

    fn request(&self) -> Arc<RequestContext> {
        self.ctx.new_server_transaction()
    }

    /// The rows a search finds, where the search index is built in.
    fn assert_found(&self, ty: &str, words: &str, expected: &BTreeSet<String>) {
        if cfg!(feature = "search") {
            let ids = self.ctx.search_index().search(ty, words, 10);
            let found: BTreeSet<_> = ids.iter().map(ToString::to_string).collect();
            assert_eq!(&found, expected, "{words}");
        }
    }

    fn name(&self, id: &str) -> Option<String> {
        let project = self.ctx.entity_snapshot::<PwProject>(&id.into())?;
        Some(project.name.clone())
    }
}

fn has(ctx: &MykoServerContext, ty: &str, id: &str) -> bool {
    let store = ctx.registry.get_or_create(ty);
    store.get_value(&Arc::from(id)).is_some()
}

fn ids(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(ToString::to_string).collect()
}

/// A row as another node wrote it.
fn set<T: Eventable + AnyItem>(item: &T) -> MEvent {
    MEvent::set_from_value(T::ENTITY_NAME_STATIC, item.to_value(), "another-node")
}

/// A removal names the row and nothing else.
fn del(ty: &str, id: &str) -> MEvent {
    let mut event = MEvent::set_from_value(ty, json!({ "id": id }), "another-node");
    event.change_type = MEventType::DEL;
    event
}

fn project(id: &str, name: &str) -> PwProject {
    PwProject {
        id: id.into(),
        name: name.into(),
        kind: "plain".into(),
    }
}

fn note(id: &str, project: &str) -> PwNote {
    PwNote {
        id: id.into(),
        project_id: project.into(),
        text: id.into(),
        local: 0,
        peer: 0,
    }
}

fn paper(id: &str) -> PwPaper {
    PwPaper {
        id: id.into(),
        text: id.into(),
    }
}

fn link(id: &str, from: &str, to: &str) -> PwLink {
    PwLink {
        id: id.into(),
        from_id: from.into(),
        to_id: to.into(),
    }
}

// ── What acts ───────────────────────────────────────────────────────────────

#[test]
fn a_row_reaches_open_queries_indexes_search_and_reports_and_nothing_is_written() {
    let _serial = SERIAL.lock();
    let server = server();
    let all = server.ctx.query_map(GetAllPwProjects {}, server.request());
    let of_kind = |kind: &str| {
        GetPwProjectsByQuery(PwProjectQuery {
            kind: Some(Arc::<str>::from(kind).into()),
            ..PwProjectQuery::default()
        })
    };
    let plain = server.ctx.query_map(of_kind("plain"), server.request());
    let other = server.ctx.query_map(of_kind("other"), server.request());

    let shown = server.show(&[set(&project("p", "Aurora"))]);
    assert_eq!((shown.shown, shown.not_loaded), (1, 0));
    assert_eq!((all.snapshot().len(), plain.snapshot().len()), (1, 1));
    server.assert_found(PROJECT, "aurora", &ids(&["p"]));

    let mut changed = project("p", "Borealis");
    changed.kind = "other".into();
    server.show(&[set(&changed)]);
    assert_eq!((plain.snapshot().len(), other.snapshot().len()), (0, 1));
    server.assert_found(PROJECT, "aurora", &ids(&[]));
    server.assert_found(PROJECT, "borealis", &ids(&["p"]));

    server.show(&[del(PROJECT, "p")]);
    assert_eq!((all.snapshot().len(), other.snapshot().len()), (0, 0));
    server.assert_found(PROJECT, "borealis", &ids(&[]));
    assert_eq!(server.effects(), (0, 0));
}

#[test]
fn a_set_of_rows_is_one_step_and_one_change_for_each_type() {
    let _serial = SERIAL.lock();
    let server = server();
    server.show(&[set(&project("old", "")), set(&note("n", "old"))]);
    let projects = server.ctx.query_map(GetAllPwProjects {}, server.request());
    let notes = server.ctx.query_map(GetAllPwNotes {}, server.request());

    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let both = projects.entries().materialize();
    let both = both.join(notes.entries().materialize()).materialize();
    let _states = both.subscribe(move |signal| {
        if let hyphae::Signal::Value(value) = signal {
            let (projects, notes) = value.as_ref();
            let projects: BTreeSet<_> =
                projects.iter().map(|(_, row)| row.id.to_string()).collect();
            let owners: BTreeSet<_> = notes
                .iter()
                .map(|(_, row)| row.project_id.to_string())
                .collect();
            sink.lock().push((projects, owners));
        }
    });
    let changes = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&changes);
    let store = server.ctx.registry.get_or_create(PROJECT);
    let _changes = store.subscribe_diffs(move |diff| {
        if !matches!(diff, MapDiff::Initial { .. }) {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    seen.lock().clear();

    server.show(&[
        del(PROJECT, "old"),
        set(&project("new", "")),
        set(&note("n", "new")),
        set(&note("m", "new")),
    ]);
    assert_eq!(*seen.lock(), [(ids(&["new"]), ids(&["new"]))]);
    assert_eq!(changes.load(Ordering::SeqCst), 1);
}

#[test]
fn a_row_that_comes_twice_in_a_set_has_its_last_value() {
    let _serial = SERIAL.lock();
    let server = server();
    let shown = server.show(&[
        set(&project("p", "first")),
        set(&project("p", "second")),
        set(&project("q", "")),
        del(PROJECT, "q"),
    ]);
    assert_eq!((shown.shown, shown.unchanged), (1, 1));
    assert_eq!(server.name("p").as_deref(), Some("second"));
    assert!(!server.has(PROJECT, "q"));
}

#[test]
fn a_row_that_is_here_like_that_changes_nothing() {
    let _serial = SERIAL.lock();
    let server = server();
    server.ctx.set(&paper("x")).expect("set");
    server.effects();
    let shown = server.show(&[set(&paper("x")), del(PAPER, "none")]);
    assert_eq!((shown.shown, shown.unchanged), (0, 2));
    assert_eq!(server.effects(), (0, 0));
}

/// A later local removal takes the children it finds in the relation index.
#[test]
fn the_relation_index_follows_a_row() {
    let _serial = SERIAL.lock();
    let server = server();
    for id in ["p", "q"] {
        server.ctx.set(&project(id, "")).expect("project");
    }
    // Loads the index.
    server.ctx.set(&project("r", "")).expect("project");
    server.ctx.del(&project("r", "")).expect("project");
    server.show(&[set(&note("stays", "p")), set(&note("goes", "p"))]);
    server.show(&[set(&note("stays", "q"))]);
    server.ctx.del(&project("p", "")).expect("del");
    assert!(server.has(NOTE, "stays") && !server.has(NOTE, "goes"));
}

#[test]
fn the_graph_and_its_watches_follow_an_edge_whose_end_is_not_here() {
    let _serial = SERIAL.lock();
    let server = server();
    let edges = server.ctx.edges::<PwLink>();
    let watch = edges.watch_from(&"a".into()).expect("watch");

    server.show(&[set(&paper("a")), set(&link("l", "a", "missing"))]);
    assert_eq!(watch.snapshot().len(), 1);
    // A pair that is there already. The writer judged it.
    server.show(&[set(&link("twin", "a", "missing"))]);
    assert_eq!(watch.snapshot().len(), 2);
    assert_eq!(edges.from(&"a".into()).expect("edges").len(), 2);

    server.show(&[del("PwLink", "l"), del("PwLink", "twin")]);
    assert_eq!(watch.snapshot().len(), 0);
    let graph = server.ctx.graph_index().expect("graph");
    assert_eq!(graph.diagnostics().invalid_mutations, 0);
}

// ── What does not act ───────────────────────────────────────────────────────

#[test]
fn a_removed_parent_leaves_its_children_and_nothing_is_written() {
    let _serial = SERIAL.lock();
    let server = server();
    server.show(&[
        set(&project("p", "")),
        set(&note("n", "p")),
        set(&paper("a")),
        set(&paper("b")),
        set(&link("l", "a", "b")),
        set(&PwFolder {
            id: "f".into(),
            papers: vec!["a".into()],
        }),
    ]);
    // `a` is the end that a link holds back, and `b` the one it goes with.
    server.show(&[del(PROJECT, "p"), del(PAPER, "b")]);
    server.show(&[del("PwFolder", "f")]);
    assert!(server.has(NOTE, "n") && server.has("PwLink", "l") && server.has(PAPER, "a"));
    let shown = server.show(&[del(PAPER, "a")]);
    assert_eq!(shown.shown, 1);
    assert!(server.has("PwLink", "l"));
    assert_eq!(server.effects().0, 0);
    assert_eq!(server.ctx.causal_diagnostics().derived_mutations, 0);
}

#[test]
fn a_removed_child_leaves_the_list_of_its_owner() {
    let _serial = SERIAL.lock();
    let server = server();
    let folder = PwFolder {
        id: "f".into(),
        papers: vec!["a".into()],
    };
    server.show(&[set(&paper("a")), set(&folder)]);
    server.show(&[del(PAPER, "a")]);
    let kept = server.ctx.entity_snapshot::<PwFolder>(&"f".into());
    assert_eq!(kept.expect("folder").papers.len(), 1);
    assert_eq!(server.effects().0, 0);
}

#[test]
fn a_parent_makes_no_ensured_row() {
    let _serial = SERIAL.lock();
    let server = server();
    server.show(&[set(&project("p", ""))]);
    let plans = server.ctx.registry.get_or_create("PwPlan");
    assert_eq!(plans.snapshot().len(), 0);
    let plan = PwPlan {
        id: "as-the-writer-named-it".into(),
        project_id: "p".into(),
    };
    server.show(&[set(&plan)]);
    assert_eq!(plans.snapshot().len(), 1);
    assert_eq!(server.effects().0, 0);
}

#[test]
fn a_row_is_neither_refused_nor_rewritten() {
    let _serial = SERIAL.lock();
    let server = server();
    assert!(server.ctx.set(&project("p", "refused here")).is_err());
    server.ctx.set(&project("q", "raw")).expect("set");
    assert_eq!(server.name("q").as_deref(), Some("rewritten"));

    server.show(&[
        set(&project("p", "refused here")),
        set(&project("r", "raw")),
    ]);
    assert_eq!(server.name("p").as_deref(), Some("refused here"));
    assert_eq!(server.name("r").as_deref(), Some("raw"));
}

/// Inside a command nothing of the row is counted to that command.
#[test]
fn a_row_is_no_part_of_the_history_of_this_node() {
    let _serial = SERIAL.lock();
    let server = server();
    let request = Arc::new(RequestContext::internal(
        "a-command".into(),
        server.ctx.host_id,
        "test",
    ));
    let command = CommandContext::new("Test".into(), request, Arc::new(server.ctx.clone()));
    server.show(&[set(&paper("a"))]);
    command.emit_set(&paper("b")).expect("set");
    drop(command);
    let written: Vec<_> = server.log.0.lock().iter().map(id_of).collect();
    assert_eq!(written, ["b"]);
}

fn id_of(event: &MEvent) -> String {
    let id = event.item.get("id").and_then(Value::as_str);
    id.unwrap_or_default().to_owned()
}

#[test]
fn only_a_saga_that_asks_gets_a_row_and_a_removal_has_the_row_as_it_was() {
    let _serial = SERIAL.lock();
    let server = server();
    let sent = set(&paper("a"));
    server.show(&[set(&note("n", "p")), sent.clone()]);
    server.show(&[del(PAPER, "a")]);
    let got: Vec<_> = server.sagas.try_iter().collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got.iter().all(|event| event.from_peer));
    assert_eq!(
        (&got[0].event.tx, &got[0].source_id),
        (&sent.tx, &sent.source_id)
    );
    assert_eq!(got[1].change_type, MEventType::DEL);
    assert_eq!(got[1].item, paper("a").to_value());

    server.ctx.set(&note("m", "p")).expect("set");
    let local: Vec<_> = server.sagas.try_iter().collect();
    assert_eq!(local.len(), 1);
    assert!(!local[0].from_peer);
}

// ── Rows that are not loaded ────────────────────────────────────────────────

#[test]
fn rows_that_cannot_be_shown_are_counted_by_type_and_cause() {
    let _serial = SERIAL.lock();
    let server = server();
    server.show(&[set(&paper("kept"))]);
    let unknown = |id: &str| MEvent::set_from_value("NotLinked", json!({ "id": id }), "another");
    let bad = |id: &str| {
        let row = json!({ "id": id, "text": 7 });
        MEvent::set_from_value(PAPER, row, "another")
    };
    let nameless = MEvent::set_from_value(PAPER, json!({ "text": "" }), "another");
    let shown = server.show(&[
        unknown("u"),
        unknown("v"),
        unknown("u"),
        bad("x"),
        bad("kept"),
        nameless,
        set(&paper("good")),
    ]);
    assert_eq!((shown.shown, shown.not_loaded), (1, 5));
    assert!(server.ctx.exists_unloaded("NotLinked", "u"));
    // It has the value from before, and is counted.
    assert!(server.has(PAPER, "kept"));
    assert!(server.ctx.registry.get("NotLinked").is_none());

    let counts = server.ctx.not_loaded();
    let linked = BTreeMap::from([(NotLoaded::Unregistered, 2)]);
    assert_eq!(counts.get("NotLinked"), Some(&linked));
    let causes = counts.get(PAPER).expect("papers");
    assert_eq!(causes.values().sum::<usize>(), 3);
    assert!(causes.keys().any(
        |why| matches!(why, NotLoaded::Undecodable(why) if why.contains("expected a string"))
    ));

    // The value that is here already, a new one that parses, and removals
    // take them off.
    server.show(&[bad("kept")]);
    assert_eq!(server.show(&[set(&paper("kept"))]).unchanged, 1);
    assert_eq!(
        server.ctx.not_loaded().get(PAPER).map(|c| c.values().sum()),
        Some(2_usize)
    );
    server.show(&[bad("kept")]);
    server.show(&[
        set(&paper("x")),
        del("NotLinked", "u"),
        del("NotLinked", "v"),
        del(PAPER, "kept"),
    ]);
    let counts = server.ctx.not_loaded();
    assert_eq!(counts.get("NotLinked"), None);
    assert_eq!(counts.get(PAPER).map(BTreeMap::len), Some(1));
    assert!(server.has(PAPER, "x") && !server.has(PAPER, "kept"));
    assert_eq!(server.effects().0, 0);
}

// ── Partitions ──────────────────────────────────────────────────────────────

#[test]
fn a_shared_row_moves_partitions_and_a_row_of_a_partition_is_counted() {
    let _serial = SERIAL.lock();
    let schema = PartitionSchema::new()
        .lifecycle::<PwRoom>()
        .partition_by::<PwSeat>(|seat| PartitionKey::new(seat.room_id.0.clone()))
        .route::<PwBadge>(&[PwOwner::ENTITY_NAME_STATIC], |root, badge| {
            let owner = root.registry.get(PwOwner::ENTITY_NAME_STATIC)?;
            let owner = owner.get_value(&badge.owner_id.0)?;
            let owner = AnyItem::as_any(owner.as_ref()).downcast_ref::<PwOwner>()?;
            Some(PartitionKey::new(owner.room.clone()))
        });
    let mut server = server();
    server.ctx = server.ctx.with_partitions(schema);
    let owner = |room: &str| PwOwner {
        id: "o".into(),
        room: room.into(),
    };
    let badge = PwBadge {
        id: "b".into(),
        owner_id: "o".into(),
    };
    let room = |id: &str| PwRoom {
        id: id.into(),
        label: String::new(),
    };
    server.show(&[set(&room("one")), set(&room("two")), set(&owner("one"))]);
    let one = server
        .ctx
        .partition(&PartitionKey::new("one"))
        .expect("one");
    let two = server
        .ctx
        .partition(&PartitionKey::new("two"))
        .expect("two");
    assert_eq!(server.effects().0, 0, "no seat is ensured");
    server.ctx.set(&badge).expect("badge");
    assert_eq!(server.effects().0, 1);

    server.show(&[set(&owner("two"))]);
    server.ctx.settle();
    assert!(!has(&one, "PwBadge", "b") && has(&two, "PwBadge", "b"));

    let mut other = badge;
    other.id = "c".into();
    let shown = server.show(&[set(&other)]);
    assert_eq!(shown.not_loaded, 1);
    let causes = BTreeMap::from([(NotLoaded::Partitioned, 1)]);
    assert_eq!(server.ctx.not_loaded().get("PwBadge"), Some(&causes));

    // The owner goes and its badge stays.
    server.show(&[del("PwOwner", "o")]);
    server.ctx.settle();
    server.show(&[del("PwRoom", "one")]);
    assert!(server.ctx.partition(&PartitionKey::new("one")).is_none());
    assert_eq!(server.effects().0, 0);
}

// ── Local writes of the same rows ───────────────────────────────────────────

#[test]
fn a_row_with_a_newer_local_write_is_passed_over_and_the_rest_is_shown() {
    let _serial = SERIAL.lock();
    let server = server();
    server.ctx.set(&project("p", "local")).expect("set");
    server.ctx.set(&project("q", "local")).expect("set");
    let rows = [
        set(&project("p", "peer")),
        del(PROJECT, "q"),
        set(&project("r", "peer")),
    ];
    let waits = |ty: &str, id: &str| ty == PROJECT && id != "r";
    let mut shown = server.ctx.peer_rows().show(&rows, waits).expect("show");
    shown.passed_over.sort();
    assert_eq!(shown.shown, 1);
    assert_eq!(
        shown.passed_over,
        [EntityRef::new(PROJECT, "p"), EntityRef::new(PROJECT, "q")]
    );
    let shown_names = || ["p", "q", "r"].map(|id| server.name(id));
    let expect = |all: [Option<&str>; 3]| all.map(|name| name.map(str::to_owned));
    assert_eq!(
        shown_names(),
        expect([Some("local"), Some("local"), Some("peer")])
    );
    assert_eq!(server.show(&rows).shown, 2);
    assert_eq!(shown_names(), expect([Some("peer"), None, Some("peer")]));
}

/// Stands for the node and its backlog: a local write waits here until the
/// node builds it, which takes the fields that the write changed.
#[derive(Default)]
struct Backlog {
    waiting: Mutex<std::collections::VecDeque<MEvent>>,
    /// How many writes of a row wait.
    rows: Mutex<HashMap<String, usize>>,
}

impl Persister for Backlog {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        *self.rows.lock().entry(id_of(&event)).or_default() += 1;
        self.waiting.lock().push_back(event);
        Ok(())
    }
}

const SUBJECTS: usize = 4;

/// Local commands write the text and count up `local`. Peers move the row
/// between two projects and count up `peer`. One thread stands for the node.
#[test]
#[allow(clippy::too_many_lines, reason = "one race, told in one piece")]
fn local_commands_and_peer_rows_on_the_same_subjects_end_alike_everywhere() {
    const LOCAL_THREADS: u64 = 3;
    const PEER_THREADS: u64 = 2;
    const EACH: u64 = 4_000;

    let _serial = SERIAL.lock();
    let backlog = Arc::new(Backlog::default());
    let (ctx, _sagas) = context(Arc::clone(&backlog) as Arc<dyn Persister>);
    let peers = ctx.peer_rows();
    let subject = |n: u64| format!("n{n}");
    let subjects = u64::try_from(SUBJECTS).expect("few");
    let mut stands: BTreeMap<String, PwNote> = BTreeMap::new();
    let mut start = vec![set(&project("p0", "")), set(&project("p1", ""))];
    for n in 0..subjects {
        let row = note(&subject(n), "p0");
        start.push(set(&row));
        stands.insert(subject(n), row);
    }
    peers.show(&start, |_, _| false).expect("show");
    // Loads the relation index.
    ctx.set(&project("gone", "")).expect("set");
    ctx.del(&project("gone", "")).expect("del");
    backlog.waiting.lock().clear();
    backlog.rows.lock().clear();

    let all = ctx.query_map(GetAllPwNotes {}, ctx.new_server_transaction());
    let undone = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&undone);
    let screen = Mutex::new(HashMap::<Arc<str>, u64>::new());
    let _screen = ctx
        .registry
        .get_or_create(NOTE)
        .subscribe_diffs(move |diff| {
            each_value(diff, &mut |row| {
                let row = AnyItem::as_any(row.as_ref())
                    .downcast_ref::<PwNote>()
                    .expect("a note");
                let mut screen = screen.lock();
                let last = screen.entry(row.id.0.clone()).or_default();
                if row.local < *last {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                *last = row.local;
            });
        });

    let (inbox, arrivals) = flume::unbounded::<(String, u64)>();
    let writers_done = AtomicBool::new(false);
    let one_at_a_time: Vec<Mutex<()>> = (0..SUBJECTS).map(|_| Mutex::new(())).collect();
    let mut passed_over = 0;
    std::thread::scope(|scope| {
        let mut writers = Vec::new();
        for thread in 0..LOCAL_THREADS {
            let (ctx, turns) = (&ctx, &one_at_a_time);
            writers.push(scope.spawn(move || {
                for n in 0..EACH {
                    let of = (n + thread) % subjects;
                    let _turn = turns[usize::try_from(of).expect("few")].lock();
                    let held = ctx.entity_snapshot::<PwNote>(&subject(of).into());
                    let mut row = held.expect("a note").as_ref().clone();
                    row.local += 1;
                    row.text = format!("w{}", row.local);
                    ctx.set(&row).expect("set");
                }
            }));
        }
        for thread in 0..PEER_THREADS {
            let inbox = inbox.clone();
            writers.push(scope.spawn(move || {
                for n in 0..EACH {
                    drop(inbox.send((subject((n + thread) % subjects), n)));
                    if n % 16 == 0 {
                        std::thread::yield_now();
                    }
                }
            }));
        }
        let (stands, passed_over, done) = (&mut stands, &mut passed_over, &writers_done);
        let (backlog, peers, arrivals) = (&backlog, &peers, &arrivals);
        scope.spawn(move || {
            loop {
                let last_round = done.load(Ordering::SeqCst);
                let built = backlog.waiting.lock().pop_front();
                let arrived = arrivals.try_recv().ok();
                if built.is_none() && arrived.is_none() {
                    if last_round {
                        return;
                    }
                    std::thread::yield_now();
                    continue;
                }
                let mut changed = Vec::new();
                if let Some(event) = built {
                    let id = id_of(&event);
                    let row = stands.get_mut(&id).expect("a note");
                    row.local = event.item["local"].as_u64().expect("a number");
                    row.text = event.item["text"].as_str().expect("a text").to_owned();
                    let mut rows = backlog.rows.lock();
                    *rows.get_mut(&id).expect("it waits") -= 1;
                    drop(rows);
                    changed.push(id);
                }
                if let Some((id, n)) = arrived {
                    let row = stands.get_mut(&id).expect("a note");
                    row.peer += 1;
                    row.project_id = format!("p{}", n / 3 % 2).into();
                    changed.push(id);
                }
                let rows: Vec<_> = changed.iter().map(|id| set(&stands[id])).collect();
                let waits = |_: &str, id: &str| backlog.rows.lock().get(id).is_some_and(|n| *n > 0);
                *passed_over += peers.show(&rows, waits).expect("show").passed_over.len();
            }
        });
        for writer in writers {
            writer.join().expect("a writer");
        }
        writers_done.store(true, Ordering::SeqCst);
    });
    ctx.settle();

    assert_eq!(undone.load(Ordering::SeqCst), 0, "local writes were undone");
    assert!(passed_over > 0, "the two never met");
    let locals: u64 = stands.values().map(|row| row.local).sum();
    assert_eq!(locals, LOCAL_THREADS * EACH);
    for (id, stands) in &stands {
        let key: note::PwNoteId = id.as_str().into();
        let memory = ctx.entity_snapshot::<PwNote>(&key).expect("a note");
        assert_eq!(memory.as_ref(), stands);
        assert_eq!(all.get_value(&key).as_deref(), Some(stands));
        if cfg!(feature = "search") {
            let found = ctx.search_index().search(NOTE, &stands.text, 10);
            assert!(found.iter().any(|found| **found == **id), "{id} {found:?}");
        }
    }
    // The relation index has each note under the project it is in.
    ctx.del(&project("p0", "")).expect("del");
    for (id, stands) in &stands {
        assert_eq!(has(&ctx, NOTE, id), stands.project_id.0.as_ref() == "p1");
    }
}

/// The indexes are brought up after the row was let go, so a local write and a
/// peer's row can come to them in the other order than they had in memory.
#[test]
fn the_search_and_relation_indexes_end_with_the_row_that_memory_has() {
    const ROUNDS: usize = 1_500;
    let _serial = SERIAL.lock();
    let server = server();
    for id in ["p", "q"] {
        server.ctx.set(&project(id, "")).expect("project");
    }
    let rows = |text: &str, project: &str| -> Vec<PwNote> {
        let row = |n| PwNote {
            text: text.into(),
            ..note(&format!("n{n}"), project)
        };
        (0..8).map(row).collect()
    };
    let (local, peer) = (rows("harbor", "p"), rows("mountain", "q"));
    let peers = server.ctx.peer_rows();
    let start = std::sync::Barrier::new(2);
    let mut wrong = 0;
    for _ in 0..ROUNDS {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for row in &local {
                    server.ctx.set(row).expect("set");
                }
            });
            start.wait();
            for row in &peer {
                peers.show(&[set(row)], |_, _| false).expect("show");
            }
        });
        for row in &local {
            let memory = server.ctx.entity_snapshot::<PwNote>(&row.id);
            let memory = memory.expect("a note");
            if cfg!(feature = "search") {
                let index = server.ctx.search_index();
                let found = index.search(NOTE, &memory.text, 10);
                wrong += usize::from(!found.iter().any(|id| **id == *row.id.0));
            }
        }
    }
    assert_eq!(wrong, 0, "search has another value than memory");
    // Removing a project takes the notes that the relation index has under it.
    let stay = local
        .iter()
        .filter(|row| {
            let row = server.ctx.entity_snapshot::<PwNote>(&row.id);
            row.expect("a note").project_id.0.as_ref() == "q"
        })
        .count();
    server.ctx.del(&project("p", "")).expect("del");
    let notes = server.ctx.registry.get_or_create(NOTE);
    assert_eq!(notes.snapshot().len(), stay);
}

fn each_value(diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>, look: &mut dyn FnMut(&Arc<dyn AnyItem>)) {
    match diff {
        MapDiff::Initial { entries } => entries.iter().for_each(|(_, value)| look(value)),
        MapDiff::Insert { value, .. } => look(value),
        MapDiff::Update { new_value, .. } => look(new_value),
        MapDiff::Remove { .. } => {}
        MapDiff::Batch { changes } => changes.iter().for_each(|change| each_value(change, look)),
    }
}

struct Anyone;

impl Authorizer for Anyone {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
}

/// A store that keeps a history. It lets the test act when an undo writes.
struct Keeps {
    writes: mpsc::SyncSender<()>,
    go_on: Mutex<mpsc::Receiver<()>>,
}

impl Persister for Keeps {
    fn persist(&self, _: MEvent) -> Result<(), PersistError> {
        Ok(())
    }

    fn supports_provenance(&self) -> bool {
        true
    }

    fn history_identity(&self) -> Option<String> {
        Some("kept".into())
    }

    fn flush(&self) -> Result<(), String> {
        Ok(())
    }

    /// Only an undo begins a whole. It compared the rows before.
    fn begin_whole(&self) {
        self.writes.send(()).expect("the test waits");
        self.go_on.lock().recv().expect("the test lets it go on");
    }
}

/// The change of one row by alice, which the first read gives and lets the
/// test act then. Each later one also has a newer change of that row.
struct History {
    before: Option<PwSheet>,
    last: Option<PwSheet>,
    count: Arc<AtomicU64>,
    reads: mpsc::SyncSender<()>,
    go_on: Mutex<mpsc::Receiver<()>>,
}

impl HistoryReplayProvider for History {
    fn history_identity(&self) -> Option<String> {
        Some("kept".into())
    }

    fn transaction_exists(&self, _tx: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn transaction_history(&self, tx: &str) -> Result<TransactionHistory, String> {
        let is_first = self.count.fetch_add(1, Ordering::SeqCst) == 0;
        if is_first {
            self.reads.send(()).expect("the test waits");
            self.go_on.lock().recv().expect("the test lets it go on");
        }
        let removed = || del(PwSheet::ENTITY_NAME_STATIC, "s");
        let last = self.last.as_ref().map_or_else(removed, set);
        let provenance = OperationProvenance {
            request_tx: tx.into(),
            actor_user_id: Some("alice".into()),
            undo_of_tx: None,
            unverified_client_id: None,
            command_id: "Write".into(),
            lineage: Vec::new(),
        };
        Ok(TransactionHistory {
            transaction_id: tx.into(),
            records: vec![EventRecord {
                event: last.clone(),
                provenance: Some(provenance),
            }],
            changes: vec![TransactionChange {
                key: HistoryEntityKey::new(PwSheet::ENTITY_NAME_STATIC, "s"),
                before: self.before.as_ref().map(set),
                last,
                last_id: 1,
                latest_id: if is_first { 1 } else { 2 },
                has_conflict: !is_first,
                blocking_record: None,
            }],
            already_undone: false,
            complete: true,
            interrupted: false,
            predates_undo_boundary: false,
        })
    }

    fn replay_to_store(
        &self,
        _until: &str,
        _handlers: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        Err("not kept".into())
    }
}

fn sheet(id: &str, text: &str) -> PwSheet {
    PwSheet {
        id: id.into(),
        text: text.into(),
    }
}

/// An undo that alice asked for, and where it stops for the test.
struct Undoing {
    ctx: MykoServerContext,
    undone: flume::Receiver<Result<(), String>>,
    reads: Arc<AtomicU64>,
    reading: mpsc::Receiver<()>,
    read_on: mpsc::Sender<()>,
    writing: mpsc::Receiver<()>,
    write_on: mpsc::Sender<()>,
}

/// The longest a test waits for something that must happen.
const LIMIT: Duration = Duration::from_secs(60);

/// Alice changed the sheet `s` from `before` to `last`, and undoes that.
fn undoing(before: Option<PwSheet>, last: Option<&PwSheet>) -> Undoing {
    let (reads, reading) = mpsc::sync_channel(1);
    let (read_on, go_on) = mpsc::channel();
    let count = Arc::new(AtomicU64::new(0));
    let history = History {
        before,
        last: last.cloned(),
        count: Arc::clone(&count),
        reads,
        go_on: Mutex::new(go_on),
    };
    let (writes, writing) = mpsc::sync_channel(1);
    let (write_on, go_on) = mpsc::channel();
    let keeps = Keeps {
        writes,
        go_on: Mutex::new(go_on),
    };
    let (ctx, _sagas) = context_with(Arc::new(keeps), Some(Arc::new(history)));
    let peers = ctx.peer_rows();
    if let Some(last) = last {
        peers.show(&[set(last)], |_, _| false).expect("show");
    }
    let identity = AuthenticatedIdentity {
        user_id: Some("alice".into()),
        principal: Principal {
            issuer: "test".into(),
            subject: "alice".into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: Vec::new(),
        delegation: Vec::new(),
        claims: Value::Null,
        expires_at: SystemTime::now() + Duration::from_secs(300),
    };
    let request = RequestContext::from_client("undo".into(), "client".into(), ctx.host_id)
        .with_auth(Some(AuthSession::new(identity, Arc::new(Anyone))));
    let command = CommandContext::new("Undo".into(), Arc::new(request), Arc::new(ctx.clone()));
    let (done, undone) = flume::bounded(1);
    std::thread::spawn(move || {
        let undo = UndoTransaction {
            transaction_id: "t".into(),
        };
        let undo = undo.execute(command);
        drop(done.send(undo.map(drop).map_err(|error| error.message)));
    });
    Undoing {
        ctx,
        undone,
        reads: count,
        reading,
        read_on,
        writing,
        write_on,
    }
}

impl Undoing {
    /// Shows `rows` on another thread.
    fn show(&self, rows: Vec<MEvent>) -> flume::Receiver<PeerRowsShown> {
        let peers = self.ctx.peer_rows();
        let (done, shown) = flume::bounded(1);
        std::thread::spawn(move || {
            let result = peers.show(&rows, |_, _| false).expect("show");
            drop(done.send(result));
        });
        shown
    }

    fn text(&self) -> Option<String> {
        let sheet = self.ctx.entity_snapshot::<PwSheet>(&"s".into())?;
        Some(sheet.text.clone())
    }
}

#[test]
fn a_checked_undo_lets_rows_of_peers_in_while_it_reads_and_not_while_it_writes() {
    let _serial = SERIAL.lock();
    let undo = undoing(Some(sheet("s", "old")), Some(&sheet("s", "new")));
    undo.reading.recv_timeout(LIMIT).expect("the undo reads");
    let shown = undo.show(vec![set(&paper("a"))]).recv_timeout(LIMIT);
    assert_eq!(shown.expect("it waits for the undo").shown, 1);
    undo.read_on.send(()).expect("the undo waits");

    undo.writing.recv_timeout(LIMIT).expect("the undo writes");
    let shown = undo.show(vec![set(&sheet("s", "peer"))]);
    let early = shown.recv_timeout(Duration::from_millis(200));
    let text = undo.text();
    undo.write_on.send(()).expect("the undo waits");
    assert!(
        early.is_err() && text.as_deref() == Some("new"),
        "a row came in the middle of an undo"
    );
    assert_eq!(undo.undone.recv_timeout(LIMIT), Ok(Ok(())));
    assert_eq!(shown.recv_timeout(LIMIT).expect("shown").shown, 1);
    assert_eq!(undo.text().as_deref(), Some("peer"));
    // The other paper was no reason to read again.
    assert_eq!(undo.reads.load(Ordering::SeqCst), 1);
}

/// The rows in memory cannot tell the undo that a peer wrote the value that
/// was there. The history can, so the undo has to read it again.
#[test]
fn a_checked_undo_reads_again_when_a_peer_wrote_its_row_while_it_read() {
    let _serial = SERIAL.lock();
    let (old, new) = (sheet("s", "old"), sheet("s", "new"));
    let cases = [
        (Some(old.clone()), Some(new.clone()), set(&new)),
        (None, Some(new.clone()), set(&new)),
        (Some(old), None, del(PwSheet::ENTITY_NAME_STATIC, "s")),
    ];
    for (before, last, peer) in cases {
        let text = last.as_ref().map(|sheet| sheet.text.clone());
        let undo = undoing(before, last.as_ref());
        undo.reading.recv_timeout(LIMIT).expect("the undo reads");
        let shown = undo.show(vec![peer]).recv_timeout(LIMIT).expect("shown");
        assert_eq!((shown.shown, shown.unchanged), (0, 1));
        undo.read_on.send(()).expect("the undo waits");
        undo.write_on.send(()).expect("the undo is there");
        let undone = undo.undone.recv_timeout(LIMIT).expect("the undo ends");
        let error = undone.expect_err("it undid what a peer wrote");
        assert!(error.contains("conflicts with later edits"), "{error}");
        assert_eq!(undo.reads.load(Ordering::SeqCst), 2);
        assert_eq!(undo.text(), text);
    }
}
