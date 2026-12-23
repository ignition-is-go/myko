//! Rows the server cannot load: they do not stop it, they are logged and
//! counted, and they stay in the journal.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
};

use common::note::{StoreNote, StoreNoteId};
use myko::item::item_origin;
use myko_entry::{Content, Delivery, Edit, EntryId, Opened, Sequence, TypeName};
use myko_journal::Journal as _;
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::{NodeStore, Status};
use myko_server::MykoServer;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Starts a server on `folder`, and returns it with the lines the load
/// logged at WARN and above.
fn start(folder: &Path) -> (Arc<NodeStore>, MykoServer, Vec<String>) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    let log = Log::default();
    let lines = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_writer(move || log.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || server.load_store().unwrap());
    assert!(server.is_ready(), "the server did not start");
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    (store, server, text.lines().map(str::to_owned).collect())
}

fn stop(store: Arc<NodeStore>, server: MykoServer) {
    drop(server);
    store.close().unwrap();
    assert!(Arc::into_inner(store).is_some());
}

fn note(id: &str) -> StoreNote {
    StoreNote {
        id: id.into(),
        title: "title".into(),
        body: "body".into(),
        rank: 1,
    }
}

fn read(server: &MykoServer, id: &str) -> Option<StoreNote> {
    server
        .ctx()
        .entity_snapshot::<StoreNote>(&StoreNoteId::from(Arc::<str>::from(id)))
        .map(|row| (*row).clone())
}

type Counts = Vec<(String, u64)>;

/// The rows of unregistered types, then those that did not decode.
fn counts(status: &Status) -> (Counts, Counts) {
    let list = |map: &std::collections::BTreeMap<String, u64>| {
        map.iter().map(|(ty, rows)| (ty.clone(), *rows)).collect()
    };
    (list(&status.unregistered), list(&status.undecodable))
}

/// The entries of the chain, with the edit each makes.
fn entries(folder: &Path) -> Vec<(EntryId, Option<Edit>)> {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let chain = *journal.chains().unwrap().first().unwrap();
    let top = journal.top(&chain).unwrap().unwrap();
    let mut found = Vec::new();
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at.filter(|number| *number <= top) {
        let records = journal.at(&chain, number).unwrap();
        let record = records.first().unwrap();
        let Delivery::Full(entry) = record.delivery() else {
            panic!("an entry without its content");
        };
        let edit = match entry.open().unwrap() {
            Opened::Content(Content::Change(change)) => Some(change.edit),
            _ => None,
        };
        found.push((record.header().id(), edit));
        at = number.next();
    }
    found
}

#[test]
fn rows_that_cannot_be_loaded_are_logged_counted_and_kept() {
    let folder = common::folder("not-loaded");
    let (store, server, lines) = start(&folder);
    assert_eq!(lines, Vec::<String>::new());
    server.ctx().set(&note("good")).unwrap();
    stop(store, server);

    let here = item_origin("StoreNote").unwrap();
    let known = TypeName::new(here.package, "StoreNote", here.major);
    let retired = TypeName::new("retired-package", "RetiredThing", 3);
    for row in 0..12 {
        common::write_row(&folder, &retired, &format!("r{row}"), &[("id", "\"r\"")]);
    }
    for row in 0..7 {
        // `title` is a number, and an older shape had `color`.
        let id = format!("bad{row}");
        let quoted = format!("\"{id}\"");
        let fields = [
            ("id", quoted.as_str()),
            ("title", "5"),
            ("color", "\"red\""),
        ];
        common::write_row(&folder, &known, &id, &fields);
    }
    let before = entries(&folder);

    let (store, server, lines) = start(&folder);
    let [warn, error] = lines.as_slice() else {
        panic!("one line for each type: {lines:#?}");
    };
    assert!(warn.contains("WARN"), "{warn}");
    assert!(warn.contains("retired-package/RetiredThing@3"), "{warn}");
    assert!(warn.contains("rows=12"), "{warn}");
    assert!(error.contains("ERROR"), "{error}");
    assert!(error.contains(&known.to_string()), "{error}");
    assert!(error.contains("rows=7"), "{error}");
    assert_eq!(error.matches("\"bad").count(), 5, "{error}");
    assert!(error.contains("expected a string"), "{error}");
    let expected = (
        vec![(retired.to_string(), 12)],
        vec![(known.to_string(), 7)],
    );
    assert_eq!(counts(&store.status().unwrap()), expected);
    assert_eq!(read(&server, "good"), Some(note("good")));
    assert_eq!(read(&server, "bad0"), None);
    stop(store, server);
    let after: Vec<_> = entries(&folder);
    assert_eq!(after, before, "a load changed the journal");

    // A write to the id of a row that did not decode.
    let (store, server, _) = start(&folder);
    server.ctx().set(&note("bad0")).unwrap();
    stop(store, server);
    let after = entries(&folder);
    let (added, kept) = after.split_last().unwrap();
    assert_eq!(kept, before, "an old entry was lost");
    let (_, Some(Edit::Fields(edits))) = added else {
        panic!("the write is a field edit");
    };
    let old = before
        .get(before.len() - 7)
        .map(|(entry, _)| *entry)
        .unwrap();
    let edits: Vec<_> = edits
        .edits()
        .iter()
        .map(|edit| {
            let value = edit.value.as_ref().map(|value| value.as_bytes().to_vec());
            (edit.field.to_string(), value, edit.seen.entries().to_vec())
        })
        .collect();
    assert_eq!(
        edits,
        [
            ("body".to_owned(), Some(b"\"body\"".to_vec()), vec![]),
            ("color".to_owned(), None, vec![old]),
            ("rank".to_owned(), Some(b"1".to_vec()), vec![]),
            ("title".to_owned(), Some(b"\"title\"".to_vec()), vec![old]),
        ]
    );

    let (store, server, _) = start(&folder);
    assert_eq!(read(&server, "bad0"), Some(note("bad0")));
    assert_eq!(counts(&store.status().unwrap()).1, [(known.to_string(), 6)]);
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_field_that_is_not_json_does_not_stop_the_start() {
    let folder = common::folder("not-json");
    let (store, server, _) = start(&folder);
    stop(store, server);
    let here = item_origin("StoreNote").unwrap();
    let known = TypeName::new(here.package, "StoreNote", here.major);
    common::write_row(&folder, &known, "torn", &[("title", "\"tor")]);
    let (store, server, lines) = start(&folder);
    assert!(
        lines
            .iter()
            .any(|line| line.contains("field title is not JSON")),
        "{lines:#?}"
    );
    assert_eq!(counts(&store.status().unwrap()).1, [(known.to_string(), 1)]);
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}
