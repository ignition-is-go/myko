//! The durable saga cursor (levi lv-058a): a service that keeps one reacts to
//! writes made to the shared log while it was down, including a row that
//! commits behind a later id or under the host id a restart reuses, and a
//! restart runs again a reaction a crash cut short. A service that does not load
//! a type is handed none of its rows.
//!
//! Each host is a separate process of this test binary, killed to stop it, so
//! nothing of it keeps reading the log. Run through
//! `cargo flux run test-saga-cursor`, which supplies a disposable database in
//! `MYKO_PROVENANCE_TEST_POSTGRES`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]

use std::{
    io::{BufRead as _, BufReader},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    command::{CommandContext, CommandError},
    entities::demo::{DemoStatus, DemoStatusId, DemoTask},
    event::{MEvent, MEventType},
    item::Eventable as _,
    myko_saga,
    saga::{SagaCommand, SagaContext, SagaHandler},
};
use myko_server::{MykoServer, postgres::PostgresConfig};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Set in a host process to `<table>:<service>`, or
/// `<table>:<service>:<host id>` for a fixed host id.
const HOST_ENV: &str = "MYKO_SAGA_CURSOR_TEST_HOST";
const URL_ENV: &str = "MYKO_PROVENANCE_TEST_POSTGRES";
/// Set in a host process to the one entity type it loads from the log.
const LOADS_ENV: &str = "MYKO_SAGA_CURSOR_TEST_LOADS";
/// A status whose name starts with this leaves its reaction unfinished until
/// the test kills the host, the first time any host reacts to it.
const CRASH: &str = "crash";
/// Longer than the cursor's save interval: a cursor that did not wait for the
/// reaction would be saved past it while the reaction runs.
const CRASH_AFTER: Duration = Duration::from_secs(3);

#[myko_saga]
struct RecordReaction;

impl SagaHandler for RecordReaction {
    type EventItem = DemoStatus;
    type Command = Record;
    const EVENT_TYPE: MEventType = MEventType::SET;

    fn handle(item: DemoStatus, _event: MEvent, ctx: Arc<SagaContext>) -> Option<Record> {
        Some(Record {
            host: ctx.host_id().to_string(),
            name: item.name,
        })
    }
}

/// Writes the reaction to `<table>_reactions`, where the test reads it.
struct Record {
    host: String,
    name: String,
}

impl SagaCommand for Record {
    fn execute_boxed(self: Box<Self>, _ctx: CommandContext) -> Result<(), CommandError> {
        let fail = |error: String| CommandError::new("saga-cursor-test", "Record", error);
        // The synchronous Postgres client cannot run on the saga's runtime thread.
        std::thread::spawn(move || -> Result<(), String> {
            let (table, _, _) = host_spec().ok_or("not a host process")?;
            let url = std::env::var(URL_ENV).map_err(|error| error.to_string())?;
            let mut client =
                postgres::Client::connect(&url, postgres::NoTls).map_err(|e| e.to_string())?;
            let reactions = format!("\"{table}_reactions\"");
            if self.name.starts_with(CRASH) {
                let tried = client
                    .query_one(
                        &format!("SELECT EXISTS (SELECT 1 FROM {reactions} WHERE name = $1)"),
                        &[&format!("attempt:{}", self.name)],
                    )
                    .map_err(|e| e.to_string())?
                    .get::<_, bool>(0);
                if !tried {
                    client
                        .execute(
                            &format!("INSERT INTO {reactions} (host, name) VALUES ($1, $2)"),
                            &[&self.host, &format!("attempt:{}", self.name)],
                        )
                        .map_err(|e| e.to_string())?;
                    // NOTE(ts): The test kills the host from outside: an abort here would
                    // leave a core dump in the working directory.
                    loop {
                        std::thread::park();
                    }
                }
            }
            client
                .execute(
                    &format!("INSERT INTO {reactions} (host, name) VALUES ($1, $2)"),
                    &[&self.host, &self.name],
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .join()
        .map_err(|_| fail("the reaction thread panicked".into()))?
        .map_err(fail)
    }

    fn command_name(&self) -> &'static str {
        "Record"
    }
}

fn host_spec() -> Option<(String, String, Option<uuid::Uuid>)> {
    let spec = std::env::var(HOST_ENV).ok()?;
    let mut parts = spec.splitn(3, ':');
    let (table, service) = (parts.next()?, parts.next()?);
    let host_id = parts.next().map(|id| id.parse().expect("host id"));
    Some((table.to_owned(), service.to_owned(), host_id))
}

/// The body of a host process; returns at once in the test run itself.
#[test]
#[ignore = "runs as a host process of the saga cursor tests"]
fn host() -> TestResult {
    let Some((table, service, host_id)) = host_spec() else {
        return Ok(());
    };
    let config = PostgresConfig {
        url: std::env::var(URL_ENV)?,
        table: table.clone(),
        channel: table,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let mut builder = MykoServer::builder()
            .with_bind_addr(([127, 0, 0, 1], 0).into())
            .with_postgres(config)
            .with_saga_cursor(service);
        if let Some(id) = host_id {
            builder = builder.with_host_id(id);
        }
        if let Ok(kind) = std::env::var(LOADS_ENV) {
            builder = builder.with_postgres_loaded_types([kind]);
        }
        let server = builder
            .after_init(|server| {
                println!("READY {}", server.host_id);
            })
            .build();
        server.run().await
    })
}

struct Fixture {
    url: String,
    config: PostgresConfig,
    source: String,
}

impl Fixture {
    fn new(table: &str) -> TestResult<Self> {
        let url = std::env::var(URL_ENV)?;
        let mut admin = postgres::Client::connect(&url, postgres::NoTls)?;
        for suffix in [
            "",
            "_latest",
            "_transactions",
            "_schema_migrations",
            "_saga_cursors",
            "_reactions",
        ] {
            admin.batch_execute(&format!("DROP TABLE IF EXISTS \"{table}{suffix}\" CASCADE"))?;
        }
        admin.batch_execute(&format!(
            "CREATE TABLE \"{table}_reactions\" (seq BIGSERIAL PRIMARY KEY, host TEXT NOT NULL, name TEXT NOT NULL)"
        ))?;
        let config = PostgresConfig {
            url: url.clone(),
            table: table.into(),
            channel: table.into(),
        };
        myko_server::postgres::migrate(&config)?;
        Ok(Self {
            url,
            config,
            source: uuid::Uuid::new_v4().to_string(),
        })
    }

    fn client(&self) -> TestResult<postgres::Client> {
        Ok(postgres::Client::connect(&self.url, postgres::NoTls)?)
    }

    /// Starts a host process of `service` and waits until it has caught up.
    fn host(&self, service: &str) -> TestResult<Host> {
        spawn_host(&format!("{}:{service}", self.config.table), None)
    }

    /// Starts a host process of `service` under the fixed `host_id`.
    fn host_as(&self, service: &str, host_id: uuid::Uuid) -> TestResult<Host> {
        spawn_host(&format!("{}:{service}:{host_id}", self.config.table), None)
    }

    /// Starts a host process of `service` that loads only `kind` from the log.
    fn host_loading(&self, service: &str, kind: &str) -> TestResult<Host> {
        spawn_host(&format!("{}:{service}", self.config.table), Some(kind))
    }

    /// Inserts a status row as another host would, on `client`, which may be
    /// inside an open transaction.
    fn insert(&self, client: &mut impl postgres::GenericClient, name: &str) -> TestResult<i64> {
        self.insert_as(client, name, &self.source)
    }

    /// Inserts a status row as the host `source` writes it.
    fn insert_as(
        &self,
        client: &mut impl postgres::GenericClient,
        name: &str,
        source: &str,
    ) -> TestResult<i64> {
        let status = DemoStatus {
            id: DemoStatusId::from(name),
            name: name.into(),
            color: String::new(),
            emoji: String::new(),
        };
        let event = MEvent::from_item(&status, MEventType::SET, source);
        let row = client.query_one(
            &format!(
                "INSERT INTO \"{}\" (item_type, item_id, change_type, tx, source_id, event) \
                 VALUES ($1, $2, 'SET', $3, $4, ($5::text)::jsonb) RETURNING id",
                self.config.table
            ),
            &[
                &event.item_type.to_string(),
                &name,
                &event.tx.to_string(),
                &source,
                &serde_json::to_string(&event)?,
            ],
        )?;
        Ok(row.get(0))
    }

    /// Names `host` reacted to, in the order it reacted.
    fn reactions(&self, host: &Host) -> TestResult<Vec<String>> {
        let rows = self.client()?.query(
            &format!(
                "SELECT name FROM \"{}_reactions\" WHERE host = $1 ORDER BY seq",
                self.config.table
            ),
            &[&host.id()],
        )?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    /// The saved cursor of `service`: its watermark and the ids it waits on.
    fn cursor(&self, service: &str) -> TestResult<Option<(i64, Vec<i64>)>> {
        let row = self.client()?.query_opt(
            &format!(
                "SELECT watermark, pending FROM \"{}_saga_cursors\" WHERE service = $1",
                self.config.table
            ),
            &[&service],
        )?;
        Ok(row.map(|row| (row.get(0), row.get(1))))
    }
}

struct Host {
    child: Child,
    id: Option<String>,
}

impl Host {
    fn id(&self) -> String {
        self.id.clone().unwrap_or_default()
    }

    fn kill(mut self) -> TestResult {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts a host process for `spec`, a value of [`HOST_ENV`], loading only
/// `loads` when given, and waits until it has caught up.
fn spawn_host(spec: &str, loads: Option<&str>) -> TestResult<Host> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "host",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HOST_ENV, spec)
        .stdout(Stdio::piped());
    if let Some(kind) = loads {
        command.env(LOADS_ENV, kind);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().ok_or("host has no stdout")?;
    let (ready_tx, ready_rx) = flume::bounded(1);
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // libtest prints `test host ... ` without a newline before the host's own output.
            if let Some((_, id)) = line.split_once("READY ") {
                let _ = ready_tx.send(id.to_owned());
            }
        }
    });
    let mut host = Host { child, id: None };
    host.id = Some(
        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| "host did not become ready")?,
    );
    Ok(host)
}

fn wait_for(what: &str, mut done: impl FnMut() -> TestResult<bool>) -> TestResult {
    let start = Instant::now();
    while !done()? {
        if start.elapsed() > Duration::from_secs(30) {
            return Err(format!("timed out waiting for {what}").into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Longer than a host needs to hand its sagas a replay and react to it, for
/// asserting that nothing more arrives.
const SETTLE: Duration = Duration::from_secs(3);

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_service_reacts_to_writes_made_while_it_was_down() -> TestResult {
    let fx = Fixture::new("saga_cursor_down")?;
    let mut writer = fx.client()?;

    let first = fx.host("svc")?;
    let one = fx.insert(&mut writer, "one")?;
    wait_for("the first host's reaction", || {
        Ok(fx.reactions(&first)? == ["one"])
    })?;
    wait_for("the cursor to pass the first row", || {
        Ok(fx
            .cursor("svc")?
            .is_some_and(|(watermark, _)| watermark >= one))
    })?;
    first.kill()?;

    fx.insert(&mut writer, "two")?;
    let three = fx.insert(&mut writer, "three")?;
    let second = fx.host("svc")?;
    wait_for("the second host's reactions", || {
        Ok(fx.reactions(&second)?.len() >= 2)
    })?;
    std::thread::sleep(SETTLE);
    assert_eq!(fx.reactions(&second)?, ["two", "three"]);

    // Once saved past them, a restart does not hand them over again.
    wait_for("the cursor to pass the replayed rows", || {
        Ok(fx
            .cursor("svc")?
            .is_some_and(|(watermark, _)| watermark >= three))
    })?;
    second.kill()?;
    let third = fx.host("svc")?;
    std::thread::sleep(SETTLE);
    assert_eq!(fx.reactions(&third)?, Vec::<String>::new());
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_row_committing_behind_the_cursor_reaches_the_sagas_after_a_restart() -> TestResult {
    let fx = Fixture::new("saga_cursor_late")?;
    let (mut slow, mut fast) = (fx.client()?, fx.client()?);

    let first = fx.host("svc")?;
    let mut open = slow.transaction()?;
    let late = fx.insert(&mut open, "late")?;
    let after = fx.insert(&mut fast, "after")?;
    assert!(late < after);
    wait_for("the first host's reaction", || {
        Ok(fx.reactions(&first)? == ["after"])
    })?;
    wait_for("the cursor to pass the later row", || {
        Ok(fx
            .cursor("svc")?
            .is_some_and(|(watermark, pending)| watermark >= after && pending.contains(&late)))
    })?;
    first.kill()?;
    open.commit()?;

    let second = fx.host("svc")?;
    wait_for("the second host's reaction", || {
        Ok(!fx.reactions(&second)?.is_empty())
    })?;
    std::thread::sleep(SETTLE);
    assert_eq!(fx.reactions(&second)?, ["late"]);
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_new_service_starts_at_the_end_of_the_log() -> TestResult {
    let fx = Fixture::new("saga_cursor_new")?;
    let mut writer = fx.client()?;
    fx.insert(&mut writer, "history")?;

    let first = fx.host("svc")?;
    fx.insert(&mut writer, "new")?;
    wait_for("the reaction", || Ok(!fx.reactions(&first)?.is_empty()))?;
    std::thread::sleep(SETTLE);
    assert_eq!(fx.reactions(&first)?, ["new"]);
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_reaction_cut_short_by_a_crash_runs_again_after_a_restart() -> TestResult {
    let fx = Fixture::new("saga_cursor_crash")?;
    let mut writer = fx.client()?;

    let first = fx.host("svc")?;
    let crash = fx.insert(&mut writer, CRASH)?;
    wait_for("the first host to start reacting", || {
        Ok(fx.reactions(&first)? == [format!("attempt:{CRASH}")])
    })?;
    std::thread::sleep(CRASH_AFTER);
    let (watermark, _) = fx.cursor("svc")?.ok_or("no cursor")?;
    assert!(
        watermark < crash,
        "the cursor passed row {crash} before its reaction finished"
    );
    first.kill()?;

    let second = fx.host("svc")?;
    wait_for("the second host's reaction", || {
        Ok(!fx.reactions(&second)?.is_empty())
    })?;
    assert_eq!(fx.reactions(&second)?, [CRASH]);
    Ok(())
}

#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_restart_under_the_same_host_id_reacts_to_rows_written_under_it() -> TestResult {
    let fx = Fixture::new("saga_cursor_same_id")?;
    let mut writer = fx.client()?;
    let id = uuid::Uuid::new_v4();

    let first = fx.host_as("svc", id)?;
    wait_for("the first host's cursor", || {
        Ok(fx.cursor("svc")?.is_some())
    })?;
    first.kill()?;

    // A row the host wrote before it stopped, while its sagas had not reacted.
    fx.insert_as(&mut writer, "mine", &id.to_string())?;
    let second = fx.host_as("svc", id)?;
    wait_for("the second host's reaction", || {
        Ok(!fx.reactions(&second)?.is_empty())
    })?;
    std::thread::sleep(SETTLE);
    assert_eq!(fx.reactions(&second)?, ["mine"]);
    Ok(())
}

/// A service that leaves its saga's type out of what it loads reacts to none of
/// its rows: neither those written while it was down nor those it tails.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_service_that_does_not_load_a_type_is_handed_none_of_its_rows() -> TestResult {
    let fx = Fixture::new("saga_cursor_unloaded")?;
    let mut writer = fx.client()?;

    let first = fx.host_loading("svc", DemoTask::ENTITY_NAME_STATIC)?;
    wait_for("the first host's cursor", || {
        Ok(fx.cursor("svc")?.is_some())
    })?;
    first.kill()?;

    fx.insert(&mut writer, "while-down")?;
    let second = fx.host_loading("svc", DemoTask::ENTITY_NAME_STATIC)?;
    fx.insert(&mut writer, "tailed")?;
    std::thread::sleep(SETTLE);
    assert_eq!(fx.reactions(&second)?, Vec::<String>::new());
    Ok(())
}
