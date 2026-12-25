//! What the journal does with a file damaged after it was written. `open`
//! refuses it. Damage that comes while the journal is open is an error in the
//! first call that reads it, and in every later one until the journal is opened
//! again. A batch that fails on it leaves nothing.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
};

use myko_entry::Entry;
use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{OpenError, Options, RedbJournal};

fn open(path: &Path) -> RedbJournal {
    RedbJournal::open(path, Options::default()).unwrap_or_else(|error| panic!("{error}"))
}

/// A closed journal holding entries on all three shelves, and its bytes.
struct Built {
    chain: common::Chain,
    entries: Vec<(Entry, Shelf)>,
    bytes: Vec<u8>,
}

fn build(path: &Path) -> Built {
    let chain = common::Chain::new(33);
    let mut entries = vec![(chain.founding.clone(), Shelf::Accepted)];
    let mut previous = chain.founding.clone();
    for at in 2..=60_u64 {
        if at % 10 == 0 {
            entries.push((chain.after(&previous, at + (1 << 30)), Shelf::Quarantined));
        }
        let next = chain.after(&previous, at);
        let shelf = if at % 7 == 0 {
            Shelf::Held
        } else {
            Shelf::Accepted
        };
        entries.push((next.clone(), shelf));
        previous = next;
    }
    let mut journal = open(path);
    journal.start().unwrap_or_else(|error| panic!("{error}"));
    for part in entries.chunks(20) {
        let batch: Vec<Record> = part
            .iter()
            .map(|(entry, shelf)| chain.record(entry, *shelf))
            .collect();
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
    }
    drop(journal);
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{error}"));
    Built {
        chain,
        entries,
        bytes,
    }
}

/// Every place the stored bytes of `entry` sit in the file.
fn stored_at(built: &Built, entry: &Entry, shelf: Shelf) -> Vec<usize> {
    let stored = built.chain.record(entry, shelf).durable().stored_bytes();
    let places = common::find_all(&built.bytes, &stored);
    assert!(!places.is_empty(), "the record was not found in the file");
    places
}

/// The file is refused as damaged and is not changed.
fn refused_at_open(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap_or_else(|error| panic!("{error}"));
    let opened = RedbJournal::open(path, Options::default());
    let Err(OpenError::Damaged(_)) = &opened else {
        panic!("a damaged file was not refused as damaged: {opened:?}");
    };
    let text = opened.map_or_else(|error| error.to_string(), |_| String::new());
    assert!(text.contains("damaged and was not changed"), "{text}");
    let after = std::fs::read(path).unwrap_or_else(|error| panic!("{error}"));
    assert!(after == bytes, "the refused file changed");
}

/// A journal whose storage turned into `bytes` after it was opened, with no
/// page cache to hide the change. What a read does then is all that is left
/// once the check at open is past.
fn damaged_while_open(built: &Built, bytes: Vec<u8>) -> RedbJournal {
    damaged_in(&common::Memory::of(built.bytes.clone()), bytes)
}

/// As [`damaged_while_open`], in storage that the caller keeps hold of.
fn damaged_in(memory: &common::Memory, bytes: Vec<u8>) -> RedbJournal {
    let options = Options {
        cache_size: Some(0),
    };
    let journal = RedbJournal::open_backend(memory.clone(), options)
        .unwrap_or_else(|error| panic!("{error}"));
    *memory.bytes() = bytes;
    journal
}

#[test]
fn a_flipped_shelf_byte_is_refused_not_served() {
    let dir = common::scratch();
    let built = build(&dir.path().join("base.redb"));
    let path = dir.path().join("damaged.redb");
    let mut tried = 0;
    for shelf in [Shelf::Accepted, Shelf::Quarantined, Shelf::Held] {
        let (entry, _) = built
            .entries
            .iter()
            .skip(5)
            .find(|(_, stored)| *stored == shelf)
            .unwrap_or_else(|| panic!("no {shelf:?} entry"));
        let id = entry.header().id();
        for mask in [0x01_u8, 0x02] {
            let mut bytes = built.bytes.clone();
            for start in stored_at(&built, entry, shelf) {
                bytes[start - 1] ^= mask;
            }
            refused_at_open(&path, &bytes);
            let journal = damaged_while_open(&built, bytes);
            let read = journal.entry(&id);
            assert!(
                read.is_err(),
                "{shelf:?} with its shelf byte flipped by {mask:#x} was served: {read:?}"
            );
            if let Err(error) = read {
                assert!(
                    error.0.contains("the file is damaged"),
                    "{shelf:?} ^ {mask:#x}: {error}"
                );
            }
            let number = myko_entry::Sequence::new(built.chain.record(entry, shelf).number().get())
                .unwrap_or_else(|| panic!("number zero"));
            assert!(
                journal.at(&id_chain(&built), number).is_err(),
                "{shelf:?} ^ {mask:#x}: at served it"
            );
            if shelf != Shelf::Accepted {
                assert!(
                    journal.set_aside().is_err(),
                    "{shelf:?} ^ {mask:#x}: set_aside served it"
                );
            }
            tried += 1;
        }
    }
    assert_eq!(tried, 6);
}

const fn id_chain(built: &Built) -> myko_entry::ChainId {
    built.chain.founding.header().chain()
}

/// A withheld header for a record damaged on disk fails the whole batch, and
/// nothing of the batch is stored.
#[test]
fn a_batch_that_fails_on_a_damaged_record_leaves_nothing() {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let built = build(&path);
    let (victim, shelf) = &built.entries[30];
    let stored = built.chain.record(victim, *shelf).durable().stored_bytes();
    let mut bytes = built.bytes.clone();
    for start in stored_at(&built, victim, *shelf) {
        bytes[start + stored.len() - 3] ^= 1;
    }
    refused_at_open(&path, &bytes);
    let last = &built.entries[built.entries.len() - 1].0;
    let fresh = built.chain.after(last, 999_999);
    let fresh2 = built.chain.after(&fresh, 999_998);
    let memory = common::Memory::of(built.bytes.clone());
    let mut journal = damaged_in(&memory, bytes);
    let top = journal.top(&id_chain(&built));
    assert!(matches!(top, Ok(Some(_))), "{top:?}");
    let result = journal.commit(vec![
        built.chain.record(&fresh, Shelf::Held),
        built.chain.withheld(victim, Shelf::Held),
        built.chain.record(&fresh2, Shelf::Accepted),
    ]);
    assert!(result.is_err(), "the batch over a damaged record committed");
    assert!(journal.entry(&fresh.header().id()).is_err());
    assert!(journal.top(&id_chain(&built)).is_err());
    drop(journal);

    for start in stored_at(&built, victim, *shelf) {
        memory.bytes()[start + stored.len() - 3] ^= 1;
    }
    let journal = RedbJournal::open_backend(memory, Options::default())
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(journal.entry(&fresh.header().id()), Ok(None));
    assert_eq!(journal.entry(&fresh2.header().id()), Ok(None));
    assert_eq!(journal.top(&id_chain(&built)), top);
    let aside = built.entries.iter();
    assert_eq!(
        journal.set_aside().map(|records| records.len()),
        Ok(aside.filter(|(_, shelf)| *shelf != Shelf::Accepted).count())
    );
}

/// Damage near the metadata that makes redb panic is refused at `open`. If it
/// comes while the journal is open, no panic leaves a call.
#[test]
fn damage_that_makes_redb_panic_comes_back_as_an_error() {
    let dir = common::scratch();
    let built = build(&dir.path().join("base.redb"));
    let path = dir.path().join("damaged.redb");
    let at = common::find_all(&built.bytes, b"format")[0];
    let ids: Vec<_> = built
        .entries
        .iter()
        .map(|(entry, _)| entry.header().id())
        .collect();
    let some_call_fails = |mut journal: RedbJournal| {
        let mut failed = false;
        for id in &ids {
            failed |= journal.entry(id).is_err();
        }
        failed |= journal.set_aside().is_err();
        failed |= journal.forks().is_err();
        failed |= journal.chains().is_err();
        failed |= journal.start().is_err();
        failed
    };
    let (mut refused, mut failed) = (0, 0);
    for delta in 1..=32_usize {
        let mut bytes = built.bytes.clone();
        bytes[at - delta] ^= 1;
        std::fs::write(&path, &bytes).unwrap_or_else(|error| panic!("{error}"));
        match RedbJournal::open(&path, Options::default()) {
            Err(OpenError::Damaged(_)) => refused += 1,
            Err(error) => panic!("byte -{delta}: {error}"),
            Ok(journal) => assert!(
                !some_call_fails(journal),
                "byte -{delta} from the metadata: opened, and then a call failed"
            ),
        }
        let run = catch_unwind(AssertUnwindSafe(|| {
            some_call_fails(damaged_while_open(&built, bytes))
        }));
        failed += u32::from(run.unwrap_or_else(|_| {
            panic!("byte -{delta} from the metadata: a panic left the journal")
        }));
    }
    println!("32 flips near the metadata, {refused} refused at open, {failed} failed once open");
    assert!(refused > 0, "no flip hit a page in use");
}

/// redb commits what it freed when it closes a file, and panics when it meets
/// a damaged page there. A caller that closes the journal to open it again must
/// not go down with it.
#[test]
fn a_journal_whose_file_was_damaged_can_be_dropped() {
    for mask in 1..=u8::MAX {
        let memory = common::Memory::of(Vec::new());
        let options = Options {
            cache_size: Some(0),
        };
        let mut journal = RedbJournal::open_backend(memory.clone(), options)
            .unwrap_or_else(|error| panic!("{error}"));
        journal.start().unwrap_or_else(|error| panic!("{error}"));
        let chain = common::Chain::new(34);
        for entry in [chain.founding.clone(), chain.after(&chain.founding, 2)] {
            journal
                .commit(vec![chain.record(&entry, Shelf::Accepted)])
                .unwrap_or_else(|error| panic!("{error}"));
        }
        // The head of the file stays, and what the pages hold does not.
        for byte in &mut memory.bytes()[4096..] {
            *byte ^= mask;
        }
        let dropped = catch_unwind(AssertUnwindSafe(|| drop(journal)));
        assert!(dropped.is_ok(), "the drop panicked at mask {mask}");
    }
}
