//! A row that exists and was not loaded is not absent.
//!
//! A server that starts from a shared log, or tails one, can meet a row it
//! cannot decode or whose type it does not register. No other row is removed,
//! changed or refused for want of it.

#![allow(clippy::expect_used, clippy::panic)]

use std::sync::Arc;

// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;
use myko::{
    prelude::{AnyItem, Eventable},
    server::{
        EventRecord, HandlerRegistry, InterruptedDelete, MykoServerContext, MykoServerRuntime,
        NotLoaded, PersistError, RelationshipManager,
        persister::{Persister, PersisterRouter},
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;

pub mod parent {
    use myko::prelude::*;

    #[myko_item]
    pub struct UrParent {
        pub label: String,
    }
}

pub mod child {
    use myko::prelude::*;

    use super::parent::{UrParent, UrParentId};

    #[myko_item]
    pub struct UrChild {
        #[belongs_to(UrParent)]
        pub parent_id: UrParentId,
    }
}

pub mod part {
    use myko::prelude::*;

    #[myko_item]
    pub struct UrPart {
        pub label: String,
    }
}

pub mod whole {
    use myko::prelude::*;

    use super::part::UrPartId;

    #[myko_item]
    pub struct UrWhole {
        #[owns_many(UrPart)]
        pub parts: Vec<UrPartId>,
    }
}

pub mod status {
    use myko::prelude::*;

    use super::parent::{UrParent, UrParentId};

    #[myko_item]
    pub struct UrStatus {
        #[ensure_for(UrParent)]
        pub parent_id: UrParentId,
        #[default_value(String::new())]
        pub label: String,
    }
}

pub mod link {
    use myko::{
        graph::{ConcreteEndpoint, Directed, GraphEdge},
        prelude::*,
    };

    use super::{
        parent::{UrParent, UrParentId},
        part::{UrPart, UrPartId},
    };

    #[myko_item]
    pub struct UrLink {
        pub parent_id: UrParentId,
        pub part_id: UrPartId,
    }

    #[myko_edge]
    impl GraphEdge for UrLink {
        type Ends = Directed<ConcreteEndpoint<UrParent>, ConcreteEndpoint<UrPart>>;

        fn ends(&self) -> (UrParentId, UrPartId) {
            (self.parent_id.clone(), self.part_id.clone())
        }
    }
}

use child::UrChild;
use link::UrLink;
use parent::UrParent;
use part::UrPart;
use status::UrStatus;
use whole::UrWhole;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<MEvent>>>);

impl Persister for Log {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0.lock().push(event);
        Ok(())
    }
}

impl Log {
    /// `(change, type, id)` of everything written.
    fn all(&self) -> Vec<(MEventType, String, String)> {
        let id = |event: &MEvent| {
            let id = event.item.get("id").and_then(Value::as_str);
            id.unwrap_or_default().to_owned()
        };
        self.0
            .lock()
            .iter()
            .map(|event| (event.change_type, event.item_type.to_string(), id(event)))
            .collect()
    }
}

/// A store where a crash cut a command once it had removed the parent `p`.
struct Cut(Log);

impl Persister for Cut {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0.persist(event)
    }

    fn supports_provenance(&self) -> bool {
        true
    }

    fn interrupted_deletes(&self) -> Result<Vec<InterruptedDelete>, String> {
        let mut event = logged(PARENT, json!({ "id": "p", "label": "" }));
        event.change_type = MEventType::DEL;
        Ok(vec![InterruptedDelete {
            id: "cut".into(),
            record: EventRecord {
                event,
                provenance: None,
            },
        }])
    }
}

fn server(log: &Log) -> MykoServerContext {
    server_on(Arc::new(log.clone()))
}

fn server_on(store: Arc<dyn Persister>) -> MykoServerContext {
    let mut persisters = PersisterRouter::default();
    persisters.set_default(Some(store));
    MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(persisters),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    )
}

/// A row another host logged.
fn logged(entity_type: &str, row: Value) -> MEvent {
    MEvent::set_from_value(entity_type, row, "another-host")
}

fn removed(entity_type: &str, id: &str) -> MEvent {
    let mut event = logged(entity_type, json!({ "id": id }));
    event.change_type = MEventType::DEL;
    event
}

/// A start from a log that holds `rows`.
fn start(rows: &[MEvent]) -> (MykoServerContext, Log) {
    let log = Log::default();
    let ctx = server(&log);
    let mut load = ctx.load_log();
    for row in rows {
        load.push(row);
    }
    load.finish().expect("load");
    establish(&ctx);
    (ctx, log)
}

fn establish(ctx: &MykoServerContext) {
    RelationshipManager::new()
        .establish_relations(ctx)
        .expect("relations");
}

fn has(ctx: &MykoServerContext, entity_type: &str, id: &str) -> bool {
    ctx.registry
        .get_or_create(entity_type)
        .get_value(&Arc::from(id))
        .is_some()
}

const PARENT: &str = UrParent::ENTITY_NAME_STATIC;
const CHILD: &str = UrChild::ENTITY_NAME_STATIC;
const PART: &str = UrPart::ENTITY_NAME_STATIC;
const WHOLE: &str = UrWhole::ENTITY_NAME_STATIC;
const STATUS: &str = UrStatus::ENTITY_NAME_STATIC;

/// Its label is a number, and this build has a text there.
fn undecodable(id: &str) -> MEvent {
    logged(PARENT, json!({ "id": id, "label": 7 }))
}

fn child(id: &str, parent: &str) -> MEvent {
    logged(CHILD, json!({ "id": id, "parentId": parent }))
}

fn part(id: &str) -> MEvent {
    logged(PART, json!({ "id": id, "label": "" }))
}

#[test]
fn a_start_from_a_log_keeps_the_child_of_a_row_it_cannot_decode_and_removes_an_orphan() {
    let (ctx, log) = start(&[undecodable("p"), child("c", "p"), child("orphan", "none")]);
    assert!(ctx.exists_unloaded(PARENT, "p"));
    assert!(has(&ctx, CHILD, "c"));
    assert_eq!(
        log.all(),
        [(MEventType::DEL, CHILD.to_owned(), "orphan".to_owned())]
    );
}

#[test]
fn a_tail_says_which_rows_exist_and_which_were_removed() {
    let (ctx, log) = start(&[]);
    ctx.apply_logged(&undecodable("p"));
    ctx.apply_logged(&child("c", "p"));
    establish(&ctx);
    assert!(has(&ctx, CHILD, "c"));
    assert_eq!(log.all(), []);

    let unknown = "NoSuchType";
    ctx.apply_logged(&logged(unknown, json!({ "id": "u" })));
    assert!(ctx.exists_unloaded(unknown, "u"));
    ctx.apply_logged(&removed(unknown, "u"));
    assert!(!ctx.exists_unloaded(unknown, "u"));

    ctx.apply_logged(&removed(PARENT, "p"));
    assert!(!ctx.exists_unloaded(PARENT, "p"));
    establish(&ctx);
    assert!(!has(&ctx, CHILD, "c"));
}

#[test]
fn a_write_over_a_row_that_did_not_decode_loads_it() {
    let (ctx, _) = start(&[
        undecodable("p"),
        undecodable("q"),
        undecodable("r"),
        undecodable("s"),
    ]);
    let row = |id: &str| UrParent {
        id: id.into(),
        label: "now a text".into(),
    };
    let item = |id: &str| -> Arc<dyn AnyItem> { Arc::new(row(id)) };
    ctx.set(&row("p")).expect("set");
    assert!(!ctx.exists_unloaded(PARENT, "p"));
    ctx.batch_set(&[row("q"), row("r")]).expect("batch");
    assert!(!ctx.exists_unloaded(PARENT, "q") && !ctx.exists_unloaded(PARENT, "r"));
    ctx.replace_batch_any([item("s")], [item("q")])
        .expect("replace");
    assert!(!ctx.exists_unloaded(PARENT, "s"));

    ctx.del(&row("p")).expect("del");
    ctx.apply_logged(&child("c", "p"));
    establish(&ctx);
    assert!(!has(&ctx, CHILD, "c"), "the parent was removed for good");
}

/// The type has rows under its name in another package. A write here reaches
/// none of them.
#[test]
fn a_row_of_another_package_outlives_a_write_and_a_delete_here() {
    let log = Log::default();
    let ctx = server(&log);
    let mut load = ctx.load_log();
    let here = NotLoaded::Undecodable("a row of this package".into());
    load.leave(PARENT, "p", &NotLoaded::Unregistered);
    // Two more names that each have a row in both packages.
    load.leave(PARENT, "q", &NotLoaded::Unregistered);
    load.leave(PARENT, "q", &here);
    load.leave(PARENT, "r", &here);
    load.leave(PARENT, "r", &NotLoaded::Unregistered);
    load.finish().expect("load");
    for id in ["p", "q", "r"] {
        let row = UrParent {
            id: id.into(),
            label: String::new(),
        };
        ctx.set(&row).expect("set");
        ctx.del(&row).expect("del");
        ctx.apply_logged(&child(id, id));
    }
    establish(&ctx);
    for id in ["p", "q", "r"] {
        assert!(has(&ctx, CHILD, id), "{id}");
    }
}

#[test]
fn an_owner_that_was_not_loaded_keeps_every_part_until_it_is() {
    let whole = logged(WHOLE, json!({ "id": "w", "parts": 7 }));
    let (ctx, log) = start(&[whole, part("listed"), part("orphan")]);
    assert!(has(&ctx, PART, "listed") && has(&ctx, PART, "orphan"));
    assert_eq!(log.all(), []);

    ctx.apply_logged(&logged(WHOLE, json!({ "id": "w", "parts": ["listed"] })));
    establish(&ctx);
    assert!(has(&ctx, PART, "listed"));
    assert!(!has(&ctx, PART, "orphan"));
}

/// Nothing says which parts it owns, or which row it is.
#[test]
fn an_owner_with_no_id_counts_as_one_that_was_not_loaded() {
    let (ctx, log) = start(&[
        logged(WHOLE, json!({ "parts": ["listed"] })),
        part("listed"),
    ]);
    assert!(has(&ctx, PART, "listed"));
    assert_eq!(log.all(), []);
}

#[test]
fn an_ensured_row_that_was_not_loaded_is_not_made_again() {
    let parent = || logged(PARENT, json!({ "id": "p", "label": "" }));
    let id = myko::relationship::ensure_for_id(STATUS, &["p".into()]);
    let status = logged(STATUS, json!({ "id": &*id, "parentId": "p", "label": 7 }));
    let (ctx, log) = start(&[parent(), status]);
    assert_eq!(log.all(), [], "it was written over");
    // Nor when its dependency is written again.
    ctx.set(&UrParent {
        id: "p".into(),
        label: "changed".into(),
    })
    .expect("set");
    assert!(!has(&ctx, STATUS, &id));

    let (ctx, _) = start(&[parent()]);
    assert!(has(&ctx, STATUS, &id));
}

/// Somebody made the row again after the interrupted command, and this server
/// does not load it.
#[test]
fn a_start_after_an_interrupted_delete_keeps_the_children_of_a_row_that_was_not_loaded() {
    let undecodable = NotLoaded::Undecodable("a number".into());
    for why in [None, Some(NotLoaded::Held), Some(undecodable)] {
        let log = Log::default();
        let ctx = server_on(Arc::new(Cut(log.clone())));
        let mut load = ctx.load_log();
        if let Some(why) = &why {
            load.leave(PARENT, "p", why);
        }
        load.push(&child("c", "p"));
        load.finish().expect("load");
        establish(&ctx);
        assert_eq!(has(&ctx, CHILD, "c"), why.is_some(), "{why:?}");
        assert_eq!(log.all().is_empty(), why.is_some(), "{why:?}");
    }
}

/// A store that refuses writes of a type says so, and the write of a row that
/// ensures one of that type goes through.
#[test]
fn nothing_is_ensured_of_a_type_the_store_holds() {
    let log = Log::default();
    let ctx = server(&log);
    let mut load = ctx.load_log();
    load.hold_type(STATUS);
    load.leave(PARENT, "held", &NotLoaded::Held);
    load.push(&child("c", "held"));
    load.finish().expect("load");
    establish(&ctx);
    assert!(has(&ctx, CHILD, "c"));
    let id = "p";
    ctx.set(&UrParent {
        id: id.into(),
        label: String::new(),
    })
    .expect("set");
    assert_eq!(
        log.all(),
        [(MEventType::SET, PARENT.to_owned(), id.to_owned())]
    );
}

#[test]
fn an_edge_to_a_row_that_was_not_loaded_is_accepted_and_one_to_no_row_is_refused() {
    let (ctx, _) = start(&[undecodable("p")]);
    ctx.apply_logged(&part("x"));
    let link = |id: &str, parent: &str| UrLink {
        id: id.into(),
        parent_id: parent.into(),
        part_id: "x".into(),
    };
    ctx.set(&link("l", "p"))
        .expect("an edge to a row that is there");
    ctx.set(&link("m", "none")).expect_err("an edge to no row");
}
