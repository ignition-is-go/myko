//! A host tailing the shared Postgres log applies every committed row of every type it
//! registers, including rows whose transaction commits after a later id was already
//! read, and skips the rows of every other type.
//!
//! Run through `cargo flux run test-postgres-tail`, which supplies a disposable
//! database in `MYKO_PROVENANCE_TEST_POSTGRES`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use myko::{
    entities::demo::{DemoStatus, DemoStatusId, DemoTask, DemoTaskId},
    event::{MEvent, MEventType},
    item::Eventable,
    store::StoreRegistry,
};
use myko_server::{MykoServer, postgres::PostgresConfig};

/// Whether the running build reads the shape the `Kept` rows are written in.
static READS_THE_SHAPE: AtomicBool = AtomicBool::new(true);

/// Fails as a field does whose type another build changed.
fn in_shape<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    if READS_THE_SHAPE.load(Ordering::SeqCst) {
        T::deserialize(deserializer)
    } else {
        Err(serde::de::Error::custom("written in another build's shape"))
    }
}

pub mod kept_parent {
    use myko::prelude::*;

    #[myko_item]
    pub struct KeptParent {
        #[serde(deserialize_with = "crate::in_shape")]
        pub label: String,
    }
}

pub mod kept_child {
    use myko::prelude::*;

    use super::kept_parent::{KeptParent, KeptParentId};

    #[myko_item]
    pub struct KeptChild {
        #[belongs_to(KeptParent)]
        pub parent_id: KeptParentId,
    }
}

pub mod kept_foreign_child {
    use myko::prelude::*;

    // No type is registered under this name, as when only another service has it.
    use super::kept_parent::{KeptParent as UnregisteredParent, KeptParentId};

    #[myko_item]
    pub struct KeptForeignChild {
        #[belongs_to(UnregisteredParent)]
        pub parent_id: KeptParentId,
    }
}

pub mod kept_part {
    use myko::prelude::*;

    #[myko_item]
    pub struct KeptPart {
        pub label: String,
    }
}

pub mod kept_owner {
    use myko::prelude::*;

    use super::kept_part::KeptPartId;

    #[myko_item]
    pub struct KeptOwner {
        #[serde(deserialize_with = "crate::in_shape")]
        #[owns_many(KeptPart)]
        pub parts: Vec<KeptPartId>,
    }
}

pub mod kept_topic {
    use myko::prelude::*;

    #[myko_item]
    pub struct KeptTopic {
        pub label: String,
    }
}

pub mod kept_settings {
    use myko::prelude::*;

    use super::kept_topic::{KeptTopic, KeptTopicId};

    /// Made for each topic, then changed by a user.
    #[myko_item]
    pub struct KeptSettings {
        #[ensure_for(KeptTopic)]
        pub topic_id: KeptTopicId,
        #[serde(deserialize_with = "crate::in_shape")]
        #[default_value("default")]
        pub label: String,
    }
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Fixture {
    url: String,
    config: PostgresConfig,
    source: String,
}

impl Fixture {
    fn new(table: &str) -> TestResult<Self> {
        let url = std::env::var("MYKO_PROVENANCE_TEST_POSTGRES")?;
        let mut admin = postgres::Client::connect(&url, postgres::NoTls)?;
        admin.batch_execute(&format!(
            "DROP TABLE IF EXISTS {table} CASCADE; DROP TABLE IF EXISTS {table}_latest CASCADE; \
             DROP TABLE IF EXISTS {table}_transactions CASCADE; DROP TABLE IF EXISTS {table}_schema_migrations CASCADE"
        ))?;
        Ok(Self {
            config: PostgresConfig {
                url: url.clone(),
                table: table.into(),
                channel: table.into(),
            },
            url,
            source: uuid::Uuid::new_v4().to_string(),
        })
    }

    fn client(&self) -> TestResult<postgres::Client> {
        Ok(postgres::Client::connect(&self.url, postgres::NoTls)?)
    }

    fn host(&self) -> TestResult<Arc<MykoServer>> {
        let server = Arc::new(
            MykoServer::builder()
                .with_postgres(self.config.clone())
                .build(),
        );
        server.init_postgres_and_wait(Duration::from_secs(30))?;
        Ok(server)
    }

    /// Inserts a status row on `client`, which may be inside an open transaction.
    fn insert(
        &self,
        client: &mut impl postgres::GenericClient,
        id: &str,
        name: &str,
    ) -> TestResult<i64> {
        insert_status(client, &self.config.table, &self.source, id, name, None)
    }
}

fn insert_status(
    client: &mut impl postgres::GenericClient,
    table: &str,
    source: &str,
    id: &str,
    name: &str,
    row_id: Option<i64>,
) -> TestResult<i64> {
    let event = MEvent::from_item(&status(id, name), MEventType::SET, source);
    insert_event(client, table, source, id, &event, row_id)
}

fn insert_event(
    client: &mut impl postgres::GenericClient,
    table: &str,
    source: &str,
    id: &str,
    event: &MEvent,
    row_id: Option<i64>,
) -> TestResult<i64> {
    let row = client.query_one(
        &format!(
            "INSERT INTO \"{table}\" (id, item_type, item_id, change_type, tx, source_id, event) \
             VALUES (COALESCE($6::bigint, nextval(pg_get_serial_sequence('\"{table}\"', 'id'))), \
             $1, $2, 'SET', $3, $4, ($5::text)::jsonb) RETURNING id"
        ),
        &[
            &event.item_type.to_string(),
            &id,
            &event.tx.to_string(),
            &source,
            &serde_json::to_string(event)?,
            &row_id,
        ],
    )?;
    Ok(row.get(0))
}

fn status(id: &str, name: &str) -> DemoStatus {
    DemoStatus {
        id: DemoStatusId::from(id),
        name: name.into(),
        color: String::new(),
        emoji: String::new(),
    }
}

fn name_of(server: &MykoServer, id: &str) -> Option<String> {
    server
        .ctx()
        .registry
        .get_or_create(DemoStatus::ENTITY_NAME_STATIC)
        .get_value(&Arc::from(id))
        .and_then(|item| {
            item.as_any()
                .downcast_ref::<DemoStatus>()
                .map(|status| status.name.clone())
        })
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) -> TestResult {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > Duration::from_secs(20) {
            return Err(format!("timed out waiting for {what}").into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

/// Longer than the tail's idle poll plus its lookup interval, for asserting that
/// something does not happen.
const SETTLE: Duration = Duration::from_secs(2);

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_row_committed_behind_a_later_id_is_applied() -> TestResult {
    let fx = Fixture::new("tail_late_events")?;
    let host = fx.host()?;
    let (mut slow, mut fast) = (fx.client()?, fx.client()?);

    let mut open = slow.transaction()?;
    let late = fx.insert(&mut open, "late", "late")?;
    let later = fx.insert(&mut fast, "later", "later")?;
    assert!(late < later);
    wait_for("the later row", || name_of(&host, "later").is_some())?;
    assert_eq!(name_of(&host, "late"), None);
    open.commit()?;

    wait_for("the late row", || name_of(&host, "late").is_some())?;
    Ok(())
}

/// The latest-row table keeps the highest id per item whatever order writers commit
/// in; a restarted host loads that state, so the tail must not apply an older row over it.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_late_row_replaced_by_a_newer_row_does_not_roll_the_item_back() -> TestResult {
    let fx = Fixture::new("tail_superseded_events")?;
    let host = fx.host()?;
    let mut client = fx.client()?;

    let table = &fx.config.table;
    insert_status(&mut client, table, &fx.source, "same", "new", Some(101))?;
    wait_for("the newer row", || {
        name_of(&host, "same").as_deref() == Some("new")
    })?;
    insert_status(&mut client, table, &fx.source, "same", "old", Some(100))?;
    // A marker after the late row shows the tail kept going; the late row is looked up
    // within the same interval.
    insert_status(
        &mut client,
        table,
        &fx.source,
        "marker",
        "marker",
        Some(102),
    )?;
    wait_for("the marker", || name_of(&host, "marker").is_some())?;

    std::thread::sleep(SETTLE);
    assert_eq!(name_of(&host, "same").as_deref(), Some("new"));
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_row_uncommitted_at_startup_is_applied_when_it_commits() -> TestResult {
    let fx = Fixture::new("tail_startup_events")?;
    myko_server::postgres::migrate(&fx.config)?;
    let (mut slow, mut fast) = (fx.client()?, fx.client()?);

    let mut open = slow.transaction()?;
    let pending = fx.insert(&mut open, "pending", "pending")?;
    let committed = fx.insert(&mut fast, "committed", "committed")?;
    assert!(pending < committed);
    let host = fx.host()?;
    assert_eq!(name_of(&host, "committed").as_deref(), Some("committed"));
    assert_eq!(name_of(&host, "pending"), None);
    open.commit()?;

    wait_for("the pending row", || name_of(&host, "pending").is_some())?;
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn concurrent_writers_lose_no_rows_on_a_tailing_host() -> TestResult {
    let fx = Fixture::new("tail_stress_events")?;
    let host = fx.host()?;
    let (writers, transactions, rows) = (3, 300, 3);

    let handles: Vec<_> = (0..writers)
        .map(|writer| {
            let mut client = fx.client();
            let source = uuid::Uuid::new_v4().to_string();
            let table = fx.config.table.clone();
            std::thread::spawn(move || -> TestResult {
                let client = client.as_mut().map_err(|error| error.to_string())?;
                for t in 0..transactions {
                    let mut tx = client.transaction()?;
                    for r in 0..rows {
                        let id = format!("w{writer}-t{t}-r{r}");
                        insert_status(&mut tx, &table, &source, &id, &id, None)?;
                    }
                    tx.commit()?;
                }
                Ok(())
            })
        })
        .collect();
    for handle in handles {
        handle.join().map_err(|_| "writer panicked")??;
    }

    let total = writers * transactions * rows;
    wait_for("every row", || {
        host.ctx()
            .registry
            .get_or_create(DemoStatus::ENTITY_NAME_STATIC)
            .snapshot()
            .len()
            == total
    })?;
    Ok(())
}

/// A type another service writes to the shared log, which no server here registers.
const FOREIGN: &str = "AnotherServiceRecord";

/// The registered types the services share, beside the type only the other one has.
const KINDS: [&str; 3] = [
    DemoStatus::ENTITY_NAME_STATIC,
    DemoTask::ENTITY_NAME_STATIC,
    FOREIGN,
];

const PHASES: [&str; 3] = ["snapshot", "late", "tail"];

/// Every set of `KINDS` one transaction of the other service can hold.
fn combinations() -> Vec<Vec<&'static str>> {
    (1..1_u8 << KINDS.len())
        .map(|mask| {
            KINDS
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, kind)| *kind)
                .collect()
        })
        .collect()
}

fn row_id(phase: &str, combination: usize) -> String {
    format!("{phase}-{combination}")
}

/// The event the other service writes for an item of `kind`, in its transaction `tx`.
fn event_of(kind: &str, id: &str, tx: &str, source: &str) -> MEvent {
    let mut event = if kind == DemoTask::ENTITY_NAME_STATIC {
        let task = DemoTask {
            id: DemoTaskId::from(id),
            title: id.into(),
            completed: false,
            status_id: DemoStatusId::from(id),
        };
        MEvent::from_item(&task, MEventType::SET, source)
    } else {
        MEvent::from_item(&status(id, id), MEventType::SET, source)
    };
    if kind == FOREIGN {
        event.item_type = FOREIGN.into();
        event.item = serde_json::json!({ "id": id, "reading": 42 });
    }
    event.tx = tx.into();
    event
}

/// Writes one transaction of the other service per combination, its rows named for `phase`.
fn write_phase(client: &mut impl postgres::GenericClient, fx: &Fixture, phase: &str) -> TestResult {
    for (combination, kinds) in combinations().iter().enumerate() {
        let id = row_id(phase, combination);
        let tx = uuid::Uuid::new_v4().to_string();
        for kind in kinds {
            let event = event_of(kind, &id, &tx, &fx.source);
            insert_event(client, &fx.config.table, &fx.source, &id, &event, None)?;
        }
    }
    Ok(())
}

fn holds(registry: &StoreRegistry, kind: &str, id: &str) -> bool {
    registry
        .get(kind)
        .is_some_and(|store| store.get_value(&Arc::from(id)).is_some())
}

/// Services sharing one table name nothing about each other: each loads every row of
/// the types it registers, whoever wrote it, and skips the rest. Checked for every set
/// of two registered types and one unregistered type that one transaction holds, in the
/// startup snapshot, committed behind a later id and in the live tail, behind several
/// full fetch pages of nothing but the other service's rows; on the host and in its
/// point-in-time replay.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_host_loads_every_registered_type_and_skips_another_services_types() -> TestResult {
    let fx = Fixture::new("tail_shared_with_another_service")?;
    myko_server::postgres::migrate(&fx.config)?;
    let (mut slow, mut fast) = (fx.client()?, fx.client()?);

    write_phase(&mut fast, &fx, "snapshot")?;
    let mut open = slow.transaction()?;
    write_phase(&mut open, &fx, "late")?;
    let host = fx.host()?;
    let ctx = host.ctx();
    let registry = &ctx.registry;
    let mut pages = fast.transaction()?;
    for n in 0..2_500 {
        let id = format!("page-{n}");
        let event = event_of(FOREIGN, &id, &uuid::Uuid::new_v4().to_string(), &fx.source);
        insert_event(&mut pages, &fx.config.table, &fx.source, &id, &event, None)?;
    }
    pages.commit()?;
    write_phase(&mut fast, &fx, "tail")?;
    let expected: Vec<(&str, String)> = PHASES
        .iter()
        .flat_map(|phase| {
            combinations()
                .into_iter()
                .enumerate()
                .flat_map(move |(combination, kinds)| {
                    kinds
                        .into_iter()
                        .filter(|kind| *kind != FOREIGN)
                        .map(move |kind| (kind, row_id(phase, combination)))
                })
        })
        .collect();
    // The tail passes the open rows' ids before they commit, so they arrive as late rows.
    wait_for("the tail", || {
        expected
            .iter()
            .filter(|(_, id)| id.starts_with("tail"))
            .all(|(kind, id)| holds(registry, kind, id))
    })?;
    open.commit()?;
    wait_for("every registered row", || {
        expected.iter().all(|(kind, id)| holds(registry, kind, id))
    })?;
    std::thread::sleep(SETTLE);

    let replayed = ctx
        .history_replay()
        .ok_or("no history replay")?
        .replay_to_store(
            &(chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339(),
            &host.handler_registry,
        )?;
    for (store, held) in [("live", &*ctx.registry), ("replayed", &*replayed)] {
        for phase in PHASES {
            for (combination, kinds) in combinations().iter().enumerate() {
                let id = row_id(phase, combination);
                for kind in KINDS {
                    assert_eq!(
                        holds(held, kind, &id),
                        kind != FOREIGN && kinds.contains(&kind),
                        "{store} {kind} {id}, written with {kinds:?}"
                    );
                }
            }
        }
        assert!(held.get(FOREIGN).is_none(), "{store} has a {FOREIGN} store");
    }
    Ok(())
}

/// Every `Kept` row the log holds now, by `type id`.
fn live_rows(
    client: &mut postgres::Client,
    table: &str,
) -> TestResult<BTreeMap<String, serde_json::Value>> {
    client
        .query(
            &format!(
                "SELECT item_type, item_id, (event->'item')::text FROM \"{table}_latest\" \
                 WHERE change_type = 'SET' AND item_type LIKE 'Kept%'"
            ),
            &[],
        )?
        .iter()
        .map(|row| {
            let key = format!("{} {}", row.get::<_, &str>(0), row.get::<_, &str>(1));
            Ok((key, serde_json::from_str(row.get(2))?))
        })
        .collect()
}

/// Starts a server as `run` does, and returns once all that the start wrote is stored.
fn start_and_store(fx: &Fixture) -> TestResult<Arc<MykoServer>> {
    let host = fx.host()?;
    host.establish_relations();
    let mark = uuid::Uuid::new_v4().to_string();
    host.ctx().set(&status(&mark, "stored after the start"))?;
    let mut client = fx.client()?;
    let stored = format!("SELECT 1 FROM \"{}\" WHERE item_id = $1", fx.config.table);
    wait_for("the writes of the start", || {
        client
            .query_opt(&stored, &[&mark])
            .is_ok_and(|row| row.is_some())
    })?;
    Ok(host)
}

/// A build that cannot read a parent starts once, then the build that can. No row that
/// belongs to the parent is lost or changed, and true orphans are still removed.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_start_keeps_what_belongs_to_a_row_it_did_not_load() -> TestResult {
    let fx = Fixture::new("start_with_unloaded_parents")?;
    myko_server::postgres::migrate(&fx.config)?;
    let mut client = fx.client()?;
    let settings = myko::relationship::ensure_for_id("KeptSettings", &["t".into()]);
    let rows = [
        ("KeptParent", "p", serde_json::json!({ "label": "kept" })),
        ("KeptChild", "c", serde_json::json!({ "parentId": "p" })),
        (
            "KeptChild",
            "orphan",
            serde_json::json!({ "parentId": "none" }),
        ),
        (
            "UnregisteredParent",
            "u",
            serde_json::json!({ "reading": 42 }),
        ),
        (
            "KeptForeignChild",
            "f",
            serde_json::json!({ "parentId": "u" }),
        ),
        (
            "KeptForeignChild",
            "orphan",
            serde_json::json!({ "parentId": "none" }),
        ),
        ("KeptOwner", "o", serde_json::json!({ "parts": ["part"] })),
        ("KeptPart", "part", serde_json::json!({ "label": "" })),
        ("KeptPart", "orphan", serde_json::json!({ "label": "" })),
        ("KeptTopic", "t", serde_json::json!({ "label": "" })),
        (
            "KeptSettings",
            &*settings,
            serde_json::json!({ "topicId": "t", "label": "changed by a user" }),
        ),
    ];
    let mut before = BTreeMap::new();
    for (kind, id, mut item) in rows {
        item.as_object_mut()
            .ok_or("a row is an object")?
            .insert("id".into(), id.into());
        let event = MEvent::set_from_value(kind, item.clone(), &fx.source);
        insert_event(&mut client, &fx.config.table, &fx.source, id, &event, None)?;
        if kind.starts_with("Kept") && id != "orphan" {
            before.insert(format!("{kind} {id}"), item);
        }
    }

    READS_THE_SHAPE.store(false, Ordering::SeqCst);
    let started = start_and_store(&fx);
    READS_THE_SHAPE.store(true, Ordering::SeqCst);
    drop(started?);
    let after_other_build = live_rows(&mut client, &fx.config.table)?;

    let host = start_and_store(&fx)?;
    assert_eq!(live_rows(&mut client, &fx.config.table)?, before);
    let ctx = host.ctx();
    for (kind, id) in before.keys().filter_map(|key| key.split_once(' ')) {
        assert!(holds(&ctx.registry, kind, id), "{kind} {id} is not loaded");
    }

    // Which parts an unreadable owner lists is not known, so only that orphan waited.
    let mut expected = before;
    expected.insert(
        "KeptPart orphan".into(),
        serde_json::json!({ "id": "orphan", "label": "" }),
    );
    assert_eq!(after_other_build, expected);
    Ok(())
}
