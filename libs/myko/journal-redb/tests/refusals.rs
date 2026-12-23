//! A journal refuses what it cannot trust, with an error and never a panic.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects
)]

mod common;

use std::fs;

use myko_journal::{Journal, Shelf};
use myko_journal_redb::{OpenError, Options, RedbJournal};

fn filled(path: &std::path::Path) {
    let chain = common::Chain::new(3);
    let mut journal =
        RedbJournal::open(path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
    let mut batch = vec![common::record(&chain.founding, Shelf::Accepted)];
    let mut previous = chain.founding.clone();
    for number in 0..200 {
        let next = chain.after(&previous, number);
        batch.push(common::record(&next, Shelf::Accepted));
        previous = next;
    }
    journal
        .commit(batch)
        .unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn a_second_open_of_a_held_journal_is_refused() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let _held =
        RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
    let second = RedbJournal::open(&path, Options::default());
    assert!(matches!(second, Err(OpenError::Locked)), "{second:?}");
}

#[test]
fn a_file_that_is_not_redb_is_refused() {
    let dir = common::scratch();
    let path = dir.path().join("notes.txt");
    fs::write(
        &path,
        b"plain text that a person wrote, and not a journal at all\n".repeat(200),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let opened = RedbJournal::open(&path, Options::default());
    assert!(
        matches!(opened, Err(OpenError::Unreadable(_))),
        "{opened:?}"
    );
}

#[test]
fn a_truncated_journal_is_refused() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    filled(&path);
    let length = fs::metadata(&path)
        .unwrap_or_else(|error| panic!("{error}"))
        .len();
    for cut in [length / 2, 4096, 100, 1] {
        let copy = dir.path().join(format!("cut-{cut}.redb"));
        fs::copy(&path, &copy).unwrap_or_else(|error| panic!("{error}"));
        fs::OpenOptions::new()
            .write(true)
            .open(&copy)
            .and_then(|file| file.set_len(cut))
            .unwrap_or_else(|error| panic!("{error}"));
        let opened = RedbJournal::open(&copy, Options::default());
        assert!(opened.is_err(), "a journal cut to {cut} bytes opened");
    }
}

#[test]
fn a_redb_file_from_elsewhere_is_refused() {
    let dir = common::scratch();
    let path = dir.path().join("other.redb");
    {
        let db = redb::Database::create(&path).unwrap_or_else(|error| panic!("{error}"));
        let txn = db.begin_write().unwrap_or_else(|error| panic!("{error}"));
        txn.open_table(redb::TableDefinition::<&str, u64>::new("counts"))
            .map_err(redb::Error::from)
            .and_then(|mut table| table.insert("a", 1).map(|_| ()).map_err(redb::Error::from))
            .unwrap_or_else(|error| panic!("{error}"));
        txn.commit().unwrap_or_else(|error| panic!("{error}"));
    }
    let opened = RedbJournal::open(&path, Options::default());
    assert!(matches!(opened, Err(OpenError::Foreign)), "{opened:?}");
}

#[test]
fn an_unknown_layout_is_refused() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    drop(RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}")));
    {
        let db = redb::Database::create(&path).unwrap_or_else(|error| panic!("{error}"));
        let txn = db.begin_write().unwrap_or_else(|error| panic!("{error}"));
        txn.open_table(redb::TableDefinition::<&str, &[u8]>::new("meta"))
            .map_err(redb::Error::from)
            .and_then(|mut meta| {
                meta.insert("layout", 2_u32.to_be_bytes().as_slice())
                    .map(|_| ())
                    .map_err(redb::Error::from)
            })
            .unwrap_or_else(|error| panic!("{error}"));
        txn.commit().unwrap_or_else(|error| panic!("{error}"));
    }
    let opened = RedbJournal::open(&path, Options::default());
    assert!(
        matches!(opened, Err(OpenError::UnknownLayout { found: 2 })),
        "{opened:?}"
    );
}

#[test]
fn a_failed_batch_leaves_nothing_behind() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let chain = common::Chain::new(4);
    let other = common::Chain::new(5);
    let second = chain.after(&chain.founding, 1);
    let orphan = other.after(&other.founding, 1);
    let mut journal =
        RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
    let failed = journal.commit(vec![
        common::record(&chain.founding, Shelf::Accepted),
        common::record(&second, Shelf::Held),
        common::record(&orphan, Shelf::Accepted),
    ]);
    assert!(
        failed.is_err(),
        "a record before its chain's first entry was stored"
    );
    assert_eq!(journal.entry(&chain.founding.header().id()), Ok(None));
    assert_eq!(journal.chains(), Ok(Vec::new()));
    assert_eq!(journal.set_aside(), Ok(Vec::new()));
}
