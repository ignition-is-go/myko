//! A close that comes while a store is behind by thousands of writes, with
//! commands that still run and others that wait for their answer. What was
//! answered is on the disk, and what is not there was not said to be done.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use common::held::{Control, LIMIT, Release, cut, note, open, open_again, spawn};
use myko::server::{NotStored, Operation, Persister};
use myko_node_store::{CLOSED, NodeStore, StoreOptions};
use myko_server::DurableStore as _;

/// How many writes nobody asked for wait. More than one commit takes.
const BEHIND: usize = if cfg!(debug_assertions) { 3000 } else { 9000 };
/// How many commands are at their end and wait for their answer.
const ENDED: usize = 12;
/// The rows each of them wrote.
const ROWS: usize = 3;

/// What a command was told, and the rows that the disk held at that moment.
type Told = (String, Result<(), NotStored>, BTreeSet<String>);

fn rows_of(name: &str) -> Vec<String> {
    (0..ROWS).map(|row| format!("{name}-{row}")).collect()
}

fn on_disk(control: &Control) -> BTreeSet<String> {
    // A copy, so that the disk goes on while this reads.
    common::changed_ids(&control.records())
        .into_iter()
        .collect()
}

/// A command that writes its first row, and the others once it may go on.
struct Runs {
    goes_on: flume::Sender<()>,
    told: flume::Receiver<Told>,
}

fn runs(store: &NodeStore, control: &Arc<Control>, name: &'static str) -> Runs {
    let (persister, control) = (store.persister(), Arc::clone(control));
    let ((goes_on, goes), (told, tell)) = (flume::bounded(1), flume::bounded(1));
    let (began, begins) = flume::bounded(1);
    std::thread::spawn(move || {
        let ((), unstored) = Operation::run(|| {
            for (row, id) in rows_of(name).iter().enumerate() {
                // One that is refused fails the command, and its end still comes.
                let _refused = persister.persist(note(id));
                if row == 0 {
                    began.send(()).unwrap();
                    let _ends = goes.recv();
                }
            }
        });
        let answer = unstored.wait();
        drop(told.send((name.to_owned(), answer, on_disk(&control))));
    });
    begins.recv_timeout(LIMIT).unwrap();
    Runs {
        goes_on,
        told: tell,
    }
}

struct Behind {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: PathBuf,
    /// The answers of the commands that are at their end.
    told: flume::Receiver<Told>,
}

/// A store whose disk holds its first commit. Commands that are at their end
/// are all over what waits.
fn behind(name: &str, limit: Duration) -> Behind {
    let options = StoreOptions {
        flush_limit: Some(limit),
        ..StoreOptions::default()
    };
    let (store, control, path) = open(name, options);
    control.set(|disk| disk.hold = true);
    let persister = store.persister();
    let (tell, told) = flume::unbounded();
    for number in 0..BEHIND {
        persister.persist(note(&format!("w{number}"))).unwrap();
        if number % (BEHIND / ENDED) == 0 {
            let name = format!("c{number}");
            let ((), unstored) = Operation::run(|| {
                for id in rows_of(&name) {
                    persister.persist(note(&id)).unwrap();
                }
            });
            let (tell, control) = (tell.clone(), Arc::clone(&control));
            // Here and not on another thread, because the end of a command has
            // its place among the writes from this call on.
            unstored.when_stored(move |answer| {
                drop(tell.send((name, answer, on_disk(&control))));
            });
        }
    }
    Behind {
        store,
        control,
        path,
        told,
    }
}

impl Behind {
    fn close(&self) -> flume::Receiver<Result<(), String>> {
        let store = Arc::clone(&self.store);
        let (done, closed) = flume::bounded(1);
        std::thread::spawn(move || drop(done.send(store.close())));
        self.until_closing();
        closed
    }

    fn until_closing(&self) {
        let persister = self.store.persister();
        let deadline = Instant::now() + LIMIT;
        while !persister.closed() {
            assert!(Instant::now() < deadline, "the close did not begin");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// What every command at its end was told. One that was told "done" had
    /// all its rows on the disk then.
    fn told(&self) -> Vec<Told> {
        let told: Vec<Told> = std::iter::repeat_with(|| self.told.recv_timeout(LIMIT))
            .take_while(Result::is_ok)
            .flatten()
            .collect();
        assert!(told.len() >= ENDED, "{} answers", told.len());
        for one in &told {
            assert_true(one);
        }
        told
    }

    fn end(self) {
        let Self { store, path, .. } = self;
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }
}

fn assert_true((name, answer, disk): &Told) {
    if answer.is_ok() {
        for id in rows_of(name) {
            assert!(disk.contains(&id), "{name} is done and {id} is not stored");
        }
    }
}

/// The disk moves all the time, and slowly. So the close goes on for longer
/// than its limit, and everybody is told "done".
#[test]
fn a_close_far_behind_stores_all_and_answers_all_while_the_disk_moves() {
    let limit = Duration::from_secs(5);
    let behind = behind("behind-moves", limit);
    let _release = Release(Arc::clone(&behind.control));
    let running = runs(&behind.store, &behind.control, "running");
    let closing = behind.close();
    // Nobody else gets in, and the command that runs does.
    let refused = behind.store.persister().persist(note("late"));
    assert_eq!(refused.unwrap_err().message, CLOSED);
    running.goes_on.send(()).unwrap();
    let began = Instant::now();
    // Each commit takes most of a second, whatever else the machine does.
    let closed = loop {
        match closing.recv_timeout(limit / 5) {
            Ok(closed) => break closed,
            Err(_) if began.elapsed() < limit * 2 => behind.control.set(|disk| {
                if disk.passes == 0 {
                    disk.passes = 1;
                }
            }),
            Err(_) => behind.control.set(|disk| disk.hold = false),
        }
        assert!(began.elapsed() < LIMIT, "the close did not end");
    };
    let took = began.elapsed();
    println!(
        "{} commits, closed in {took:?}",
        behind.control.ends().len()
    );
    assert_eq!(closed, Ok(()));
    let ran = running.told.recv_timeout(LIMIT).unwrap();
    assert_eq!(ran.1, Ok(()));
    assert_true(&ran);
    let told = behind.told();
    assert!(told.iter().all(|(_, answer, _)| answer.is_ok()), "{told:?}");
    assert_eq!(behind.store.status().pending, 0);
    assert_eq!(on_disk(&behind.control).len(), BEHIND + (ENDED + 1) * ROWS);
    behind.end();
}

/// The disk takes in some and then nothing. The close ends after its limit,
/// counts exactly what is not there, and nobody was told "done" for that.
#[test]
fn a_close_far_behind_gives_up_only_on_a_disk_that_stops() {
    let limit = Duration::from_secs(5);
    let behind = behind("behind-stops", limit);
    let release = Release(Arc::clone(&behind.control));
    let running = runs(&behind.store, &behind.control, "running");
    // The first commit, and one more.
    behind.control.until_holds(1);
    behind.control.set(|disk| disk.passes = 2);
    behind.control.until_holds(2);
    let began = Instant::now();
    let closing = behind.close();
    running.goes_on.send(()).unwrap();
    let error = closing.recv_timeout(LIMIT).unwrap().unwrap_err();
    let took = began.elapsed();
    println!("gave up in {took:?}: {error}");
    let there = on_disk(&behind.control).len();
    let lost = BEHIND + (ENDED + 1) * ROWS - there;
    assert!(there > 1 && lost > 1, "{there} stored, {lost} lost");
    let count = format!("{lost} accepted write(s) are not on the disk: ");
    assert!(error.contains(&count), "{lost}: {error}");
    assert!(error.contains("nothing reached the disk"), "{error}");
    assert!(took >= limit && took < limit * 3, "{took:?}");
    let ran = running.told.recv_timeout(LIMIT).unwrap();
    assert!(ran.1.is_err(), "{ran:?}");
    let told = behind.told();
    let done = told.iter().filter(|(_, answer, _)| answer.is_ok()).count();
    assert!(done > 0 && done < told.len(), "{done} of {}", told.len());
    drop(release);
    behind.end();
}

/// A command that does not end holds a close for one limit, also when the disk
/// is fine. It is not told "done". What it wrote is there, and the next start
/// names it.
#[test]
fn a_command_that_does_not_end_is_left_behind_and_named_at_the_next_start() {
    let limit = Duration::from_secs(3);
    let behind = behind("behind-runs", limit);
    let _release = Release(Arc::clone(&behind.control));
    let running = runs(&behind.store, &behind.control, "running");
    behind.control.set(|disk| disk.hold = false);
    let began = Instant::now();
    let closed = behind.close().recv_timeout(LIMIT).unwrap();
    assert_eq!(closed, Ok(()));
    assert!(began.elapsed() >= limit, "it did not wait for the command");
    running.goes_on.send(()).unwrap();
    let ran = running.told.recv_timeout(LIMIT).unwrap();
    assert!(matches!(ran.1, Err(NotStored::Unknown(_))), "{ran:?}");
    assert!(ran.2.contains("running-0") && !ran.2.contains("running-1"));
    for (name, answer, _) in behind.told() {
        assert_eq!(answer, Ok(()), "{name}");
    }

    let end = behind.control.records().records().count();
    let (disk, path) = cut(&behind.control, &behind.path, end, "behind-runs-again");
    let store = open_again(&disk, &path, StoreOptions::default());
    let listed = store.persister().interrupted();
    let rows: Vec<_> = listed.iter().map(|command| command.rows.len()).collect();
    assert_eq!(rows, [1], "{listed:?}");
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(path).unwrap();
    behind.end();
}

/// The node's thread breaks while the close waits for it. The close says so,
/// also when it has no limit.
#[test]
fn a_close_whose_thread_breaks_says_so_without_a_limit() {
    let options = StoreOptions {
        flush_limit: None,
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-breaks", options);
    control.set(|disk| disk.hold = true);
    store.persister().persist(note("n1")).unwrap();
    control.until_holds(1);
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    let persister: Arc<dyn Persister> = store.persister();
    while !persister.closed() {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(100));
    control.set(|disk| {
        disk.breaks = true;
        disk.hold = false;
    });
    let error = closing.recv_timeout(LIMIT).unwrap().unwrap_err();
    assert!(error.contains("1 accepted write(s) are not on"), "{error}");
    assert!(error.contains("panicked"), "{error}");
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// A write that comes after a close never had a place, so its answer does not
/// say that it may still be stored.
#[test]
fn a_write_after_a_close_is_answered_as_refused() {
    let (store, _control, path) = open("close-behind-refused", StoreOptions::default());
    let persister = store.persister();
    let ((), stored) = Operation::run(|| persister.persist(note("before")).unwrap());
    stored.wait().unwrap();
    store.close().unwrap();
    let (refused, late) = Operation::run(|| persister.persist(note("late")));
    assert!(refused.is_err());
    assert_eq!(late.wait(), Err(NotStored::Refused(CLOSED.to_owned())));
    drop((persister, store));
    std::fs::remove_dir_all(path).unwrap();
}
