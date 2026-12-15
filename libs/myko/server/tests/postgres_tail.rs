//! A host tailing the shared Postgres log applies every committed row, including
//! rows whose transaction commits after a later id was already read.
//!
//! Run through `cargo flux run test-postgres-tail`, which supplies a disposable
//! database in `MYKO_PROVENANCE_TEST_POSTGRES`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    entities::demo::{DemoStatus, DemoStatusId},
    event::{MEvent, MEventType},
    item::Eventable,
};
use myko_server::{MykoServer, postgres::PostgresConfig};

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
            &serde_json::to_string(&event)?,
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
