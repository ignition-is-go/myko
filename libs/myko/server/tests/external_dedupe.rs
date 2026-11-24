//! Durable deduplication of raw external SETs (`#[myko_external(SET, dedupe)]`).
#![allow(clippy::panic_in_result_fn)]

use std::{sync::Arc, time::Duration};

use myko::{
    prelude::*,
    search::SearchIndex,
    server::{
        HandlerRegistry, MykoServerContext, MykoServerRuntime, Persister, RelationshipManager,
        persister::PersisterRouter,
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use myko_server::postgres::{
    PostgresConfig, PostgresConsumer, PostgresHistoryReplayProvider, PostgresProducer,
};
use postgres::{Client, NoTls};
use uuid::Uuid;

type TestResult<T = ()> = anyhow::Result<T>;

mod deduped {
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item]
    #[myko::myko_external(SET, DEL, dedupe)]
    pub struct DedupedRecord {
        pub value: i32,
        #[myko_client_id]
        pub connection: Option<Arc<str>>,
    }
}

mod plain {
    use myko::prelude::*;

    #[myko_item]
    #[myko::myko_external(SET)]
    pub struct PlainRecord {
        pub value: i32,
    }
}

use deduped::{DedupedRecord, DedupedRecordId};
use plain::{PlainRecord, PlainRecordId};

struct Fixture {
    config: PostgresConfig,
    client: Client,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let url = std::env::var("MYKO_HISTORY_TEST_URL")?;
        let table = format!("dedupe_{}", Uuid::new_v4().simple());
        let config = PostgresConfig {
            url: url.clone(),
            channel: table.clone(),
            table,
        };
        Ok(Self {
            config,
            client: Client::connect(&url, NoTls)?,
        })
    }

    fn rows(&mut self, item_id: &str) -> TestResult<Vec<(String, String)>> {
        let sql = format!(
            "SELECT change_type, event->'item'->>'value' FROM \"{}\" WHERE item_id = $1 ORDER BY id",
            self.config.table
        );
        Ok(self
            .client
            .query(&sql, &[&item_id])?
            .iter()
            .map(|row| {
                (
                    row.get(0),
                    row.get::<_, Option<String>>(1).unwrap_or_default(),
                )
            })
            .collect())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let t = &self.config.table;
        let _ = self.client.batch_execute(&format!(
            "DROP TABLE IF EXISTS \"{t}\", \"{t}_latest\", \"{t}_transactions\", \"{t}_schema_migrations\" CASCADE"
        ));
    }
}

struct Server {
    ctx: Arc<MykoServerContext>,
    persister: Arc<dyn Persister>,
}

impl Server {
    fn start(config: &PostgresConfig, host_id: Uuid) -> TestResult<Self> {
        let producer = PostgresProducer::new(config, host_id).map_err(anyhow::Error::msg)?;
        let persister: Arc<dyn Persister> = Arc::new(producer.handle());
        let mut router = PersisterRouter::default();
        router.set_default(Some(persister.clone()));
        let ctx = Arc::new(MykoServerContext::new(
            host_id,
            Arc::new(StoreRegistry::new()),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(router),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        ));
        Ok(Self { ctx, persister })
    }

    /// The WebSocket ingest entry point, after connection normalization.
    fn external(&self, item: &impl ToValue, entity: &str, change: MEventType) -> TestResult {
        let applied = self.ctx.apply_event(MEvent {
            item: item.to_value(),
            change_type: change,
            item_type: entity.into(),
            created_at: "2026-11-23T00:00:00Z".into(),
            tx: Uuid::new_v4().to_string().into(),
            source_id: None,
        })?;
        anyhow::ensure!(applied, "external event must be accepted");
        self.persister.flush().map_err(anyhow::Error::msg)
    }

    fn skipped(&self) -> u64 {
        self.persister
            .health()
            .total_skipped_unchanged
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn record(id: &str, value: i32, connection: &str) -> DedupedRecord {
    DedupedRecord {
        id: DedupedRecordId(id.into()),
        value,
        connection: Some(connection.into()),
    }
}

const DEDUPED: &str = "DedupedRecord";

#[test]
#[ignore = "requires MYKO_HISTORY_TEST_URL pointing to a dedicated temporary database"]
fn identical_external_set_is_not_appended_but_changes_are() -> TestResult {
    let mut f = Fixture::new()?;
    let server = Server::start(&f.config, Uuid::new_v4())?;
    let store = server.ctx.registry.get_or_create(DEDUPED);
    let diffs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = diffs.clone();
    let _guard = store.subscribe_diffs(move |_| {
        seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });

    server.external(&record("a", 1, "c1"), DEDUPED, MEventType::SET)?;
    let diffs_after_first = diffs.load(std::sync::atomic::Ordering::Relaxed);
    server.external(&record("a", 1, "c1"), DEDUPED, MEventType::SET)?;
    server.external(&record("a", 1, "c1"), DEDUPED, MEventType::SET)?;
    assert_eq!(
        f.rows("a")?,
        vec![("SET".into(), "1".into())],
        "first SET only"
    );
    assert_eq!(server.skipped(), 2, "skips are counted");
    assert_eq!(
        diffs.load(std::sync::atomic::Ordering::Relaxed),
        diffs_after_first,
        "identical SET emits no diff"
    );

    server.external(&record("a", 2, "c1"), DEDUPED, MEventType::SET)?;
    server.external(&record("a", 2, "c1"), DEDUPED, MEventType::DEL)?;
    server.external(&record("a", 2, "c1"), DEDUPED, MEventType::SET)?;
    server.external(&record("a", 2, "c2"), DEDUPED, MEventType::SET)?;
    assert_eq!(
        f.rows("a")?,
        vec![
            ("SET".into(), "1".into()),
            ("SET".into(), "2".into()),
            ("DEL".into(), "2".into()),
            ("SET".into(), "2".into()),
            ("SET".into(), "2".into()),
        ],
        "changes, SET after DEL, and a new connection are all recorded"
    );
    Ok(())
}

#[test]
#[ignore = "requires MYKO_HISTORY_TEST_URL pointing to a dedicated temporary database"]
fn unmarked_and_internal_sets_and_other_servers_still_append() -> TestResult {
    let mut f = Fixture::new()?;
    let server = Server::start(&f.config, Uuid::new_v4())?;
    let plain = PlainRecord {
        id: PlainRecordId("p".into()),
        value: 1,
    };
    server.external(&plain, "PlainRecord", MEventType::SET)?;
    server.external(&plain, "PlainRecord", MEventType::SET)?;
    assert_eq!(f.rows("p")?.len(), 2, "unmarked entity is unchanged");

    let internal = Arc::new(record("i", 1, "c1"));
    server.ctx.set_dyn(internal.clone())?;
    server.ctx.set_dyn(internal)?;
    server.persister.flush().map_err(anyhow::Error::msg)?;
    assert_eq!(f.rows("i")?.len(), 2, "server-originated SET is unchanged");

    server.external(&record("s", 1, "c1"), DEDUPED, MEventType::SET)?;
    let peer = Server::start(&f.config, Uuid::new_v4())?;
    peer.external(&record("s", 1, "c1"), DEDUPED, MEventType::SET)?;
    assert_eq!(
        f.rows("s")?.len(),
        2,
        "another server re-records an identical item under its own source"
    );
    server.external(&record("s", 1, "c1"), DEDUPED, MEventType::SET)?;
    assert_eq!(
        f.rows("s")?.len(),
        3,
        "the first server is no longer the head's source"
    );
    assert_eq!(server.skipped(), 0);
    Ok(())
}

#[test]
#[ignore = "requires MYKO_HISTORY_TEST_URL pointing to a dedicated temporary database"]
fn replaying_the_log_restores_the_same_store() -> TestResult {
    let f = Fixture::new()?;
    let server = Server::start(&f.config, Uuid::new_v4())?;
    for value in [1, 1, 2, 2, 2, 1] {
        server.external(&record("r", value, "c1"), DEDUPED, MEventType::SET)?;
        server.external(&record("q", 7, "c1"), DEDUPED, MEventType::SET)?;
    }
    assert!(server.skipped() > 0);

    let restarted = Arc::new(StoreRegistry::new());
    let consumer = PostgresConsumer::start(
        &f.config,
        Uuid::new_v4(),
        Arc::new(HandlerRegistry::new()),
        restarted.clone(),
        Arc::new(PostgresHistoryReplayProvider::new(f.config.clone())),
    )
    .map_err(anyhow::Error::msg)?;
    consumer
        .wait_until_caught_up(Duration::from_secs(10))
        .map_err(anyhow::Error::msg)?;
    for id in ["r", "q"] {
        let key: Arc<str> = id.into();
        let live = server.ctx.registry.get_or_create(DEDUPED).get_value(&key);
        let replayed = restarted.get_or_create(DEDUPED).get_value(&key);
        assert_eq!(
            live.map(|item| item.to_value()),
            replayed.map(|item| item.to_value()),
            "{id} replays to the live state"
        );
    }
    Ok(())
}
