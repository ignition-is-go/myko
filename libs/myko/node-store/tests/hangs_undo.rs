//! Undo and history while the disk hangs, and an undo beside a command that
//! still runs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{path::PathBuf, sync::Arc, time::Duration};

use common::{
    edited::{EditedRow, EditedRowId},
    held::{Control, LIMIT, Release, open, spawn},
    user::command,
};
use myko::{
    command::{
        CommandContext, CommandExecutorAdapter, CommandHandler as _, DynCommandExecutor as _,
    },
    entities::undo::{UndoTransaction, begin_undo_history, undo_latest_matching},
    prelude::*,
    server::{HistoryEntityKey, MykoServerContext, Operation},
    wire::QueryWindow,
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};
use named::SetSlowly;

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(300);

fn set(context: &CommandContext, id: &str, value: i64) {
    let id = id.into();
    context.emit_set(&EditedRow { value, id }).unwrap();
}

mod named {
    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        prelude::*,
    };

    /// Writes one row, and runs for some time after that.
    #[myko_command]
    pub struct SetSlowly {
        pub id: String,
        pub millis: u64,
    }

    impl CommandHandler for SetSlowly {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            super::set(&ctx, &self.id, 2);
            std::thread::sleep(std::time::Duration::from_millis(self.millis));
            Ok(())
        }
    }
}

struct Life {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: PathBuf,
    server: Arc<MykoServerContext>,
}

impl Life {
    fn open(name: &str) -> Self {
        let options = StoreOptions {
            // A command that still runs is waited for as long as a test needs.
            flush_limit: None,
            ..StoreOptions::default()
        };
        Self::open_with(name, options)
    }

    fn open_with(name: &str, options: StoreOptions) -> Self {
        let (store, control, path) = open(name, options);
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let server = Arc::new(server.ctx());
        Self {
            store,
            control,
            path,
            server,
        }
    }

    /// Writes a row, and does not wait for the disk.
    fn edit(&self, user: &str, tx: &str, id: &str, value: i64) {
        let context = command(&self.server, user, tx);
        drop(Operation::run(|| set(&context, id, value)));
    }

    fn undo(&self, user: &str, tx: &str, by: &str) -> flume::Receiver<Result<(), String>> {
        let context = command(&self.server, user, by);
        let transaction_id = tx.into();
        spawn(move || {
            let undo = UndoTransaction { transaction_id }.execute(context);
            undo.map(drop).map_err(|error| error.message)
        })
    }

    fn value(&self, id: &str) -> Option<i64> {
        let id = EditedRowId::from(Arc::<str>::from(id));
        Some(self.server.entity_snapshot::<EditedRow>(&id)?.value)
    }

    fn close(self) {
        drop(self.server);
        self.store.close().unwrap();
        drop(self.store);
        std::fs::remove_dir_all(&self.path).unwrap();
    }
}

#[test]
fn an_undo_on_a_disk_that_hangs_waits_and_holds_up_nobody() {
    let life = Life::open("hangs-undo");
    life.edit("ann", "t1", "r1", 1);
    life.edit("eve", "e1", "r9", 1);
    life.store.flush().unwrap();
    let release = Release(Arc::clone(&life.control));
    life.control.set(|disk| disk.hold = true);
    life.edit("bob", "t2", "r2", 1);
    life.control.until_holds(1);

    // Two ways to undo, and neither has an answer.
    let undone = life.undo("ann", "t1", "u1");
    let context = command(&life.server, "eve", "u2");
    let latest = spawn(move || {
        let undo = undo_latest_matching(context, |_, _| Ok(true));
        undo.map(|undone| undone.is_some())
            .map_err(|error| error.message)
    });
    assert!(undone.recv_timeout(QUIET).is_err());
    assert!(latest.try_recv().is_err());

    // Everybody else writes, and reads what is on the disk.
    let context = command(&life.server, "cid", "t3");
    let wrote = spawn(move || drop(Operation::run(|| set(&context, "r3", 1))));
    wrote.recv_timeout(LIMIT).expect("a write went on");
    let history = life.store.history().unwrap();
    let read = spawn(move || {
        let key = HistoryEntityKey::new(EditedRow::ENTITY_NAME_STATIC, "r1");
        let page = history.entity_history_page(
            &key,
            &QueryWindow {
                offset: 0,
                limit: 9,
            },
        );
        page.map(drop)
    });
    read.recv_timeout(LIMIT).expect("a read went on").unwrap();
    assert_eq!(life.value("r1"), Some(1));

    drop(release);
    undone.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(latest.recv_timeout(LIMIT).unwrap(), Ok(true));
    assert_eq!((life.value("r1"), life.value("r9")), (None, None));
    assert_eq!(life.value("r3"), Some(1));
    // All of it is on the disk with the answer.
    let ids = life.control.ids();
    assert_eq!(ids.iter().filter(|id| *id == "r1").count(), 2, "{ids:?}");
    life.close();
}

#[test]
fn a_start_of_undo_history_on_a_disk_that_hangs_waits_and_holds_up_nobody() {
    let life = Life::open("hangs-undo-start");
    let release = Release(Arc::clone(&life.control));
    life.control.set(|disk| disk.hold = true);
    let server = Arc::clone(&life.server);
    let begun = spawn(move || begin_undo_history(&server, "b1"));
    assert!(begun.recv_timeout(QUIET).is_err());
    let context = command(&life.server, "cid", "t3");
    let wrote = spawn(move || drop(Operation::run(|| set(&context, "r3", 1))));
    wrote.recv_timeout(LIMIT).expect("a write went on");
    drop(release);
    assert_eq!(begun.recv_timeout(LIMIT).unwrap(), Ok(true));
    assert!(life.control.ids().iter().any(|id| id == "b1"));
    life.close();
}

/// The policy reads the history while others write. What it chose is looked
/// at again when somebody changed a row of it since.
#[test]
fn a_change_made_while_an_undo_reads_is_in_its_way() {
    let life = Life::open("hangs-undo-late");
    life.edit("ann", "t1", "r1", 1);
    life.edit("ann", "t2", "r2", 1);
    life.store.flush().unwrap();
    let mut seen = Vec::new();
    let undone = undo_latest_matching(command(&life.server, "ann", "u1"), |_, history| {
        seen.push(history.transaction_id.to_string());
        if seen.len() == 1 {
            let context = command(&life.server, "bob", "t3");
            let wrote = spawn(move || drop(Operation::run(|| set(&context, "r2", 2))));
            wrote.recv_timeout(LIMIT).expect("a write went on");
        }
        Ok(true)
    });
    let error = undone.map(drop).unwrap_err().message;
    assert!(error.contains("conflicts"), "{error}");
    assert_eq!(seen, ["t2", "t2"], "it did not look again");
    assert_eq!((life.value("r1"), life.value("r2")), (Some(1), Some(2)));
    life.close();
}

/// A new transaction of the same user is the latest one then.
#[test]
fn a_transaction_that_ends_while_an_undo_reads_is_the_latest() {
    let life = Life::open("hangs-undo-latest");
    life.edit("ann", "t1", "r1", 1);
    life.store.flush().unwrap();
    let mut seen = Vec::new();
    let undone = undo_latest_matching(command(&life.server, "ann", "u1"), |_, history| {
        seen.push(history.transaction_id.to_string());
        if seen.len() == 1 {
            // On a thread of its own, as another command of that user is.
            let context = command(&life.server, "ann", "t2");
            let wrote = spawn(move || {
                drop(Operation::run(|| set(&context, "r2", 1)));
                drop(context);
            });
            wrote.recv_timeout(LIMIT).expect("a write went on");
        }
        Ok(true)
    });
    assert_eq!(&*undone.unwrap().unwrap().transaction_id, "t2");
    assert_eq!(seen, ["t1", "t2"]);
    assert_eq!((life.value("r1"), life.value("r2")), (Some(1), None));
    life.close();
}

/// The end of a transaction is stored after its writes. Until then the history
/// does not show that it is the latest one.
#[test]
fn an_undo_waits_for_the_end_of_a_transaction_whose_writes_are_stored() {
    let life = Life::open("hangs-undo-end");
    life.edit("ann", "t1", "r1", 1);
    let context = command(&life.server, "ann", "t2");
    let ((), unstored) = Operation::run(|| set(&context, "r2", 1));
    unstored.wait().unwrap();
    life.store.flush().unwrap();
    let release = Release(Arc::clone(&life.control));
    life.control.set(|disk| disk.hold = true);
    drop(context);
    life.control.until_holds(1);
    let context = command(&life.server, "ann", "u1");
    let undone = spawn(move || undo_latest_matching(context, |_, _| Ok(true)));
    assert!(undone.recv_timeout(QUIET).is_err(), "it did not wait");
    drop(release);
    let undone = undone.recv_timeout(LIMIT).unwrap().unwrap().unwrap();
    assert_eq!(&*undone.transaction_id, "t2");
    life.close();
}

/// A kill at any moment leaves all of the command that runs, or none of it.
/// An undo waits for it when it changed a row of what is undone, and else goes
/// first.
#[test]
fn an_undo_does_not_store_half_of_a_command_that_still_runs() {
    let life = Life::open("hangs-undo-half");
    life.edit("ann", "t1", "r1", 1);
    life.edit("ann", "t4", "r2", 1);
    life.store.flush().unwrap();
    let context = command(&life.server, "bob", "t2");
    let (wrote, half) = flume::bounded(1);
    let (go_on, goes_on) = flume::bounded::<()>(1);
    let runs = spawn(move || {
        let ((), unstored) = Operation::run(|| {
            set(&context, "r2", 2);
            wrote.send(()).unwrap();
            goes_on.recv_timeout(LIMIT).unwrap();
            set(&context, "r3", 1);
        });
        unstored.wait()
    });
    half.recv_timeout(LIMIT).unwrap();
    let count = |id: &str| {
        let ids = life.control.ids();
        ids.iter().filter(|held| *held == id).count()
    };
    let other = life.undo("ann", "t1", "u1");
    other.recv_timeout(LIMIT).expect("it went first").unwrap();
    assert_eq!((life.value("r1"), count("r1")), (None, 2));
    let undone = life.undo("ann", "t4", "u4");
    assert!(undone.recv_timeout(QUIET).is_err(), "it did not wait");
    // Whoever does not undo has their answer.
    let context = command(&life.server, "cid", "t3");
    let ((), other) = Operation::run(|| set(&context, "r4", 1));
    spawn(move || other.wait())
        .recv_timeout(LIMIT)
        .expect("a write went on")
        .unwrap();
    assert_eq!(count("r2"), 1, "half of a command is on the disk");
    go_on.send(()).unwrap();
    runs.recv_timeout(LIMIT).unwrap().unwrap();
    // The command changed the row, so it is in the way.
    let error = undone.recv_timeout(LIMIT).unwrap().unwrap_err();
    assert!(error.contains("conflicts"), "{error}");
    assert_eq!((count("r2"), count("r3")), (2, 1));
    assert_eq!(life.value("r2"), Some(2));
    life.close();
}

/// Somebody who writes the value that a row has relies on it. Only the history
/// shows that, once the command is in it.
#[test]
fn a_command_that_still_runs_and_wrote_the_same_value_is_in_the_way() {
    let life = Life::open("hangs-undo-same");
    life.edit("ann", "t1", "r1", 1);
    life.store.flush().unwrap();
    let context = command(&life.server, "bob", "t2");
    let ((undone, value), unstored) = Operation::run(|| {
        set(&context, "r1", 1);
        let undone = life.undo("ann", "t1", "u1");
        assert!(undone.recv_timeout(QUIET).is_err(), "it did not wait");
        (undone, life.value("r1"))
    });
    unstored.wait().unwrap();
    assert_eq!(value, Some(1), "it was undone under the command");
    let error = undone.recv_timeout(LIMIT).unwrap().unwrap_err();
    assert!(error.contains("conflicts"), "{error}");
    drop(context);
    life.close();
}

/// It says which command it waits for, once the time is over.
#[test]
fn an_undo_waits_for_a_command_that_runs_on_no_longer_than_the_limit() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(500)),
        ..StoreOptions::default()
    };
    let life = Life::open_with("hangs-undo-limit", options);
    life.edit("ann", "t1", "r1", 1);
    life.store.flush().unwrap();
    let context = command(&life.server, "bob", "t2");
    // As a client calls it, so it has a name.
    let runs = spawn(move || {
        let slow = SetSlowly {
            id: "r1".into(),
            millis: 2_000,
        };
        let call = CommandExecutorAdapter::<SetSlowly>::new();
        call.execute_from_value(serde_json::to_value(slow).unwrap(), context)
    });
    while life.value("r1") != Some(2) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let undone = life.undo("ann", "t1", "u1").recv_timeout(LIMIT).unwrap();
    let error = undone.unwrap_err();
    // The name that the context of the test has.
    assert!(error.contains("500ms: Edit ("), "{error}");
    assert!(runs.try_recv().is_err(), "it waited for the command");
    runs.recv_timeout(LIMIT).unwrap().unwrap();
    // Now it has an answer.
    let undone = life.undo("ann", "t1", "u2").recv_timeout(LIMIT).unwrap();
    assert!(undone.unwrap_err().contains("conflicts"));
    life.close();
}

/// A command that undoes something in the middle of its work does not wait
/// for its own end.
#[test]
fn a_command_that_undoes_something_itself_ends() {
    let life = Life::open("hangs-undo-inside");
    life.edit("ann", "t1", "r1", 1);
    life.store.flush().unwrap();
    let (context, writes) = (
        command(&life.server, "ann", "u1"),
        command(&life.server, "ann", "w1"),
    );
    let done = spawn(move || {
        let (undone, unstored) = Operation::run(|| {
            set(&writes, "r2", 1);
            drop(writes);
            let transaction_id = "t1".into();
            UndoTransaction { transaction_id }
                .execute(context)
                .map(drop)
                .map_err(|error| error.message)
        });
        let stored = unstored.wait().map_err(|error| error.to_string());
        undone.and(stored)
    });
    done.recv_timeout(LIMIT).expect("it ended").unwrap();
    assert_eq!((life.value("r1"), life.value("r2")), (None, Some(1)));
    life.close();
}
