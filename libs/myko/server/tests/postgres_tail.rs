//! A host tailing the shared Postgres log applies every committed row of the types
//! it loads, including rows whose transaction commits after a later id was already
//! read, and no row of any other type.
//!
//! Run through `cargo flux run test-postgres-tail`, which supplies a disposable
//! database in `MYKO_PROVENANCE_TEST_POSTGRES`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    entities::demo::{DemoStatus, DemoStatusId, DemoTask, DemoTaskId},
    event::{MEvent, MEventType},
    item::Eventable,
    store::StoreRegistry,
};
use myko_server::{MykoServer, MykoServerBuilder, postgres::PostgresConfig};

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
        self.start(MykoServer::builder())
    }

    fn start(&self, builder: MykoServerBuilder) -> TestResult<Arc<MykoServer>> {
        let server = Arc::new(builder.with_postgres(self.config.clone()).build());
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

fn insert_task(
    client: &mut impl postgres::GenericClient,
    table: &str,
    source: &str,
    id: &str,
) -> TestResult<i64> {
    let task = DemoTask {
        id: DemoTaskId::from(id),
        title: id.into(),
        completed: false,
        status_id: DemoStatusId::from(id),
    };
    let event = MEvent::from_item(&task, MEventType::SET, source);
    insert_event(client, table, source, id, &event, None)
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

fn holds(registry: &StoreRegistry, kind: &str, id: &str) -> bool {
    registry
        .get(kind)
        .is_some_and(|store| store.get_value(&Arc::from(id)).is_some())
}

const LOADABLE: [&str; 2] = [DemoStatus::ENTITY_NAME_STATIC, DemoTask::ENTITY_NAME_STATIC];

/// Inserts a row of each of `LOADABLE` with item id `id`.
fn insert_each(client: &mut impl postgres::GenericClient, fx: &Fixture, id: &str) -> TestResult {
    let table = &fx.config.table;
    insert_status(client, table, &fx.source, id, id, None)?;
    insert_task(client, table, &fx.source, id)?;
    Ok(())
}

/// A service sharing a log with other services can load only the records it shares
/// with them, so their other records never reach its stores. Checked for every list
/// over two registered types, each with a row in the startup snapshot, one committed
/// behind a later id and one in the live tail, on the host and in its point-in-time
/// replay.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_host_loads_only_the_types_it_names() -> TestResult {
    let ids = ["snapshot", "late", "tail"];
    for case in 0..1_u8 << LOADABLE.len() {
        let named: Vec<&str> = LOADABLE
            .iter()
            .enumerate()
            .filter(|(bit, _)| case & (1 << bit) != 0)
            .map(|(_, kind)| *kind)
            .collect();
        let fx = Fixture::new(&format!("tail_loaded_types_{case}"))?;
        myko_server::postgres::migrate(&fx.config)?;
        let (mut slow, mut fast) = (fx.client()?, fx.client()?);

        insert_each(&mut fast, &fx, "snapshot")?;
        let mut open = slow.transaction()?;
        insert_each(&mut open, &fx, "late")?;
        let host = fx.start(MykoServer::builder().with_postgres_loaded_types(named.clone()))?;
        let ctx = host.ctx();
        let registry = &ctx.registry;
        insert_each(&mut fast, &fx, "tail")?;
        // The tail passes the open rows' ids before they commit, so they arrive as late rows.
        match named.first() {
            Some(kind) => wait_for("the tail", || holds(registry, kind, "tail"))?,
            None => std::thread::sleep(SETTLE),
        }
        open.commit()?;

        for kind in &named {
            for id in ids {
                wait_for(&format!("{kind} {id}"), || holds(registry, kind, id))?;
            }
        }
        std::thread::sleep(SETTLE);
        let replayed = ctx
            .history_replay()
            .ok_or("no history replay")?
            .replay_to_store(
                &(chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339(),
                &host.handler_registry,
            )?;
        for kind in LOADABLE {
            let expected = named.contains(&kind);
            for id in ids {
                assert_eq!(
                    holds(registry, kind, id),
                    expected,
                    "live {kind} {id} on a host loading {named:?}"
                );
                assert_eq!(
                    holds(&replayed, kind, id),
                    expected,
                    "replayed {kind} {id} on a host loading {named:?}"
                );
            }
        }
    }
    Ok(())
}
