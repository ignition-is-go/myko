//! Loading a persisted log through the one entry point a backend uses.
//!
//! The context places every row: straight into root's store when no
//! partition schema has a say in its type, in its partition otherwise, and
//! held when no open partition takes it yet. A server without partitions is
//! the case with none.

#![allow(clippy::expect_used, clippy::panic)]

use std::sync::Arc;

pub use myko::*;
use myko::{
    prelude::Eventable,
    server::{
        HandlerRegistry, MykoServerContext, MykoServerRuntime, NotLoaded, PartitionKey,
        PartitionSchema, PersistError, RelationshipManager,
        persister::{Persister, PersisterRouter},
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use parking_lot::Mutex;
use uuid::Uuid;

/// Root's tick is shared by the process, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

pub mod space {
    use myko::prelude::*;

    /// Shared. Setting a space opens the partition named by its id.
    #[myko_item]
    pub struct LlSpace {}
}

pub mod row {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Partitioned by the space it names.
    #[myko_item]
    pub struct LlRow {
        #[myko_partition_key]
        pub space: Arc<str>,
        pub value: i64,
    }
}

pub mod note {
    use myko::prelude::*;

    /// Shared.
    #[myko_item]
    pub struct LlNote {
        pub value: i64,
    }
}

pub mod authority {
    use myko::prelude::*;

    /// Shared. Parent of grants.
    #[myko_item]
    pub struct LlAuthority {}
}

pub mod grant {
    use myko::prelude::*;

    use super::authority::{LlAuthority, LlAuthorityId};

    /// Shared. Startup deletes a grant whose authority is missing.
    #[myko_item]
    pub struct LlGrant {
        #[belongs_to(LlAuthority)]
        pub authority_id: LlAuthorityId,
    }
}

use authority::LlAuthority;
use grant::LlGrant;
use note::LlNote;
use row::LlRow;
use space::LlSpace;

/// A persister that keeps every event it is given, in order.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<MEvent>>>);

impl Persister for Log {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0.lock().push(event);
        Ok(())
    }
}

impl Log {
    fn deletes(&self) -> Vec<MEvent> {
        self.0
            .lock()
            .iter()
            .filter(|event| event.change_type == MEventType::DEL)
            .cloned()
            .collect()
    }
}

fn context(host: Uuid) -> MykoServerContext {
    MykoServerContext::new(
        host,
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(PersisterRouter::default()),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    )
}

fn partitioned(host: Uuid) -> MykoServerContext {
    context(host).with_partitions(
        PartitionSchema::new()
            .lifecycle::<LlSpace>()
            .partition_by::<LlRow>(|row| PartitionKey::new(row.space.clone())),
    )
}

fn event(item: &impl Eventable) -> MEvent {
    MEvent::from_item(item, MEventType::SET, "log")
}

/// `item` as the host `host` wrote it to the log.
fn written_by(item: &impl Eventable, host: Uuid) -> MEvent {
    let mut logged = event(item);
    logged.source_id = Some(host.to_string().into());
    logged
}

fn note(index: usize) -> LlNote {
    LlNote {
        id: format!("note-{index}").into(),
        value: i64::try_from(index).unwrap_or_default(),
    }
}

fn row(space: &str, id: &str) -> LlRow {
    LlRow {
        id: id.into(),
        space: space.into(),
        value: 1,
    }
}

fn store_len(ctx: &MykoServerContext, entity_type: &str) -> usize {
    ctx.registry.get_or_create(entity_type).snapshot().len()
}

#[test]
fn with_no_partitions_every_row_lands_in_root_across_batches() {
    let _serial = SERIAL.lock();
    let ctx = context(Uuid::new_v4());
    let mut load = ctx.load_log();
    let rows = 512 * 2 + 3;
    for index in 0..rows {
        load.push(&event(&note(index)));
    }
    let summary = load.finish().expect("load");
    assert_eq!(
        summary.loaded, rows,
        "every row is loaded, the tail batch too"
    );
    assert!(summary.held.is_empty() && summary.unreadable.is_empty());
    assert_eq!(store_len(&ctx, LlNote::ENTITY_NAME_STATIC), rows);
}

/// A host restarted under the host id it ran with before holds none of the
/// rows its earlier run wrote, so loading the log brings them back like any
/// other host's rows.
#[test]
fn a_restart_under_the_same_host_id_loads_the_rows_its_earlier_run_wrote() {
    let _serial = SERIAL.lock();
    let host = Uuid::new_v4();
    let other = Uuid::new_v4();
    for ctx in [context(host), partitioned(host)] {
        let mut load = ctx.load_log();
        load.push(&written_by(&note(1), host));
        load.push(&written_by(&note(2), other));
        load.push(&written_by(&LlSpace { id: "a".into() }, host));
        load.push(&written_by(&row("a", "r-a"), host));
        let summary = load.finish().expect("load");
        assert_eq!(summary.own, 0, "{summary}");
        assert_eq!(summary.loaded, 4, "{summary}");
        let notes = ctx.registry.get_or_create(LlNote::ENTITY_NAME_STATIC);
        assert!(notes.get_value(&Arc::from("note-1")).is_some());
        assert!(notes.get_value(&Arc::from("note-2")).is_some());
        let rows_at = ctx
            .partition(&PartitionKey::new("a"))
            .unwrap_or_else(|| ctx.clone());
        rows_at.domain().flush();
        assert_eq!(store_len(&rows_at, LlRow::ENTITY_NAME_STATIC), 1);
    }
}

/// A row this host wrote after it started is newer in its store than any
/// copy of the row the log held when the load read it, so that copy is
/// skipped.
#[test]
fn a_row_this_host_already_holds_keeps_the_copy_it_holds() {
    let _serial = SERIAL.lock();
    let host = Uuid::new_v4();
    for ctx in [context(host), partitioned(host)] {
        ctx.set(&LlNote {
            id: "note-5".into(),
            value: 50,
        })
        .expect("note");
        ctx.set(&LlSpace { id: "a".into() }).expect("space");
        let rows_at = ctx
            .partition(&PartitionKey::new("a"))
            .unwrap_or_else(|| ctx.clone());
        rows_at
            .set(&LlRow {
                id: "r-a".into(),
                space: "a".into(),
                value: 2,
            })
            .expect("row");
        rows_at.domain().flush();

        let mut load = ctx.load_log();
        load.push(&written_by(&note(5), host));
        load.push(&written_by(&row("a", "r-a"), host));
        let summary = load.finish().expect("load");
        assert_eq!(summary.own, 2, "{summary}");
        assert_eq!(summary.loaded, 0, "{summary}");

        let note = ctx
            .registry
            .get_or_create(LlNote::ENTITY_NAME_STATIC)
            .get_value(&Arc::from("note-5"))
            .expect("note held");
        let note = note.as_any().downcast_ref::<LlNote>().expect("a note");
        assert_eq!(note.value, 50);
        rows_at.domain().flush();
        let row = rows_at
            .registry
            .get_or_create(LlRow::ENTITY_NAME_STATIC)
            .get_value(&Arc::from("r-a"))
            .expect("row held");
        let row = row.as_any().downcast_ref::<LlRow>().expect("a row");
        assert_eq!(row.value, 2);
    }
}

/// Startup removes a row whose parent is missing. A host restarted under its
/// earlier host id must find the parents its earlier run wrote, or it writes
/// deletes for other hosts' rows into the shared log.
#[test]
fn a_restart_under_the_same_host_id_deletes_no_row_another_host_wrote() {
    let _serial = SERIAL.lock();
    let host = Uuid::new_v4();
    let other = Uuid::new_v4();
    let log = Log::default();
    let mut persisters = PersisterRouter::default();
    persisters.set_default(Some(Arc::new(log.clone())));
    let relations = Arc::new(RelationshipManager::new());
    let ctx = MykoServerContext::new(
        host,
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::clone(&relations),
        Arc::new(persisters),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    );
    let mut load = ctx.load_log();
    load.push(&written_by(&LlAuthority { id: "auth".into() }, host));
    load.push(&written_by(
        &LlGrant {
            id: "g1".into(),
            authority_id: "auth".into(),
        },
        other,
    ));
    load.finish().expect("load");

    relations.establish_relations(&ctx).expect("relations");

    assert!(log.deletes().is_empty(), "{:?}", log.deletes());
    assert!(
        ctx.registry
            .get_or_create(LlGrant::ENTITY_NAME_STATIC)
            .get_value(&Arc::from("g1"))
            .is_some()
    );
}

#[test]
fn with_partitions_rows_land_in_their_partitions_and_shared_rows_in_root() {
    let _serial = SERIAL.lock();
    let ctx = partitioned(Uuid::new_v4());
    let mut load = ctx.load_log();
    for logged in [
        event(&row("a", "r-a")),
        event(&note(1)),
        event(&LlSpace { id: "a".into() }),
        event(&LlSpace { id: "b".into() }),
        event(&row("b", "r-b")),
    ] {
        load.push(&logged);
    }
    let summary = load.finish().expect("load");
    assert_eq!(summary.loaded, 5);
    assert!(summary.held.is_empty(), "{summary}");
    let a = ctx.partition(&PartitionKey::new("a")).expect("a opened");
    let b = ctx.partition(&PartitionKey::new("b")).expect("b opened");
    a.domain().flush();
    b.domain().flush();
    assert_eq!(store_len(&a, LlRow::ENTITY_NAME_STATIC), 1);
    assert_eq!(store_len(&b, LlRow::ENTITY_NAME_STATIC), 1);
    assert_eq!(store_len(&ctx, LlNote::ENTITY_NAME_STATIC), 1);
}

#[test]
fn a_row_no_partition_takes_is_held_reported_and_lands_when_one_opens() {
    let _serial = SERIAL.lock();
    let ctx = partitioned(Uuid::new_v4());
    let mut load = ctx.load_log();
    load.push(&event(&row("later", "waiting")));
    let summary = load.finish().expect("load");
    assert_eq!(summary.loaded, 0);
    assert_eq!(
        summary.held.get(LlRow::ENTITY_NAME_STATIC).copied(),
        Some(1),
        "{summary}"
    );
    assert!(summary.to_string().contains("held"), "{summary}");

    ctx.set(&LlSpace { id: "later".into() })
        .expect("open later");
    let later = ctx
        .partition(&PartitionKey::new("later"))
        .expect("later opened");
    later.domain().flush();
    assert_eq!(
        store_len(&later, LlRow::ENTITY_NAME_STATIC),
        1,
        "the held row lands in the partition once it opens"
    );
}

#[test]
fn a_row_that_does_not_parse_is_counted_once_and_left_out() {
    let _serial = SERIAL.lock();
    for ctx in [context(Uuid::new_v4()), partitioned(Uuid::new_v4())] {
        let mut load = ctx.load_log();
        let mut stale = event(&row("a", "old"));
        if let Some(fields) = stale.item.as_object_mut() {
            fields.remove("space");
        }
        let NotLoaded::Undecodable(reason) = load.try_push(&stale).expect_err("a stale row") else {
            panic!("the type is registered");
        };
        assert!(reason.contains("space"), "{reason}");
        let mut unknown = event(&note(2));
        unknown.item_type = "NoSuchType".into();
        assert_eq!(load.try_push(&unknown), Err(NotLoaded::Unregistered));
        assert_eq!(load.try_push(&event(&note(1))), Ok(()));
        let summary = load.finish().expect("load");
        assert_eq!(
            summary.unreadable.get(LlRow::ENTITY_NAME_STATIC).copied(),
            Some(1),
            "{summary}"
        );
        assert_eq!(summary.loaded, 1);
        assert!(summary.to_string().contains("unreadable"), "{summary}");
    }
}

#[test]
fn a_tailed_event_from_another_host_applies_and_this_hosts_own_is_skipped() {
    let _serial = SERIAL.lock();
    let host = Uuid::new_v4();
    for ctx in [context(host), partitioned(host)] {
        ctx.apply_logged(&event(&note(7)));
        let mut own = event(&note(8));
        own.source_id = Some(host.to_string().into());
        ctx.apply_logged(&own);
        let notes = ctx.registry.get_or_create(LlNote::ENTITY_NAME_STATIC);
        assert!(notes.get_value(&Arc::from("note-7")).is_some());
        assert!(
            notes.get_value(&Arc::from("note-8")).is_none(),
            "this host's own event is skipped"
        );
        ctx.apply_logged(&MEvent::from_item(&note(7), MEventType::DEL, "log"));
        assert!(notes.get_value(&Arc::from("note-7")).is_none());
    }
}
