//! Who waits for the disk and who does not: a command is answered once all it
//! wrote is stored, and nobody else waits for that.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

use common::{
    held::{Control, LIMIT, Release, close, note, open, open_again, spawn, titled},
    note::{DeleteStoreNotes, StoreNote, StoreNoteId},
    put::{Glance, PutNote, PutTwo},
};
use myko::{
    client::{ConnectionStatus, MykoClient},
    command::{CommandContext, CommandHandlerRegistration, CommandId},
    hyphae::Gettable as _,
    request::RequestContext,
    server::{NotStored, Operation, Persister as _},
    wire::MEvent,
};
use myko_node_store::{FLUSH_TIMEOUT_ENV, NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(300);

type Stored = flume::Receiver<Result<(), NotStored>>;

/// Writes `events` as one operation, and returns its answer once it comes.
fn operate(store: &NodeStore, events: Vec<MEvent>) -> Stored {
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        for event in events {
            persister.persist(event).unwrap();
        }
    });
    answer_of(unstored)
}

fn answer_of(unstored: myko::server::Unstored) -> Stored {
    let (told, answer) = flume::unbounded();
    unstored.when_stored(move |stored| told.send(stored).unwrap());
    answer
}

fn ok(answer: &Stored) {
    assert_eq!(answer.recv_timeout(LIMIT), Ok(Ok(())));
    assert!(answer.try_recv().is_err(), "it was answered twice");
}

fn waits(answer: &Stored) {
    assert!(answer.recv_timeout(QUIET).is_err(), "it was answered");
}

/// The disk is in the middle of a commit, so what comes next waits together.
fn busy(name: &str, options: StoreOptions) -> (Arc<NodeStore>, Arc<Control>, std::path::PathBuf) {
    let (store, control, path) = open(name, options);
    control.set(|disk| disk.hold = true);
    store.persister().persist(note("first")).unwrap();
    control.until_holds(1);
    (store, control, path)
}

#[test]
fn an_operation_is_answered_after_its_commit_and_one_commit_answers_all_that_wait() {
    let (store, control, path) = busy("answered-together", StoreOptions::default());
    let _release = Release(Arc::clone(&control));
    let commits = store.status().commits;
    // A debug build takes milliseconds for an entry, and commits by time.
    let count = if cfg!(debug_assertions) { 2 } else { 64 };
    let answers: Vec<_> = (0..count)
        .map(|number| {
            let rows = vec![note(&format!("a{number}")), note(&format!("b{number}"))];
            operate(&store, rows)
        })
        .collect();
    waits(&answers[0]);
    // One that wrote nothing waits for nothing.
    ok(&operate(&store, Vec::new()));
    // The held commit, and one more.
    control.set(|disk| disk.passes = 1);
    control.until_holds(2);
    waits(&answers[0]);
    control.set(|disk| disk.passes = 1);
    answers.iter().for_each(ok);
    assert_eq!(store.status().commits, commits + 2);
    drop(_release);
    close(store, &path);
}

#[test]
fn work_that_another_thread_still_does_for_an_operation_belongs_to_its_answer() {
    let (store, control, path) = open("answered-elsewhere", StoreOptions::default());
    let persister = store.persister();
    let (go, goes) = flume::bounded::<()>(1);
    let (_, unstored) = Operation::run(|| {
        let operation = Operation::current();
        std::thread::spawn(move || {
            Operation::within(operation, || {
                goes.recv().unwrap();
                persister.persist(note("late")).unwrap();
            });
        })
    });
    let answer = answer_of(unstored);
    waits(&answer);
    go.send(()).unwrap();
    ok(&answer);
    assert_eq!(control.ids(), ["late"]);
    close(store, &path);
}

#[test]
fn a_disk_that_fails_answers_with_an_error_and_the_change_can_still_be_stored() {
    let (store, control, path) = open("answered-fails", StoreOptions::default());
    let _release = Release(Arc::clone(&control));
    control.set(|disk| disk.fail = true);
    for id in ["n1", "n2"] {
        let answer = operate(&store, vec![note(id)]).recv_timeout(LIMIT);
        let Ok(Err(NotStored::Unknown(why))) = answer else {
            panic!("{id}: {answer:?}");
        };
        assert!(why.contains("refused the commit"), "{why}");
        // The disk said so, and nobody waited for the limit.
        assert!(!why.contains(FLUSH_TIMEOUT_ENV), "{why}");
    }
    control.set(|disk| disk.fail = false);
    ok(&operate(&store, vec![note("n3")]));
    assert_eq!(control.ids(), ["n1", "n2", "n3"]);
    close(store, &path);
}

#[test]
fn a_disk_that_hangs_ends_the_wait_after_the_limit_and_never_when_that_is_off() {
    let options = |flush_limit| StoreOptions {
        flush_limit,
        ..StoreOptions::default()
    };
    let limit = Duration::from_millis(600);
    let (store, control, path) = busy("answered-hangs", options(Some(limit)));
    let release = Release(Arc::clone(&control));
    let began = Instant::now();
    let answer = operate(&store, vec![note("n1")]).recv_timeout(LIMIT);
    assert!(began.elapsed() >= limit, "{:?}", began.elapsed());
    let Ok(Err(NotStored::Unknown(why))) = answer else {
        panic!("{answer:?}");
    };
    assert!(why.contains(FLUSH_TIMEOUT_ENV), "{why}");
    drop(release);
    ok(&operate(&store, vec![note("n2")]));
    assert_eq!(control.ids(), ["first", "n1", "n2"]);
    close(store, &path);

    let (store, control, path) = busy("answered-waits-on", options(None));
    let release = Release(Arc::clone(&control));
    let answer = operate(&store, vec![note("n1")]);
    assert!(answer.recv_timeout(limit * 4).is_err());
    drop(release);
    ok(&answer);
    close(store, &path);
}

#[test]
fn a_store_that_closes_answers_everybody_who_waits() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(500)),
        ..StoreOptions::default()
    };
    let (store, control, path) = busy("answered-close", options);
    let release = Release(Arc::clone(&control));
    let answer = operate(&store, vec![note("n1")]);
    let persister = store.persister();
    let (go, goes) = flume::bounded::<()>(1);
    let (began, begins) = flume::bounded::<()>(1);
    let runs = spawn(move || {
        let ((), unstored) = Operation::run(|| {
            persister.persist(note("n2")).unwrap();
            began.send(()).unwrap();
            goes.recv().unwrap();
        });
        answer_of(unstored).recv_timeout(LIMIT)
    });
    begins.recv().unwrap();
    let refused = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    assert!(refused.recv_timeout(LIMIT).unwrap().is_err());
    assert!(answer.recv_timeout(LIMIT).unwrap().is_err());
    go.send(()).unwrap();
    let late = runs.recv_timeout(LIMIT).unwrap();
    assert!(matches!(late, Ok(Err(NotStored::Unknown(_)))), "{late:?}");
    drop(release);
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn a_node_whose_thread_is_gone_answers_everybody_who_waits() {
    let options = StoreOptions {
        flush_limit: None,
        ..StoreOptions::default()
    };
    let (store, control, path) = busy("answered-broken", options);
    let answer = operate(&store, vec![note("n1")]);
    control.set(|disk| {
        disk.breaks = true;
        disk.hold = false;
    });
    let answered = answer.recv_timeout(LIMIT);
    assert!(
        matches!(answered, Ok(Err(NotStored::Unknown(_)))),
        "{answered:?}"
    );
    assert!(store.close().is_err());
    std::fs::remove_dir_all(&path).unwrap();
}

/// One command, one commit. The first one writes a row and still runs when
/// others end.
#[test]
fn the_rows_of_an_operation_are_in_one_commit_and_only_its_followers_wait() {
    let (store, control, path) = open("answered-one-commit", StoreOptions::default());
    let founding = control.committed();
    let persister = store.persister();
    let (go, goes) = flume::bounded::<()>(1);
    let (began, begins) = flume::bounded::<()>(1);
    let first = spawn(move || {
        let ((), unstored) = Operation::run(|| {
            persister.persist(titled("shared", "first")).unwrap();
            began.send(()).unwrap();
            goes.recv().unwrap();
            persister.persist(note("own")).unwrap();
        });
        unstored.wait()
    });
    begins.recv().unwrap();
    // Another row waits for nobody, whether somebody asks or not.
    ok(&operate(&store, vec![note("beside")]));
    store.persister().persist(note("live")).unwrap();
    control.until_committed(founding + 2);
    assert_eq!(control.ids(), ["beside", "live"]);
    // It must not come before what the row had.
    let follows = operate(&store, vec![titled("shared", "second"), note("with it")]);
    // Nobody asks about this one, and it keeps its place all the same.
    let persister = store.persister();
    persister.persist(titled("shared", "third")).unwrap();
    waits(&follows);
    assert_eq!(control.ids(), ["beside", "live"]);
    let commits = store.status().commits;
    go.send(()).unwrap();
    assert_eq!(first.recv_timeout(LIMIT), Ok(Ok(())));
    ok(&follows);
    assert_eq!(store.status().commits, commits + 1);
    assert_eq!(
        control.ids(),
        [
            "beside", "live", "shared", "shared", "with it", "shared", "own"
        ]
    );
    close(store, &path);
}

#[test]
fn an_operation_waits_for_one_that_runs_on_no_longer_than_the_limit() {
    let options = StoreOptions {
        together_limit: Some(Duration::from_millis(400)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("answered-together-limit", options);
    let persister = store.persister();
    let mut answers = Vec::new();
    let ((), unstored) = Operation::run(|| {
        persister.persist(titled("shared", "first")).unwrap();
        let follows = {
            let store = Arc::clone(&store);
            spawn(move || operate(&store, vec![titled("shared", "second")]))
        };
        let follows = follows.recv_timeout(LIMIT).unwrap();
        waits(&follows);
        ok(&follows);
        assert_eq!(control.ids(), ["shared", "shared"]);
        // A flush does not wait for it either.
        persister.persist(note("more")).unwrap();
        store.flush().unwrap();
        assert_eq!(control.ids().len(), 3);
        answers.push(follows);
    });
    ok(&answer_of(unstored));
    close(store, &path);
}

/// The server is loaded after rows were written, as when a service writes
/// some before it starts to serve.
#[test]
fn a_load_has_what_was_written_since_the_store_opened() {
    let (store, control, path) = open("load-after-writes", StoreOptions::default());
    store.persister().persist(titled("old", "1")).unwrap();
    store.persister().persist(note("gone")).unwrap();
    store.close().unwrap();
    drop(store);
    let store = open_again(&control, &path, StoreOptions::default());
    let persister = store.persister();
    persister.persist(titled("old", "2")).unwrap();
    persister.persist(note("new")).unwrap();
    persister
        .persist(MEvent {
            change_type: myko::wire::MEventType::DEL,
            ..note("gone")
        })
        .unwrap();
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let title = |id: &str| {
        let key = StoreNoteId::from(Arc::<str>::from(id));
        let row = server.ctx().entity_snapshot::<StoreNote>(&key)?;
        Some(row.title.clone())
    };
    assert_eq!(title("old").as_deref(), Some("2"));
    assert_eq!(title("new").as_deref(), Some("new"));
    assert_eq!(title("gone"), None);
    drop(server);
    close(store, &path);
}

/// A caller inside the process, such as the MCP endpoint without its own way
/// to wait, runs a command by its name.
#[test]
fn a_command_run_by_its_name_returns_once_it_is_stored() {
    let (store, control, path) = open("answered-by-name", StoreOptions::default());
    let release = Release(Arc::clone(&control));
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let ctx = Arc::new(server.ctx());
    let run = move |id: &str| {
        let command = serde_json::json!({ "id": id, "title": "t" });
        let request = RequestContext::internal(format!("tx-{id}").into(), ctx.host_id, "test");
        let context = CommandContext::new("PutNote".into(), Arc::new(request), ctx.clone());
        let registered = myko::inventory::iter::<CommandHandlerRegistration>
            .into_iter()
            .find(|registered| registered.command_id == "PutNote")
            .unwrap();
        spawn(move || (registered.factory)().execute_from_value(command, context))
    };
    control.set(|disk| disk.hold = true);
    let answer = run("n1");
    assert!(answer.recv_timeout(QUIET).is_err(), "it did not wait");
    control.set(|disk| disk.hold = false);
    answer.recv_timeout(LIMIT).unwrap().unwrap();
    control.set(|disk| disk.fail = true);
    let error = run("n2").recv_timeout(LIMIT).unwrap().unwrap_err();
    assert!(error.message.contains("may still be stored"), "{error:?}");
    drop((release, server));
    close(store, &path);
}

struct Caller(MykoClient);

impl Caller {
    fn connect(address: SocketAddr) -> Self {
        let deadline = Instant::now() + LIMIT;
        while TcpStream::connect(address).is_err() {
            assert!(Instant::now() < deadline, "the server did not listen");
            std::thread::sleep(Duration::from_millis(5));
        }
        let client = MykoClient::new_with_auto_reconnect(false);
        client.set_address(Some(format!("ws://{address}/myko")));
        while !matches!(
            client.connection_status_sync(),
            ConnectionStatus::Connected(_)
        ) {
            assert!(Instant::now() < deadline, "a client did not connect");
            std::thread::sleep(Duration::from_millis(5));
        }
        Self(client)
    }

    fn call<C>(&self, command: &C) -> impl Fn(Duration) -> Option<Result<(), String>> + use<C>
    where
        C: serde::Serialize + Clone + CommandId,
    {
        let answer = self.0.send_command::<_, serde_json::Value>(command);
        move |limit| {
            let deadline = Instant::now() + limit;
            loop {
                if let Some(answer) = answer.get() {
                    return Some(answer.map(drop));
                }
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

#[test]
fn over_a_connection_only_the_command_that_wrote_waits_for_the_disk() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(3)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("answered-connection", options);
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let server = MykoServer::builder()
        .with_bind_addr(address)
        .with_store(store.clone())
        .build();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let ctx = server.ctx();
    runtime.spawn(async move { server.run().await });
    let (one, other) = (Caller::connect(address), Caller::connect(address));
    let put = |id: &str| PutNote {
        id: id.into(),
        title: "t".into(),
    };
    assert_eq!(one.call(&put("n0"))(LIMIT), Some(Ok(())));
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);

    let two = PutTwo {
        first: "n1".into(),
        second: "n2".into(),
    };
    let wrote = one.call(&two);
    let deleted = other.call(&DeleteStoreNotes {
        ids: vec!["n0".into()],
    });
    assert_eq!(wrote(QUIET), None, "a command was answered too early");
    assert_eq!(deleted(QUIET), None, "a delete was answered too early");
    // The same connection and another one go on, and see the change.
    for caller in [&one, &other] {
        assert_eq!(
            caller.call(&Glance { id: "n2".into() })(LIMIT),
            Some(Ok(()))
        );
    }
    control.set(|disk| disk.hold = false);
    assert_eq!(wrote(LIMIT), Some(Ok(())));
    assert_eq!(deleted(LIMIT), Some(Ok(())));
    let mut ids = control.ids();
    ids.retain(|id| id.starts_with('n') && id.len() == 2);
    ids.sort_unstable();
    assert_eq!(ids, ["n0", "n0", "n1", "n2"]);

    // A disk that hangs, and then one that fails.
    control.set(|disk| disk.hold = true);
    let error = one.call(&put("n3"))(LIMIT).unwrap().unwrap_err();
    assert!(error.contains("may still be stored"), "{error}");
    control.set(|disk| {
        disk.fail = true;
        disk.hold = false;
    });
    let error = one.call(&put("n4"))(LIMIT).unwrap().unwrap_err();
    assert!(error.contains("may still be stored"), "{error}");
    let key = StoreNoteId::from(Arc::<str>::from("n4"));
    assert!(ctx.entity_snapshot::<StoreNote>(&key).is_some());
    drop(release);
    store.close().unwrap();
    runtime.shutdown_background();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}
