//! A journal refuses what it cannot trust, with an error and never a panic,
//! and leaves every file it refuses exactly as it was.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{fs, path::Path};

use myko_entry::Entry;
use myko_journal::{Journal, Shelf};
use myko_journal_redb::{LAYOUT, OpenError, Options, RedbJournal};

/// A layout that this build does not know.
const LATER: u32 = LAYOUT + 1;

fn open(path: &Path) -> Result<RedbJournal, OpenError> {
    RedbJournal::open(path, Options::default())
}

fn filled(path: &Path) -> (common::Chain, Vec<Entry>) {
    let chain = common::Chain::new(3);
    let mut journal = open(path).unwrap_or_else(|error| panic!("{error}"));
    let mut entries = vec![chain.founding.clone()];
    for number in 0..200 {
        let next = chain.after(&entries[entries.len() - 1], number);
        entries.push(next);
    }
    journal
        .commit(
            entries
                .iter()
                .map(|entry| chain.record(entry, Shelf::Accepted))
                .collect(),
        )
        .unwrap_or_else(|error| panic!("{error}"));
    (chain, entries)
}

/// Opens `path`, expects a refusal that `refused` accepts, and checks that
/// the file is byte for byte what it was.
fn refused_unchanged(path: &Path, refused: impl Fn(&OpenError) -> bool) {
    let before = fs::read(path).unwrap_or_else(|error| panic!("{error}"));
    match open(path) {
        Ok(_) => panic!("{} opened", path.display()),
        Err(error) => assert!(refused(&error), "{}: {error:?}", path.display()),
    }
    let after = fs::read(path).unwrap_or_else(|error| panic!("{error}"));
    assert!(
        before == after,
        "{} changed when it was refused",
        path.display()
    );
}

#[test]
fn a_second_open_of_a_held_journal_is_refused() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let _held = open(&path).unwrap_or_else(|error| panic!("{error}"));
    let second = open(&path);
    assert!(matches!(second, Err(OpenError::Locked)), "{second:?}");
}

#[test]
fn a_text_file_is_refused_unchanged() {
    let dir = common::scratch();
    let path = dir.path().join("notes.txt");
    fs::write(
        &path,
        b"plain text that a person wrote, and not a journal at all\n".repeat(200),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    refused_unchanged(&path, |error| matches!(error, OpenError::NotRedb(_)));
}

#[test]
fn an_empty_file_is_refused_unchanged() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    fs::write(&path, b"").unwrap_or_else(|error| panic!("{error}"));
    refused_unchanged(&path, |error| matches!(error, OpenError::Empty));
}

#[test]
fn a_truncated_journal_is_refused_unchanged() {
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
        refused_unchanged(&copy, |_| true);
    }
}

#[test]
fn a_redb_file_from_elsewhere_is_refused_unchanged() {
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
    refused_unchanged(&path, |error| matches!(error, OpenError::Foreign));
}

#[test]
fn an_unknown_layout_is_refused_unchanged() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    drop(open(&path).unwrap_or_else(|error| panic!("{error}")));
    {
        let db = redb::Database::create(&path).unwrap_or_else(|error| panic!("{error}"));
        let txn = db.begin_write().unwrap_or_else(|error| panic!("{error}"));
        txn.open_table(redb::TableDefinition::<&str, &[u8]>::new("meta"))
            .map_err(redb::Error::from)
            .and_then(|mut meta| {
                meta.insert("layout", LATER.to_be_bytes().as_slice())
                    .map(|_| ())
                    .map_err(redb::Error::from)
            })
            .unwrap_or_else(|error| panic!("{error}"));
        txn.commit().unwrap_or_else(|error| panic!("{error}"));
    }
    refused_unchanged(&path, |error| {
        matches!(error, OpenError::UnknownLayout { found: LATER })
    });
}

/// Trial builds of browser sign-in gave their files the numbers 8, 9 and 10.
/// Layout 8 is this build's own number, so the number alone does not tell.
#[test]
fn a_file_of_a_trial_build_is_refused_as_one_and_unchanged() {
    for trial in 8_u32..=10 {
        let dir = common::scratch();
        let path = dir.path().join("journal.redb");
        drop(open(&path).unwrap_or_else(|error| panic!("{error}")));
        {
            let db = redb::Database::create(&path).unwrap_or_else(|error| panic!("{error}"));
            let txn = db.begin_write().unwrap_or_else(|error| panic!("{error}"));
            txn.open_table(redb::TableDefinition::<&str, &[u8]>::new("meta"))
                .map_err(redb::Error::from)
                .and_then(|mut meta| {
                    meta.remove("mark").map_err(redb::Error::from)?;
                    meta.insert("layout", trial.to_be_bytes().as_slice())
                        .map(|_| ())
                        .map_err(redb::Error::from)
                })
                .unwrap_or_else(|error| panic!("{error}"));
            txn.commit().unwrap_or_else(|error| panic!("{error}"));
        }
        refused_unchanged(&path, |error| {
            matches!(error, OpenError::TrialLayout { found } if *found == trial)
                && error
                    .to_string()
                    .contains("a trial build of browser sign-in")
        });
    }
}

#[test]
fn a_creation_left_behind_is_removed_at_the_next_open() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let left = dir.path().join(".journal.redb.creating");
    fs::write(&left, b"half made").unwrap_or_else(|error| panic!("{error}"));
    let mut journal = open(&path).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(journal.start().map(|starts| starts.0), Ok(1));
    assert!(!left.exists(), "the leftover temporary file is still there");
    assert!(path.exists(), "the journal is not at its path");
}

/// A byte that changes under a stored record makes `open` refuse the file. If
/// it changes while the journal is open, the first read of it fails, and so
/// does every later one, because redb takes no call after an error of the disk.
#[test]
fn a_record_damaged_on_disk_is_refused_and_so_is_all_after_it() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let (chain, entries) = filled(&path);
    let id = chain.founding.header().chain();
    // One flip inside the content, one inside the header.
    let damaged = [(50_usize, true), (120, false)];
    let mut bytes = fs::read(&path).unwrap_or_else(|error| panic!("{error}"));
    for &(at, in_content) in &damaged {
        let stored = chain
            .record(&entries[at], Shelf::Accepted)
            .durable()
            .stored_bytes();
        let start = common::find_all(&bytes, &stored)
            .pop()
            .unwrap_or_else(|| panic!("entry {at} is not stored in one piece"));
        let offset = if in_content {
            start + stored.len() - 3
        } else {
            start + stored.len() / 3
        };
        bytes[offset] ^= 0x01;
    }
    let whole = fs::read(&path).unwrap_or_else(|error| panic!("{error}"));
    fs::write(&path, &bytes).unwrap_or_else(|error| panic!("{error}"));
    refused_unchanged(&path, |error| matches!(error, OpenError::Damaged(_)));

    let memory = common::Memory::of(whole);
    let no_cache = Options {
        cache_size: Some(0),
    };
    let journal = RedbJournal::open_backend(memory.clone(), no_cache)
        .unwrap_or_else(|error| panic!("{error}"));
    *memory.bytes() = bytes;
    let mut refused = false;
    for (at, entry) in entries.iter().enumerate() {
        let number = myko_entry::Sequence::new(u64::try_from(at + 1).unwrap_or(0))
            .unwrap_or_else(|| panic!("number zero"));
        let by_id = journal.entry(&entry.header().id());
        let by_place = journal.at(&id, number);
        assert!(
            by_id.is_err() || !damaged.iter().any(|&(bad, _)| bad == at),
            "damaged entry {at} was served"
        );
        match by_id {
            // Other entries are in the page of a damaged one.
            Err(error) => {
                if !refused {
                    assert!(error.0.contains("the file is damaged"), "{error}");
                }
                refused = true;
                assert!(by_place.is_err(), "entry {at} was served by place");
            }
            Ok(found) => {
                assert!(!refused, "entry {at} was served after an error");
                assert_eq!(found, Some(chain.record(entry, Shelf::Accepted)));
            }
        }
    }
    assert!(refused);
    assert!(journal.chains().is_err());
    assert!(journal.set_aside().is_err());
}
