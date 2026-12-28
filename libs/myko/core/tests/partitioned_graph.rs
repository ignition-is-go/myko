//! Graph edges across the partition boundary.
//!
//! Each partition projects its own partitioned edge types; root projects the
//! shared ones. Deleting a shared endpoint cascades the partitioned edges
//! that reach it, in each partition. An edge whose endpoint deletes would
//! carry data backwards is refused when the schema is built.

#![allow(clippy::expect_used, clippy::panic)]

use std::sync::Arc;

// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;
use myko::{
    prelude::Eventable,
    server::{MykoServerContext, PartitionKey, PartitionSchema},
};
use parking_lot::Mutex;

/// Root's tick is shared by the process, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

pub mod board {
    use myko::prelude::*;

    /// Shared. Setting a board opens the partition named by its id.
    #[myko_item]
    pub struct PgBoard {}
}

pub mod label {
    use myko::prelude::*;

    /// Shared endpoint of partitioned edges.
    #[myko_item]
    pub struct PgLabel {}
}

pub mod card {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Partitioned by its board.
    #[myko_item]
    pub struct PgCard {
        #[myko_partition_key]
        pub board: Arc<str>,
    }
}

pub mod labelling {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::{
        card::{PgCard, PgCardId},
        label::{PgLabel, PgLabelId},
    };

    /// Partitioned edge from a shared label to a partitioned card.
    #[myko_item]
    pub struct PgLabelling {
        #[myko_partition_key]
        pub board: Arc<str>,
        pub label_id: PgLabelId,
        pub card_id: PgCardId,
    }

    #[myko_edge]
    impl GraphEdge for PgLabelling {
        type Ends = Directed<ConcreteEndpoint<PgLabel>, ConcreteEndpoint<PgCard>>;

        fn ends(&self) -> (PgLabelId, PgCardId) {
            (self.label_id.clone(), self.card_id.clone())
        }
    }
}

pub mod stuck_on {
    use std::sync::Arc;

    use myko::{
        graph::{ConcreteEndpoint, EndpointSpec},
        prelude::*,
    };

    use super::{
        label::{PgLabel, PgLabelId},
        stuck::PgStuck,
    };

    /// The stickings of a label, read through the graph.
    #[myko_query(PgStuck)]
    pub struct GetPgStucksOnLabel {
        pub label_id: PgLabelId,
    }

    impl QueryHandler for GetPgStucksOnLabel {
        fn test_entity(ctx: QueryTestContext<Self>) -> bool {
            ctx.item.label_id == ctx.query.label_id
        }

        fn build_view(
            ctx: myko::query::QueryBuildArgs<Self>,
        ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn myko::item::AnyItem>>> {
            let endpoint =
                <ConcreteEndpoint<PgLabel> as EndpointSpec>::erase(&ctx.query.label_id).ok()?;
            ctx.query_context
                .graph_watch_many_at::<PgStuck>(myko::graph::EndPosition::A, &[endpoint])
                .ok()
        }
    }
}

pub mod sticker {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Shared, except where a schema partitions it.
    #[myko_item]
    pub struct PgSticker {
        pub board: Arc<str>,
    }
}

pub mod stuck {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::{
        label::{PgLabel, PgLabelId},
        sticker::{PgSticker, PgStickerId},
    };

    /// Shared edge to a sticker; refused once stickers are partitioned.
    #[myko_item]
    pub struct PgStuck {
        pub board: Arc<str>,
        pub label_id: PgLabelId,
        pub sticker_id: PgStickerId,
    }

    #[myko_edge]
    impl GraphEdge for PgStuck {
        type Ends = Directed<ConcreteEndpoint<PgLabel>, ConcreteEndpoint<PgSticker>>;

        fn ends(&self) -> (PgLabelId, PgStickerId) {
            (self.label_id.clone(), self.sticker_id.clone())
        }

        const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RestrictEndpointDelete;
        const B_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RetainDangling;
    }
}

use board::PgBoard;
use card::{PgCard, PgCardId};
use label::{PgLabel, PgLabelId};
use labelling::PgLabelling;
use sticker::PgSticker;
use stuck::PgStuck;

fn schema() -> PartitionSchema {
    PartitionSchema::new().lifecycle::<PgBoard>()
}

fn root(schema: PartitionSchema) -> MykoServerContext {
    myko::server::MykoServerContext::new(
        uuid::Uuid::new_v4(),
        Arc::new(myko::store::StoreRegistry::new()),
        Arc::new(myko::server::HandlerRegistry::new()),
        Arc::new(myko::server::RelationshipManager::new()),
        Arc::new(myko::server::persister::PersisterRouter::default()),
        Arc::new(myko::search::SearchIndex::new()),
        myko::server::MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    )
    .with_partitions(schema)
}

struct Fixture {
    root: MykoServerContext,
    a: MykoServerContext,
    b: MykoServerContext,
}

/// Boards `a` and `b`, label `l`, and in each board a card labelled `l`.
fn fixture() -> Fixture {
    let root = root(schema());
    for id in ["a", "b"] {
        root.set(&PgBoard { id: id.into() }).expect("board");
    }
    root.set(&PgLabel { id: "l".into() }).expect("label");
    for board in ["a", "b"] {
        root.set(&PgCard {
            id: format!("card-{board}").into(),
            board: board.into(),
        })
        .expect("card");
        root.set(&labelling(board)).expect("labelling");
    }
    let a = root.partition(&PartitionKey::new("a")).expect("board a");
    let b = root.partition(&PartitionKey::new("b")).expect("board b");
    root.settle();
    Fixture { root, a, b }
}

fn labelling(board: &str) -> PgLabelling {
    PgLabelling {
        id: format!("labelling-{board}").into(),
        board: board.into(),
        label_id: PgLabelId("l".into()),
        card_id: PgCardId(format!("card-{board}").into()),
    }
}

fn labelled(ctx: &MykoServerContext) -> Vec<Arc<str>> {
    ctx.edges::<PgLabelling>()
        .from_ids(&PgLabelId("l".into()))
        .expect("labellings from l")
}

#[test]
fn each_partition_projects_its_own_edges() {
    let _serial = SERIAL.lock();
    let fixture = fixture();
    assert_eq!(labelled(&fixture.a), [Arc::<str>::from("labelling-a")]);
    assert_eq!(labelled(&fixture.b), [Arc::<str>::from("labelling-b")]);
    assert!(
        fixture.root.graph_index().is_none_or(|graph| graph
            .registration(PgLabelling::ENTITY_NAME_STATIC)
            .is_none()),
        "root projects no partitioned edge type"
    );
}

#[test]
fn deleting_a_shared_endpoint_cascades_its_edges_in_every_partition() {
    let _serial = SERIAL.lock();
    let fixture = fixture();
    fixture
        .root
        .del(&PgLabel { id: "l".into() })
        .expect("delete label");
    fixture.root.settle();
    for ctx in [&fixture.a, &fixture.b] {
        assert!(labelled(ctx).is_empty(), "the projection lost the edge");
        assert!(
            ctx.registry
                .get_or_create(PgLabelling::ENTITY_NAME_STATIC)
                .snapshot()
                .is_empty(),
            "the cascade deleted the edge row"
        );
    }
}

fn refusal(schema: PartitionSchema) -> String {
    let _serial = SERIAL.lock();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(root(schema))))
        .expect_err("the schema was accepted");
    refused
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn a_shared_edge_naming_a_partitioned_endpoint_is_refused() {
    let refused = refusal(
        schema().partition_by::<PgSticker>(|sticker| PartitionKey::new(sticker.board.clone())),
    );
    assert!(
        refused.contains("shared edge PgStuck names partitioned endpoint PgSticker"),
        "{refused}"
    );
}

#[test]
fn a_partitioned_edge_restricting_a_shared_endpoint_is_refused() {
    let refused = refusal(
        schema()
            .partition_by::<PgSticker>(|sticker| PartitionKey::new(sticker.board.clone()))
            .partition_by::<PgStuck>(|stuck| PartitionKey::new(stuck.board.clone())),
    );
    assert!(
        refused.contains("partitioned edge PgStuck restricts deleting a shared endpoint"),
        "{refused}"
    );
}

#[test]
fn a_saga_reads_a_partitioned_events_row_in_its_partition() {
    let _serial = SERIAL.lock();
    let fixture = fixture();
    let saga = myko::saga::SagaContext::new(uuid::Uuid::new_v4(), fixture.root.registry.clone())
        .with_server(fixture.root.clone());
    let card = PgCard {
        id: "card-b".into(),
        board: "b".into(),
    };
    let event = myko::wire::MEvent::from_item(&card, myko::wire::MEventType::SET, "test");
    let held = saga.for_event(&event).expect("b is open");
    assert!(
        myko::prelude::RegistryScoped::__registry(&held)
            .get(PgCard::ENTITY_NAME_STATIC)
            .and_then(|store| store.get_value(&Arc::from("card-b")))
            .is_some(),
        "the saga reads the card where b holds it"
    );

    fixture
        .root
        .del(&PgBoard { id: "b".into() })
        .expect("close b");
    assert!(
        matches!(
            saga.for_event(&event),
            Err(myko::server::PartitionError::NotOpen(key)) if key.as_str() == "b"
        ),
        "an event of a closed partition is refused, not read from root"
    );
}

#[test]
fn reading_a_partitioned_type_from_root_outside_checked_panics() {
    let _serial = SERIAL.lock();
    let fixture = fixture();
    let refused = fixture.root.checked(|| {
        drop(
            fixture
                .root
                .registry
                .get_or_create(PgCard::ENTITY_NAME_STATIC),
        );
    });
    assert!(
        refused.is_err(),
        "inside checked the read is refused with an error"
    );
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(
            fixture
                .root
                .registry
                .get_or_create(PgCard::ENTITY_NAME_STATIC),
        );
    }))
    .expect_err("outside checked the read panics");
    let message = panicked
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains("PgCard was read from the root context"),
        "{message}"
    );
}

#[test]
fn root_reads_the_shared_edges_root_writes() {
    let _serial = SERIAL.lock();
    let fixture = fixture();
    fixture
        .root
        .set_edge_apply_mode::<stuck::PgStuck>(myko::graph::EdgeApplyMode::Observe)
        .expect("observe");
    fixture
        .root
        .set(&sticker::PgSticker {
            id: "s".into(),
            board: "a".into(),
        })
        .expect("sticker");
    fixture
        .root
        .set(&stuck::PgStuck {
            id: "stuck".into(),
            board: "a".into(),
            label_id: label::PgLabelId("l".into()),
            sticker_id: sticker::PgStickerId("s".into()),
        })
        .expect("stuck");
    fixture.root.settle();
    let rows = fixture.root.query_map(
        stuck_on::GetPgStucksOnLabel {
            label_id: label::PgLabelId("l".into()),
        },
        fixture.root.new_server_transaction(),
    );
    assert_eq!(
        rows.snapshot().len(),
        1,
        "root's graph read holds the shared edge root wrote"
    );
}

#[test]
fn root_reads_the_shared_edges_a_replayed_log_holds() {
    use myko::wire::{MEvent, MEventType};
    let _serial = SERIAL.lock();
    let root = root(schema());
    let events = [
        MEvent::from_item(&PgBoard { id: "a".into() }, MEventType::SET, "log"),
        MEvent::from_item(&PgLabel { id: "l".into() }, MEventType::SET, "log"),
        MEvent::from_item(
            &PgSticker {
                id: "s".into(),
                board: "a".into(),
            },
            MEventType::SET,
            "log",
        ),
        MEvent::from_item(
            &PgStuck {
                id: "stuck".into(),
                board: "a".into(),
                label_id: PgLabelId("l".into()),
                sticker_id: sticker::PgStickerId("s".into()),
            },
            MEventType::SET,
            "log",
        ),
    ];
    root.replay(events).expect("replay");
    root.settle();
    let rows = root.query_map(
        stuck_on::GetPgStucksOnLabel {
            label_id: PgLabelId("l".into()),
        },
        root.new_server_transaction(),
    );
    assert_eq!(
        rows.snapshot().len(),
        1,
        "root's graph read holds the shared edge the log replayed"
    );
}

#[test]
fn an_edge_that_is_stored_before_the_row_it_ends_at_is_loaded() {
    use myko::wire::{MEvent, MEventType};
    let _serial = SERIAL.lock();
    let root = root(schema());
    let mut loading = root.load_log();
    for event in [
        MEvent::from_item(&labelling("a"), MEventType::SET, "log"),
        MEvent::from_item(&PgBoard { id: "a".into() }, MEventType::SET, "log"),
        MEvent::from_item(&PgLabel { id: "l".into() }, MEventType::SET, "log"),
        MEvent::from_item(
            &PgCard {
                id: "card-a".into(),
                board: "a".into(),
            },
            MEventType::SET,
            "log",
        ),
    ] {
        loading.push(&event);
    }
    loading
        .finish()
        .expect("a store hands its rows over in any order");
    root.settle();
    let a = root.partition(&PartitionKey::new("a")).expect("board a");
    assert_eq!(labelled(&a), [Arc::<str>::from("labelling-a")]);
}

fn card(board: &str) -> PgCard {
    PgCard {
        id: format!("card-{board}").into(),
        board: board.into(),
    }
}

/// A node on a log that holds board `a`, an edge there and one of its ends.
fn without_an_end(has_label: bool) -> (MykoServerContext, MykoServerContext) {
    use myko::wire::{MEvent, MEventType::SET};
    let root = root(schema());
    let mut loading = root.load_log();
    loading.push(&MEvent::from_item(&PgBoard { id: "a".into() }, SET, "log"));
    loading.push(&MEvent::from_item(&labelling("a"), SET, "log"));
    loading.push(&if has_label {
        MEvent::from_item(&PgLabel { id: "l".into() }, SET, "log")
    } else {
        MEvent::from_item(&card("a"), SET, "log")
    });
    let summary = loading
        .finish()
        .expect("no edge keeps a node from starting");
    assert_eq!(summary.held.get(PgLabelling::ENTITY_NAME_STATIC), Some(&1));
    root.settle();
    let a = root.partition(&PartitionKey::new("a")).expect("board a");
    assert!(labelled(&a).is_empty(), "it is shown without an end");
    (root, a)
}

#[test]
fn an_edge_without_an_end_is_there_again_when_the_end_is() {
    let _serial = SERIAL.lock();
    for has_label in [true, false] {
        let (root, a) = without_an_end(has_label);
        if has_label {
            root.set(&card("a")).expect("card");
        } else {
            root.set(&PgLabel { id: "l".into() }).expect("label");
        }
        root.settle();
        assert_eq!(labelled(&a), [Arc::<str>::from("labelling-a")]);
    }
}

#[test]
fn an_edge_that_was_removed_while_it_waited_does_not_come_back() {
    let _serial = SERIAL.lock();
    let (root, a) = without_an_end(true);
    a.del(&labelling("a"))
        .expect("an edge that waits can be removed");
    root.set(&card("a")).expect("card");
    root.settle();
    assert!(labelled(&a).is_empty());
}

#[test]
fn a_later_write_of_an_edge_stays_and_not_the_one_that_waited() {
    let _serial = SERIAL.lock();
    let (root, a) = without_an_end(true);
    let other = PgCard {
        id: "other".into(),
        board: "a".into(),
    };
    root.set(&other).expect("card");
    let mut later = labelling("a");
    later.card_id = other.id.clone();
    root.set(&later).expect("its ends are there");
    root.set(&card("a")).expect("card");
    root.settle();
    let edge = a
        .entity_snapshot::<PgLabelling>(&later.id)
        .expect("the edge");
    assert_eq!(edge.card_id, other.id);
}

#[test]
fn a_write_of_an_edge_without_an_end_is_refused_and_names_it() {
    let _serial = SERIAL.lock();
    let fixture = fixture();
    let mut edge = labelling("a");
    edge.id = "stray".into();
    edge.card_id = "card-b".into();
    let refused = fixture.root.set(&edge).expect_err("its card is in b");
    assert!(refused.message.contains("PgLabelling:stray"), "{refused}");
    assert!(refused.message.contains("PgCard:card-b"), "{refused}");
}

#[test]
fn a_row_leaves_the_partition_that_it_moves_from() {
    let _serial = SERIAL.lock();
    let Fixture { root, a, b } = fixture();
    let moved = PgCard {
        id: "card-a".into(),
        board: "b".into(),
    };
    let refused = root.set(&moved).expect_err("an edge in a needs it");
    assert!(
        refused.message.contains("PgLabelling:labelling-a"),
        "{refused}"
    );
    root.del(&labelling("a")).expect("the edge");
    root.set(&moved).expect("nothing needs it");
    root.settle();
    assert!(a.entity_snapshot::<PgCard>(&moved.id).is_none());
    assert!(b.entity_snapshot::<PgCard>(&moved.id).is_some());
}

#[test]
fn root_reads_the_shared_edges_a_loaded_snapshot_holds() {
    use myko::wire::{MEvent, MEventType};
    let _serial = SERIAL.lock();
    let root = root(schema());
    let mut loading = root.load_log();
    for event in [
        MEvent::from_item(
            &PgStuck {
                id: "stuck".into(),
                board: "a".into(),
                label_id: PgLabelId("l".into()),
                sticker_id: sticker::PgStickerId("s".into()),
            },
            MEventType::SET,
            "log",
        ),
        MEvent::from_item(&PgBoard { id: "a".into() }, MEventType::SET, "log"),
        MEvent::from_item(&PgLabel { id: "l".into() }, MEventType::SET, "log"),
        MEvent::from_item(
            &PgSticker {
                id: "s".into(),
                board: "a".into(),
            },
            MEventType::SET,
            "log",
        ),
    ] {
        loading.push(&event);
    }
    loading.finish().expect("load");
    root.settle();
    let rows = root.query_map(
        stuck_on::GetPgStucksOnLabel {
            label_id: PgLabelId("l".into()),
        },
        root.new_server_transaction(),
    );
    assert_eq!(
        rows.snapshot().len(),
        1,
        "root's graph read holds the shared edge the snapshot loaded"
    );
}

#[test]
fn generated_bulk_connect_routes_each_partition_and_preserves_unrelated_edges() {
    use myko::command::{CommandContext, CommandHandler};

    let _serial = SERIAL.lock();
    let fixture = fixture();
    let command = |name: &str| {
        CommandContext::new(
            name.into(),
            fixture.root.new_server_transaction(),
            Arc::new(fixture.root.clone()),
        )
    };
    let deleted = labelling::DeletePgLabellings {
        ids: vec!["labelling-a".into(), "labelling-b".into()],
    }
    .execute(command("DeletePgLabellings"))
    .expect("delete both partitioned edges");
    assert_eq!(deleted.deleted_count, 2);
    fixture.root.settle();
    assert!(labelled(&fixture.a).is_empty());
    assert!(labelled(&fixture.b).is_empty());
    let affected = labelling::ConnectPgLabellings {
        edges: vec![labelling("b"), labelling("a")],
    }
    .execute(command("ConnectPgLabellings"))
    .expect("connect across partitions");
    assert_eq!(affected, 2);
    fixture.root.settle();
    assert_eq!(labelled(&fixture.a), [Arc::<str>::from("labelling-a")]);
    assert_eq!(labelled(&fixture.b), [Arc::<str>::from("labelling-b")]);
    assert_eq!(
        fixture
            .a
            .registry
            .get_or_create(PgCard::ENTITY_NAME_STATIC)
            .snapshot()
            .len(),
        1
    );
    assert_eq!(
        fixture
            .b
            .registry
            .get_or_create(PgCard::ENTITY_NAME_STATIC)
            .snapshot()
            .len(),
        1
    );
}

#[test]
fn generated_bulk_connect_resolves_all_destinations_before_writing() {
    use myko::command::{CommandContext, CommandHandler};

    let _serial = SERIAL.lock();
    let fixture = fixture();
    fixture
        .root
        .set(&PgCard {
            id: "card-c".into(),
            board: "c".into(),
        })
        .expect_err("c is closed");
    fixture
        .root
        .set(&PgLabel {
            id: "preflight-label".into(),
        })
        .expect("new label");
    let mut first = labelling("a");
    first.id = "preflight-a".into();
    first.label_id = "preflight-label".into();
    let error = labelling::ConnectPgLabellings {
        edges: vec![first, labelling("c")],
    }
    .execute(CommandContext::new(
        "ConnectPgLabellings".into(),
        fixture.root.new_server_transaction(),
        Arc::new(fixture.root.clone()),
    ))
    .expect_err("closed destination");
    assert!(error.partition_outcomes.is_empty());
    assert!(error.message.contains("not open"));
    fixture.root.settle();
    assert_eq!(labelled(&fixture.a), [Arc::<str>::from("labelling-a")]);
    assert_eq!(
        fixture
            .a
            .registry
            .get_or_create(PgLabelling::ENTITY_NAME_STATIC)
            .snapshot()
            .len(),
        1
    );
}

fn reject_bulk_edge(
    state: &myko::server::ProposedState<'_>,
    _reversal: bool,
) -> Result<(), String> {
    if state
        .upserts
        .iter()
        .any(|row| row.id().as_ref() == "rejected-bulk-edge")
    {
        Err("edge rejected".into())
    } else {
        Ok(())
    }
}

myko::inventory::submit! {
    myko::server::MutationValidatorRegistration {
        validate_reversal_deletes: false,
        entity_types: &[PgLabelling::ENTITY_NAME_STATIC],
        validate: reject_bulk_edge,
    }
}

#[test]
fn generated_bulk_connect_reports_partial_failure_without_rolling_back() {
    use myko::command::{CommandContext, CommandHandler};

    let _serial = SERIAL.lock();
    let fixture = fixture();
    fixture
        .root
        .set(&PgLabel {
            id: "new-label".into(),
        })
        .expect("new label");
    let mut a = labelling("a");
    a.id = "new-a-edge".into();
    a.label_id = "new-label".into();
    let mut b = labelling("b");
    b.id = "rejected-bulk-edge".into();
    b.label_id = "new-label".into();
    let error = labelling::ConnectPgLabellings { edges: vec![b, a] }
        .execute(CommandContext::new(
            "ConnectPgLabellings".into(),
            fixture.root.new_server_transaction(),
            Arc::new(fixture.root.clone()),
        ))
        .expect_err("b rejected");
    let successful = error.partition_outcomes.first().expect("a outcome");
    assert_eq!(successful.partition.as_deref(), Some("a"));
    assert_eq!(successful.result, Some(serde_json::json!(1)));
    let failed = error.partition_outcomes.get(1).expect("b outcome");
    assert_eq!(failed.partition.as_deref(), Some("b"));
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|message| message.contains("edge rejected"))
    );
    fixture.root.settle();
    assert_eq!(
        fixture
            .a
            .registry
            .get_or_create(PgLabelling::ENTITY_NAME_STATIC)
            .snapshot()
            .len(),
        2
    );
    assert_eq!(
        fixture
            .b
            .registry
            .get_or_create(PgLabelling::ENTITY_NAME_STATIC)
            .snapshot()
            .len(),
        1
    );
}
