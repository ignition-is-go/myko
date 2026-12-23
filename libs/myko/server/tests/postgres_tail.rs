//! A host tailing the shared Postgres log applies every committed row of every type it
//! registers, including rows whose transaction commits after a later id was already
//! read, and skips the rows of every other type.
//!
//! Run through `cargo flux run test-postgres-tail`, which supplies a disposable
//! database in `MYKO_PROVENANCE_TEST_POSTGRES`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use myko::{
    entities::demo::{DemoStatus, DemoStatusId, DemoTask, DemoTaskId},
    event::{MEvent, MEventType},
    hyphae,
    item::{AnyItem, Eventable},
    prelude::{Materialize, Watchable},
    search::SearchIndex,
    server::{
        HandlerRegistry, MykoServerContext, MykoServerRuntime, PartitionKey, PartitionSchema,
        RelationshipManager, RevisionGuard, persister::PersisterRouter,
    },
    store::StoreRegistry,
};
use myko_server::{
    MykoServer,
    postgres::{PostgresConfig, PostgresConsumer, PostgresHistoryReplayProvider, PostgresProducer},
};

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
        let server = Arc::new(self.starting_host());
        server.init_postgres_and_wait(Duration::from_secs(30))?;
        Ok(server)
    }

    /// A host that partitions its tasks, and so never applies its own rows again.
    fn partitioned_host(&self) -> TestResult<Arc<MykoServer>> {
        let server = Arc::new(self.starting_partitioned_host());
        server.init_postgres_and_wait(Duration::from_secs(30))?;
        Ok(server)
    }

    /// A host that may not have loaded its snapshot yet.
    fn starting_host(&self) -> MykoServer {
        MykoServer::builder()
            .with_postgres(self.config.clone())
            .build()
    }

    fn starting_partitioned_host(&self) -> MykoServer {
        let schema = PartitionSchema::new()
            .partition_by::<DemoTask>(|task| PartitionKey::new(task.id.0.to_string()));
        MykoServer::builder()
            .with_postgres(self.config.clone())
            .with_partitions(schema)
            .build()
    }

    /// Keeps the rows hosts write out of the log until released. Rows of this fixture's
    /// own source go in.
    fn hold_back_hosts(&self) -> TestResult<HeldBack> {
        myko_server::postgres::migrate(&self.config)?;
        let mut client = self.client()?;
        let (table, source) = (&self.config.table, &self.source);
        client.batch_execute(&format!(
            "CREATE OR REPLACE FUNCTION {table}_hold() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
               IF NEW.source_id IS DISTINCT FROM '{source}' THEN \
                 PERFORM pg_advisory_xact_lock_shared(hashtext('{table}')); \
               END IF; RETURN NEW; END $$; \
             CREATE TRIGGER hold BEFORE INSERT ON \"{table}\" \
               FOR EACH ROW EXECUTE FUNCTION {table}_hold(); \
             SELECT pg_advisory_lock(hashtext('{table}'))"
        ))?;
        Ok(HeldBack(client))
    }

    /// Waits until `host` has read every row now written, its own included.
    fn read_to_the_end(&self, host: &MykoServer) -> TestResult {
        let mut client = self.client()?;
        host.ctx().set(&status("own-marker", "own-marker"))?;
        let logged = format!(
            "SELECT 1 FROM \"{}\" WHERE item_id = 'own-marker'",
            self.config.table
        );
        wait_for("the host's marker in the log", || {
            client
                .query_opt(&logged, &[])
                .is_ok_and(|row| row.is_some())
        })?;
        self.insert(&mut client, "end", "end")?;
        wait_for("the end of the log", || name_of(host, "end").is_some())
    }

    fn rows(&self, client: &mut postgres::Client) -> TestResult<i64> {
        let count = format!("SELECT COUNT(*) FROM \"{}\"", self.config.table);
        Ok(client.query_one(&count, &[])?.get(0))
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

struct HeldBack(postgres::Client);

impl HeldBack {
    fn release(mut self) -> TestResult {
        self.0
            .batch_execute("SELECT pg_advisory_unlock_all()")
            .map_err(Into::into)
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
             $1, $2, $7, $3, $4, ($5::text)::jsonb) RETURNING id"
        ),
        &[
            &event.item_type.to_string(),
            &id,
            &event.tx.to_string(),
            &source,
            &serde_json::to_string(event)?,
            &row_id,
            &match event.change_type {
                MEventType::SET => "SET",
                MEventType::DEL => "DEL",
            },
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

/// Another host's insert takes an id and commits last. Meanwhile this host, which never
/// applies its own rows again, writes the item, and deletes it if `deletes`: its rows have
/// the higher ids, so a restarted host loads them. Returns what this host ends on.
fn an_older_row_commits_behind_this_hosts(
    fx: &Fixture,
    host: &MykoServer,
    deletes: bool,
) -> TestResult<Option<String>> {
    let (mut slow, mut client) = (fx.client()?, fx.client()?);
    let table = &fx.config.table;
    let next_id = format!("SELECT nextval(pg_get_serial_sequence('\"{table}\"', 'id'))");
    let late: i64 = slow.query_one(&next_id, &[])?.get(0);
    host.ctx().set(&status("same", "ours"))?;
    if deletes {
        host.ctx().del(&status("same", "ours"))?;
    }
    let own_rows = if deletes { 2 } else { 1 };
    wait_for("this host's rows", || {
        fx.rows(&mut client).is_ok_and(|rows| rows == own_rows)
    })?;
    // The tail reads this host's rows before it gets here, and passes over the open id.
    let marker = fx.insert(&mut client, "marker", "marker")?;
    assert!(late < marker);
    wait_for("the marker", || name_of(host, "marker").is_some())?;

    insert_status(&mut slow, table, &fx.source, "same", "older", Some(late))?;
    std::thread::sleep(SETTLE);
    Ok(name_of(host, "same"))
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_partitioned_host_keeps_its_row_when_an_older_row_commits_behind_it() -> TestResult {
    let fx = Fixture::new("tail_partitioned_late_set")?;
    let host = fx.partitioned_host()?;
    let held = an_older_row_commits_behind_this_hosts(&fx, &host, false)?;
    assert_eq!(held.as_deref(), Some("ours"));
    let restarted = fx.partitioned_host()?;
    assert_eq!(name_of(&restarted, "same").as_deref(), Some("ours"));
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_partitioned_host_does_not_bring_back_an_item_it_deleted_when_an_older_row_commits()
-> TestResult {
    let fx = Fixture::new("tail_partitioned_late_del")?;
    let host = fx.partitioned_host()?;
    let held = an_older_row_commits_behind_this_hosts(&fx, &host, true)?;
    assert_eq!(held, None);
    let restarted = fx.partitioned_host()?;
    assert_eq!(name_of(&restarted, "same"), None);
    Ok(())
}

/// A host follows its log before it writes, as a server does before it hands out its
/// context. It writes an item, another host deletes it, and only then is the snapshot
/// read, which leaves deleted items out.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn an_item_written_before_the_snapshot_goes_when_another_host_deleted_it_since() -> TestResult {
    an_early_write_goes_with_its_delete("tail_early_write_deleted", true)?;
    an_early_write_goes_with_its_delete("tail_early_write_deleted_scan", false)
}

/// `latest_table` tells whether the snapshot reads `{table}_latest` or scans the log.
fn an_early_write_goes_with_its_delete(table: &str, latest_table: bool) -> TestResult {
    let fx = Fixture::new(table)?;
    myko_server::postgres::migrate(&fx.config)?;
    let mut client = fx.client()?;
    if !latest_table {
        client.batch_execute(&format!(
            "DELETE FROM {table}_schema_migrations WHERE version >= 6"
        ))?;
    }
    let host_id = uuid::Uuid::new_v4();
    let producer = PostgresProducer::new(&fx.config, host_id)?;
    let mut router = PersisterRouter::default();
    router.set_default(Some(Arc::new(producer.handle())));
    let handlers = Arc::new(HandlerRegistry::new());
    let ctx = MykoServerContext::new(
        host_id,
        Arc::new(StoreRegistry::new()),
        handlers.clone(),
        Arc::new(RelationshipManager::new()),
        Arc::new(router),
        Arc::new(SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    );
    let following = ctx.log_tail();

    ctx.set(&status("early", "ours"))?;
    wait_for("the early row", || {
        fx.rows(&mut client).is_ok_and(|rows| rows == 1)
    })?;
    let delete = MEvent::from_item(&status("early", "ours"), MEventType::DEL, &fx.source);
    insert_event(
        &mut client,
        &fx.config.table,
        &fx.source,
        "early",
        &delete,
        None,
    )?;

    let history = Arc::new(PostgresHistoryReplayProvider::new(fx.config.clone()));
    let consumer = PostgresConsumer::start(&fx.config, handlers, ctx.clone(), history)?;
    consumer.wait_until_caught_up(Duration::from_secs(30))?;
    drop(following);
    assert!(
        !holds(&ctx.registry, DemoStatus::ENTITY_NAME_STATIC, "early"),
        "the log's last row is the delete (latest table: {latest_table})"
    );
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

/// Both hosts write one item before either row is in the log, so whichever row the log
/// orders last, its writer reads the other host's row after its own local write.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn hosts_writing_one_item_at_once_both_end_on_the_logs_last_row() -> TestResult {
    let fx = Fixture::new("tail_same_item_events")?;
    let hosts = [fx.host()?, fx.host()?];
    let (mut blocker, mut client) = (fx.client()?, fx.client()?);
    let table = &fx.config.table;

    let mut held = blocker.transaction()?;
    held.batch_execute(&format!("LOCK TABLE \"{table}\" IN EXCLUSIVE MODE"))?;
    for (host, name) in hosts.iter().zip(["from-a", "from-b"]) {
        host.ctx().set(&status("same", name))?;
    }
    held.commit()?;

    let rows = format!("SELECT event->'item'->>'name' FROM \"{table}\" ORDER BY id");
    wait_for("both rows in the log", || {
        client.query(&rows, &[]).is_ok_and(|rows| rows.len() == 2)
    })?;
    let last: String = client
        .query(&rows, &[])?
        .last()
        .ok_or("the log is empty")?
        .get(0);
    fx.insert(&mut client, "marker", "marker")?;
    for host in &hosts {
        wait_for("the marker", || name_of(host, "marker").is_some())?;
    }

    let held = hosts.each_ref().map(|host| name_of(host, "same"));
    assert_eq!(held, [Some(last.clone()), Some(last)]);
    Ok(())
}

/// A checked write waits behind an ordinary write of the same item until its caller gives
/// up, so the producer drops it. The log has the other host's row first, then the ordinary one.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn hosts_agree_after_a_checked_write_of_the_item_times_out() -> TestResult {
    let fx = Fixture::new("tail_timed_out_events")?;
    let hosts = [fx.host()?, fx.host()?];
    let [ours, theirs] = &hosts;
    let (mut blocker, mut client) = (fx.client()?, fx.client()?);
    let table = &fx.config.table;

    let mut held = blocker.transaction()?;
    held.batch_execute(&format!("LOCK TABLE \"{table}\" IN EXCLUSIVE MODE"))?;
    theirs.ctx().set(&status("same", "theirs"))?;
    // Producers in one process take turns, so this host's rows go after it.
    wait_for("the insert to wait for the lock", || {
        client
            .query_one(
                "SELECT COUNT(*) FROM pg_locks WHERE NOT granted AND relation = $1::text::regclass",
                &[table],
            )
            .is_ok_and(|row| row.get::<_, i64>(0) == 1)
    })?;
    ours.ctx().set(&status("same", "ours"))?;
    let guard = RevisionGuard {
        entity_type: DemoStatus::ENTITY_NAME_STATIC.into(),
        item_id: "same".into(),
        expected: None,
    };
    let item: Arc<dyn AnyItem> = Arc::new(status("same", "timed-out"));
    assert!(
        ours.ctx()
            .replace_batch_any_checked([item], [], &guard)
            .is_err()
    );
    held.commit()?;

    let rows = format!("SELECT event->'item'->>'name' FROM \"{table}\" ORDER BY id");
    wait_for("both rows in the log", || {
        client.query(&rows, &[]).is_ok_and(|rows| rows.len() == 2)
    })?;
    fx.insert(&mut client, "marker", "marker")?;
    for host in &hosts {
        wait_for("the marker", || name_of(host, "marker").is_some())?;
    }
    let logged: Vec<String> = client
        .query(&rows, &[])?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(logged, ["theirs", "ours", "marker"]);
    for host in &hosts {
        assert_eq!(name_of(host, "same").as_deref(), Some("ours"));
    }
    Ok(())
}

/// One host wrote every item and then goes silent. A second host starts on those rows and
/// writes each item from two threads at once, plainly and under a revision check, so that
/// it applies them in another order than the log takes them.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_host_started_on_another_hosts_rows_ends_on_the_logs_last_rows_while_that_host_is_silent()
-> TestResult {
    const ITEMS: usize = 300;
    let fx = Fixture::new("tail_silent_peer")?;
    let silent = fx.host()?;
    for item in 0..ITEMS {
        silent.ctx().set(&status(&item.to_string(), "silent"))?;
    }
    let mut client = fx.client()?;
    wait_for("the silent host's rows", || {
        fx.rows(&mut client)
            .is_ok_and(|rows| usize::try_from(rows) == Ok(ITEMS))
    })?;

    let writer = fx.host()?;
    let together = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let (writer, together) = (&writer, &together);
        scope.spawn(move || {
            for item in 0..ITEMS {
                let id = item.to_string();
                let guard = RevisionGuard {
                    entity_type: DemoStatus::ENTITY_NAME_STATIC.into(),
                    item_id: id.as_str().into(),
                    expected: None,
                };
                let checked: Arc<dyn AnyItem> = Arc::new(status(&id, "checked"));
                together.wait();
                writer
                    .ctx()
                    .replace_batch_any_checked([checked], [], &guard)
                    .expect("checked write");
            }
        });
        scope.spawn(move || {
            for item in 0..ITEMS {
                together.wait();
                writer
                    .ctx()
                    .set(&status(&item.to_string(), "plain"))
                    .expect("plain write");
            }
        });
    });
    writer.ctx().set(&status("marker", "marker"))?;
    wait_for("the marker", || name_of(&silent, "marker").is_some())?;
    std::thread::sleep(SETTLE);

    let differing: Vec<_> = (0..ITEMS)
        .map(|item| item.to_string())
        .filter(|id| name_of(&writer, id) != name_of(&silent, id))
        .collect();
    assert_eq!(differing, Vec::<String>::new(), "items the hosts differ on");
    Ok(())
}

/// Both hosts keep writing the same few items, plainly and under a revision check, while
/// their tails read.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn hosts_writing_the_same_items_while_they_tail_end_on_the_logs_last_rows() -> TestResult {
    const ITEMS: usize = 8;
    const WRITES: usize = 400;
    let fx = Fixture::new("tail_contended_events")?;
    let hosts = [fx.host()?, fx.host()?];
    std::thread::scope(|scope| {
        for (h, host) in hosts.iter().enumerate() {
            for writer in 0..2 {
                scope.spawn(move || {
                    for n in 0..WRITES {
                        let id = (n % ITEMS).to_string();
                        let item = status(&id, &format!("host{h}-writer{writer}-{n}"));
                        if n % 10 == 0 {
                            // A status has no revision, so the check always holds.
                            let guard = RevisionGuard {
                                entity_type: DemoStatus::ENTITY_NAME_STATIC.into(),
                                item_id: id.into(),
                                expected: None,
                            };
                            let item: Arc<dyn AnyItem> = Arc::new(item);
                            host.ctx()
                                .replace_batch_any_checked([item], [], &guard)
                                .expect("checked write");
                        } else {
                            host.ctx().set(&item).expect("write");
                        }
                        if n % 50 == 0 {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                });
            }
        }
    });

    let mut client = fx.client()?;
    let table = &fx.config.table;
    wait_for("every row in the log", || {
        client
            .query_one(&format!("SELECT COUNT(*) FROM \"{table}\""), &[])
            .is_ok_and(|row| usize::try_from(row.get::<_, i64>(0)).ok() == Some(4 * WRITES))
    })?;
    fx.insert(&mut client, "marker", "marker")?;
    for host in &hosts {
        wait_for("the marker", || name_of(host, "marker").is_some())?;
    }
    let last = client.query(
        &format!(
            "SELECT DISTINCT ON (item_id) item_id, event->'item'->>'name' FROM \"{table}\" \
             ORDER BY item_id, id DESC"
        ),
        &[],
    )?;
    assert_eq!(last.len(), ITEMS + 1);
    for (h, host) in hosts.iter().enumerate() {
        for row in &last {
            let (id, name): (String, String) = (row.get(0), row.get(1));
            assert_eq!(name_of(host, &id), Some(name), "host {h}, item {id}");
        }
    }
    Ok(())
}

/// The database refuses this host's inserts while it still answers reads, as it does when
/// a right is lost or the disk is full. The host's rows stay queued and are tried again.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn another_hosts_rows_apply_while_the_log_refuses_this_hosts() -> TestResult {
    let fx = Fixture::new("tail_refused_events")?;
    let host = fx.host()?;
    let mut client = fx.client()?;
    let table = &fx.config.table;
    client.batch_execute(&format!(
        "SET myko_test.may_insert = 'yes'; \
         CREATE OR REPLACE FUNCTION {table}_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           IF current_setting('myko_test.may_insert', true) IS DISTINCT FROM 'yes' THEN \
             RAISE EXCEPTION 'inserts are refused'; \
           END IF; RETURN NULL; END $$; \
         CREATE TRIGGER refuse BEFORE INSERT ON \"{table}\" \
           FOR EACH STATEMENT EXECUTE FUNCTION {table}_refuse()"
    ))?;

    host.ctx().set(&status("same", "ours"))?;
    for theirs in ["theirs-1", "theirs-2"] {
        fx.insert(&mut client, "same", theirs)?;
        wait_for(theirs, || name_of(&host, "same").as_deref() == Some(theirs))?;
    }

    host.ctx().set(&status("same", "ours-last"))?;
    client.batch_execute(&format!("DROP TRIGGER refuse ON \"{table}\""))?;
    wait_for("this host's rows in the log", || {
        client
            .query_one(&format!("SELECT COUNT(*) FROM \"{table}\""), &[])
            .is_ok_and(|row| row.get::<_, i64>(0) == 4)
    })?;
    fx.insert(&mut client, "marker", "marker")?;
    wait_for("the marker", || name_of(&host, "marker").is_some())?;
    assert_eq!(name_of(&host, "same").as_deref(), Some("ours-last"));
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn another_hosts_row_applies_after_an_own_row_the_tail_cannot_read() -> TestResult {
    let fx = Fixture::new("tail_unreadable_events")?;
    let host = fx.host()?;
    let mut client = fx.client()?;
    let table = &fx.config.table;
    client.batch_execute(&format!(
        "CREATE OR REPLACE FUNCTION {table}_spoil() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           NEW.event = '{{}}'::jsonb; RETURN NEW; END $$; \
         CREATE TRIGGER spoil BEFORE INSERT ON \"{table}\" \
           FOR EACH ROW EXECUTE FUNCTION {table}_spoil()"
    ))?;
    host.ctx().set(&status("same", "ours"))?;
    wait_for("this host's row in the log", || {
        client
            .query_one(&format!("SELECT COUNT(*) FROM \"{table}\""), &[])
            .is_ok_and(|row| row.get::<_, i64>(0) == 1)
    })?;
    client.batch_execute(&format!("DROP TRIGGER spoil ON \"{table}\""))?;

    fx.insert(&mut client, "same", "theirs")?;
    wait_for("the other host's row", || {
        name_of(&host, "same").as_deref() == Some("theirs")
    })
}

/// An earlier run of a server, under another host id, wrote status `again` and deleted it.
/// The process `start` starts makes `writes` before it reads the snapshot, and its rows stay
/// out of the log until the snapshot is loaded. `open_id` leaves an id below the delete open.
/// Returns the host with the snapshot loaded.
fn written_before_the_snapshot(
    fx: &Fixture,
    open_id: bool,
    start: impl FnOnce(&Fixture) -> MykoServer,
    writes: impl FnOnce(&MykoServer) -> TestResult,
) -> TestResult<(MykoServer, HeldBack)> {
    let held_back = fx.hold_back_hosts()?;
    let (mut client, mut blocker) = (fx.client()?, fx.client()?);
    let table = &fx.config.table;
    if open_id {
        client.batch_execute(&format!(
            "SELECT nextval(pg_get_serial_sequence('\"{table}\"', 'id'))"
        ))?;
    }
    fx.insert(&mut client, "again", "earlier")?;
    let delete = MEvent::from_item(&status("again", "earlier"), MEventType::DEL, &fx.source);
    insert_event(&mut client, table, &fx.source, "again", &delete, None)?;

    let mut unreadable = blocker.transaction()?;
    unreadable.batch_execute(&format!(
        "LOCK TABLE \"{table}_latest\" IN ACCESS EXCLUSIVE MODE"
    ))?;
    let host = start(fx);
    writes(&host)?;
    unreadable.commit()?;
    host.init_postgres_and_wait(Duration::from_secs(30))?;
    Ok((host, held_back))
}

fn a_parent_written_again_keeps_its_child(table: &str, open_id: bool) -> TestResult {
    let fx = Fixture::new(table)?;
    let (host, held_back) =
        written_before_the_snapshot(&fx, open_id, Fixture::starting_host, |host| {
            host.ctx().set(&status("again", "ours"))?;
            host.ctx().set(&DemoTask {
                id: DemoTaskId::from("child"),
                title: "child".into(),
                completed: false,
                status_id: DemoStatusId::from("again"),
            })?;
            Ok(())
        })?;
    held_back.release()?;
    fx.read_to_the_end(&host)?;

    let child_rows: Vec<String> = fx
        .client()?
        .query(
            &format!("SELECT change_type FROM \"{table}\" WHERE item_id = 'child' ORDER BY id"),
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let child_held = holds(&host.ctx().registry, DemoTask::ENTITY_NAME_STATIC, "child");
    assert_eq!(
        (name_of(&host, "again").as_deref(), child_held, child_rows),
        (Some("ours"), true, vec!["SET".to_owned()]),
        "the parent, whether its child is held, and the child's rows in the log"
    );
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_parent_an_earlier_run_deleted_keeps_its_child_when_both_are_written_before_the_snapshot()
-> TestResult {
    a_parent_written_again_keeps_its_child("tail_parent_again", false)
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_parent_written_before_the_snapshot_keeps_its_child_while_an_id_below_its_delete_is_open()
-> TestResult {
    a_parent_written_again_keeps_its_child("tail_parent_again_open_id", true)
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_partitioned_host_holds_what_it_wrote_before_the_snapshot_when_an_earlier_run_deleted_it()
-> TestResult {
    let fx = Fixture::new("tail_partitioned_again")?;
    let (host, held_back) =
        written_before_the_snapshot(&fx, true, Fixture::starting_partitioned_host, |host| {
            Ok(host.ctx().set(&status("again", "ours"))?)
        })?;
    let loaded = name_of(&host, "again");
    held_back.release()?;
    fx.read_to_the_end(&host)?;
    assert_eq!(
        [loaded.as_deref(), name_of(&host, "again").as_deref()],
        [Some("ours"); 2],
        "with the snapshot loaded, and with the host's own row read"
    );
    Ok(())
}

/// Another host's row takes the lower id, and commits while this host's newer row of the
/// item is on its way to the log.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_partitioned_host_keeps_its_row_when_an_older_row_commits_just_before_it() -> TestResult {
    let fx = Fixture::new("tail_partitioned_late_before")?;
    let held_back = fx.hold_back_hosts()?;
    let host = fx.partitioned_host()?;
    let (mut slow, mut client) = (fx.client()?, fx.client()?);

    let mut open = slow.transaction()?;
    fx.insert(&mut open, "same", "older")?;
    fx.insert(&mut open, "late", "late")?;
    fx.insert(&mut client, "marker", "marker")?;
    wait_for("the marker", || name_of(&host, "marker").is_some())?;

    host.ctx().set(&status("same", "ours"))?;
    open.commit()?;
    wait_for("the late rows", || name_of(&host, "late").is_some())?;
    held_back.release()?;
    fx.read_to_the_end(&host)?;

    let last: String = client
        .query_one(
            &format!(
                "SELECT event->'item'->>'name' FROM \"{}\" WHERE item_id = 'same' \
                 ORDER BY id DESC LIMIT 1",
                fx.config.table
            ),
            &[],
        )?
        .get(0);
    assert_eq!(last, "ours");
    assert_eq!(name_of(&host, "same"), Some(last), "the log's last row");
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_live_value_stays_when_the_saved_row_under_it_is_read_back() -> TestResult {
    let fx = Fixture::new("tail_live_value")?;
    let held_back = fx.hold_back_hosts()?;
    fx.insert(&mut fx.client()?, "earlier", "earlier")?;
    let host = fx.host()?;
    host.ctx().set(&status("fader", "saved"))?;
    host.ctx().set_transient(&status("fader", "live"))?;

    held_back.release()?;
    fx.read_to_the_end(&host)?;
    assert_eq!(name_of(&host, "fader").as_deref(), Some("live"));
    Ok(())
}

mod reading {
    use myko::prelude::*;

    #[myko_item]
    pub struct TailReading {
        pub value: f64,
    }
}

use reading::{TailReading, TailReadingId};

/// A log's JSON does not bring every float back to the last bit.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn floats_a_host_wrote_do_not_change_again_when_their_rows_are_read_back() -> TestResult {
    let fx = Fixture::new("tail_float_values")?;
    let held_back = fx.hold_back_hosts()?;
    fx.insert(&mut fx.client()?, "earlier", "earlier")?;
    let host = fx.host()?;
    for n in 1..=200_u32 {
        host.ctx().set(&TailReading {
            id: TailReadingId::from(n.to_string().as_str()),
            value: f64::from(n).sqrt(),
        })?;
    }

    let changes = Arc::new(AtomicUsize::new(0));
    let counted = changes.clone();
    let _watching = host
        .ctx()
        .registry
        .get_or_create(TailReading::ENTITY_NAME_STATIC)
        .entries()
        .materialize()
        .subscribe(move |signal| {
            if matches!(signal, hyphae::Signal::Value(_)) {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
    let before = changes.load(Ordering::SeqCst);
    held_back.release()?;
    fx.read_to_the_end(&host)?;
    assert_eq!(
        changes.load(Ordering::SeqCst),
        before,
        "store changes a watcher saw after the host's writes"
    );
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
