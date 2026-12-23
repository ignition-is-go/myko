//! The redb journal answers every read the same as the memory journal, for
//! every order of delivery a node can produce, before and after a reopen.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects
)]

mod common;

use myko_entry::{ChainId, Entry, EntryId, Sequence};
use myko_journal::{Journal, MemoryJournal, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal};

struct Fixture {
    a: common::Chain,
    a2: Entry,
    a3: Entry,
    /// A second entry at number 2 of chain `a`.
    fork: Entry,
    b: common::Chain,
    b2: Entry,
}

impl Fixture {
    fn new() -> Self {
        let a = common::Chain::new(21);
        let a2 = a.after(&a.founding, 2);
        let a3 = a.after(&a2, 3);
        let fork = a.after(&a.founding, 20);
        let b = common::Chain::new(22);
        let b2 = b.after(&b.founding, 2);
        Self {
            a,
            a2,
            a3,
            fork,
            b,
            b2,
        }
    }

    fn ids(&self) -> Vec<EntryId> {
        [
            &self.a.founding,
            &self.a2,
            &self.a3,
            &self.fork,
            &self.b.founding,
            &self.b2,
        ]
        .iter()
        .map(|entry| entry.header().id())
        .collect()
    }

    const fn chains(&self) -> [ChainId; 2] {
        [
            self.a.founding.header().chain(),
            self.b.founding.header().chain(),
        ]
    }

    /// Every order of delivery the test checks, each a list of commits.
    fn orders(&self) -> Vec<(&'static str, Vec<Vec<Record>>)> {
        let (a, b) = (&self.a, &self.b);
        vec![
            (
                "later entries first, one commit each",
                vec![
                    vec![a.record(&self.a3, Shelf::Accepted)],
                    vec![a.record(&self.a2, Shelf::Accepted)],
                    vec![a.record(&a.founding, Shelf::Accepted)],
                ],
            ),
            (
                "later entries first, one commit",
                vec![vec![
                    a.record(&self.a3, Shelf::Accepted),
                    a.record(&self.fork, Shelf::Quarantined),
                    a.record(&self.a2, Shelf::Accepted),
                    a.record(&a.founding, Shelf::Accepted),
                ]],
            ),
            (
                "a later entry alone, never its first",
                vec![vec![b.record(&self.b2, Shelf::Held)]],
            ),
            (
                "header, then content",
                vec![
                    vec![a.withheld(&self.a2, Shelf::Quarantined)],
                    vec![a.record(&a.founding, Shelf::Accepted)],
                    vec![a.record(&self.a2, Shelf::Held)],
                ],
            ),
            (
                "content, then header",
                vec![
                    vec![
                        a.record(&a.founding, Shelf::Accepted),
                        a.record(&self.a2, Shelf::Accepted),
                    ],
                    vec![a.withheld(&self.a2, Shelf::Held)],
                ],
            ),
            (
                "content and header in one commit",
                vec![vec![
                    a.record(&self.a2, Shelf::Accepted),
                    a.withheld(&self.a2, Shelf::Held),
                ]],
            ),
            (
                "two chains interleaved, fork first",
                vec![
                    vec![b.record(&self.b2, Shelf::Accepted)],
                    vec![
                        a.record(&self.fork, Shelf::Held),
                        a.record(&self.a2, Shelf::Accepted),
                    ],
                    vec![
                        b.record(&b.founding, Shelf::Accepted),
                        a.record(&a.founding, Shelf::Accepted),
                    ],
                    vec![a.withheld(&self.a3, Shelf::Quarantined)],
                ],
            ),
            (
                "a shelf changes and changes back",
                vec![
                    vec![a.record(&a.founding, Shelf::Held)],
                    vec![a.record(&a.founding, Shelf::Accepted)],
                    vec![a.record(&self.fork, Shelf::Quarantined)],
                    vec![a.record(&self.fork, Shelf::Accepted)],
                ],
            ),
        ]
    }
}

fn number(value: u64) -> Sequence {
    Sequence::new(value).unwrap_or_else(|| panic!("number zero"))
}

fn same(order: &str, fixture: &Fixture, memory: &MemoryJournal, disk: &RedbJournal) {
    for id in fixture.ids() {
        assert_eq!(memory.entry(&id), disk.entry(&id), "{order}: entry {id}");
    }
    for chain in fixture.chains() {
        for at in 1..=4 {
            assert_eq!(
                memory.at(&chain, number(at)),
                disk.at(&chain, number(at)),
                "{order}: {chain} at {at}"
            );
        }
        assert_eq!(memory.top(&chain), disk.top(&chain), "{order}: top");
    }
    assert_eq!(memory.chains(), disk.chains(), "{order}: chains");
    assert_eq!(memory.forks(), disk.forks(), "{order}: forks");
    assert_eq!(memory.set_aside(), disk.set_aside(), "{order}: set aside");
}

#[test]
fn every_order_of_delivery_reads_as_the_memory_journal_does() {
    let fixture = Fixture::new();
    let dir = common::scratch();
    for (index, (order, commits)) in fixture.orders().into_iter().enumerate() {
        let path = dir.path().join(format!("order-{index}.redb"));
        let mut memory = MemoryJournal::new();
        let mut disk =
            RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
        for batch in commits {
            memory
                .commit(batch.clone())
                .unwrap_or_else(|error| panic!("{order}: {error}"));
            disk.commit(batch)
                .unwrap_or_else(|error| panic!("{order}: {error}"));
            same(order, &fixture, &memory, &disk);
        }
        drop(disk);
        let disk =
            RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
        same(order, &fixture, &memory, &disk);
    }
}

/// The test above compares two journals. This one pins down what both must
/// hold after content and then a header arrive for one entry.
#[test]
fn a_withheld_header_keeps_the_stored_content() {
    let fixture = Fixture::new();
    let a = &fixture.a;
    let dir = common::scratch();
    let mut disk = RedbJournal::open(dir.path().join("j.redb"), Options::default())
        .unwrap_or_else(|error| panic!("{error}"));
    disk.commit(vec![a.record(&fixture.a2, Shelf::Accepted)])
        .unwrap_or_else(|error| panic!("{error}"));
    disk.commit(vec![a.withheld(&fixture.a2, Shelf::Held)])
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        disk.entry(&fixture.a2.header().id()),
        Ok(Some(a.record(&fixture.a2, Shelf::Held)))
    );
}
