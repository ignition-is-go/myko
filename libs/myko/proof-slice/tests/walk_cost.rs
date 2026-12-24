//! What a walk costs at two sizes of the same root. It is counted in
//! messages, in deliveries and in journal reads, never in time. Work grows
//! with what is missing and not with what is held.

#![allow(clippy::panic_in_result_fn)]

use std::{cell::Cell, rc::Rc};

use myko_entry::{
    Ask, ChainId, Delivery, EntityRef, EntryId, Keypair, Part, Sequence, Starts, Subject, WallTime,
    Wanted,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Noted, Record, Shelf};
use myko_node::{Clock, Draft, Entropy, Env, Identity, Node};
use myko_proof_slice::{Outcome, Who, World, note, relaxed};

/// How many entries the root holds that no walk here is about.
const HELD: [usize; 2] = [100, 1_000];

const ROOM: usize = 16_384;

/// What a journal was asked, counted.
#[derive(Debug, Clone, Default)]
struct Count {
    reads: Rc<Cell<usize>>,
    written: Rc<Cell<usize>>,
    noted: Rc<Cell<usize>>,
    /// Whether dropping content fails, as when the machine stops before it.
    stops: Rc<Cell<bool>>,
}

fn add(cell: &Cell<usize>, more: usize) {
    cell.set(cell.get().saturating_add(more));
}

struct Counting {
    inner: MemoryJournal,
    count: Count,
}

impl Journal for Counting {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        add(&self.count.written, batch.len());
        self.inner.commit(batch)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        add(&self.count.reads, 1);
        self.inner.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        add(&self.count.reads, 1);
        self.inner.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        add(&self.count.reads, 1);
        self.inner.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.inner.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.inner.forks()
    }

    fn shed(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        if self.count.stops.get() {
            return Err(JournalError("the machine stopped".to_owned()));
        }
        add(&self.count.written, batch.len());
        self.inner.shed(batch)
    }

    fn note(&mut self, notes: Vec<Note>) -> Result<(), JournalError> {
        let size = notes
            .iter()
            .map(|(key, value)| key.len().saturating_add(value.as_ref().map_or(0, Vec::len)))
            .sum();
        add(&self.count.noted, size);
        self.inner.note(notes)
    }

    fn notes(&self) -> Result<Vec<Noted>, JournalError> {
        self.inner.notes()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.inner.set_aside()
    }
}

struct Still;

impl Clock for Still {
    fn now(&self) -> WallTime {
        WallTime(1)
    }
}

impl Entropy for Still {
    fn fill(&mut self, bytes: &mut [u8]) {
        bytes.fill(5);
    }
}

type CountingNode = Node<Counting, Keypair>;

fn open(w: &World, who: Who, disk: MemoryJournal) -> Outcome<(CountingNode, Count)> {
    let count = Count::default();
    let node = Node::open(
        Identity::first(w.mesh.key(who)?),
        Counting {
            inner: disk,
            count: count.clone(),
        },
        w.mesh.build(who)?,
        Env {
            clock: Box::new(Still),
            entropy: Box::new(Still),
        },
    )?;
    count.reads.set(0);
    Ok((node, count))
}

/// What one walk cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cost {
    asks: usize,
    asked_bytes: usize,
    given: usize,
    source_reads: usize,
    asker_reads: usize,
    written: usize,
    noted: usize,
}

struct Two {
    w: World,
    who: Who,
    source: (CountingNode, Count),
    asker: (CountingNode, Count),
}

impl Two {
    /// A root where one node wrote `held` entries on notes under `rest`, and
    /// a second that wants `parts`, and that holds what `parts` cover.
    fn with(held: usize, parts: &[Part]) -> Outcome<Self> {
        let (mut w, [source, asker]) = World::pair()?;
        for id in ["one", "other"] {
            w.mesh.write(source, w.project, id, "title", b"start")?;
        }
        for number in 0..held {
            let id = format!("rest/{}", number % 10);
            let value = number.to_be_bytes();
            w.mesh.write(source, w.project, &id, "title", &value)?;
        }
        let mut two = Self {
            source: open(&w, source, w.mesh.snapshot(source)?)?,
            asker: open(&w, asker, w.mesh.snapshot(asker)?)?,
            who: asker,
            w,
        };
        two.asker.0.want(two.w.project, parts.to_vec())?;
        two.walk()?;
        assert!(parts.iter().all(|part| two.gaps(part) == 0));
        Ok(two)
    }

    fn gaps(&self, part: &Part) -> usize {
        self.asker.0.gaps(&self.w.project, part).len()
    }

    fn write(&mut self, draft: Draft) -> Outcome {
        self.source.0.write_seen(self.w.project, draft)?;
        Ok(())
    }

    fn walk(&mut self) -> Outcome<Cost> {
        let (source, by_source) = &mut self.source;
        let (asker, by_asker) = &mut self.asker;
        for count in [&*by_source, &*by_asker] {
            count.reads.set(0);
            count.written.set(0);
            count.noted.set(0);
        }
        let mut walk = asker.walk(self.w.project, source.key());
        let (mut asks, mut asked_bytes, mut given) = (0_usize, 0_usize, 0_usize);
        while let Some(ask) = asker.ask(&mut walk, ROOM) {
            asks = asks.saturating_add(1);
            asked_bytes = asked_bytes.saturating_add(ask.len());
            let reply = source.serve(&asker.key(), &ask, ROOM)?;
            given = given.saturating_add(asker.take_reply(&mut walk, &reply)?.len());
        }
        Ok(Cost {
            asks,
            asked_bytes,
            given,
            source_reads: by_source.reads.get(),
            asker_reads: by_asker.reads.get(),
            written: by_asker.written.get(),
            noted: by_asker.noted.get(),
        })
    }
}

fn one(id: &str) -> Part {
    Part::subject(&note(), &Subject::Entity(id.into()))
}

fn under(id: &str) -> Part {
    Part::Under(EntityRef {
        ty: note().plain(),
        id: id.into(),
    })
}

/// Runs `run` at both sizes. The costs are the same, whatever is held.
fn alike(what: &str, run: impl Fn(usize) -> Outcome<Cost>) -> Outcome<Cost> {
    let [small, large] = HELD;
    let (small, large) = (run(small)?, run(large)?);
    println!("{what}: {small:?}");
    assert_eq!(small, large, "{what}");
    Ok(small)
}

#[test]
fn a_walk_with_nothing_missing_is_one_ask_whatever_is_held() -> Outcome {
    for part in [Part::All, one("one"), under("one")] {
        let cost = alike("nothing missing", |held| {
            Two::with(held, std::slice::from_ref(&part))?.walk()
        })?;
        assert_eq!((cost.asks, cost.given), (1, 0));
        assert_eq!((cost.source_reads, cost.asker_reads), (0, 0));
        assert_eq!((cost.written, cost.noted), (0, 0));
    }
    Ok(())
}

#[test]
fn a_walk_costs_what_is_missing_whatever_is_held() -> Outcome {
    for part in [Part::All, one("one"), under("one")] {
        let mut costs = Vec::new();
        for missing in [5_u8, 10] {
            costs.push(alike("missing", |held| {
                let mut two = Two::with(held, std::slice::from_ref(&part))?;
                for number in 0..missing {
                    two.write(relaxed("one", "title", &[number])?)?;
                }
                let cost = two.walk()?;
                assert_eq!(two.gaps(&part), 0);
                assert_eq!(cost.given, usize::from(missing));
                Ok(cost)
            })?);
        }
        let [five, ten] = costs.as_slice() else {
            return Err("two costs".into());
        };
        assert!(ten.source_reads <= five.source_reads.saturating_mul(2));
        assert!(ten.asker_reads <= five.asker_reads.saturating_mul(2));
        assert_eq!(five.asks, ten.asks);
    }
    Ok(())
}

#[test]
fn a_wider_scope_costs_what_it_adds() -> Outcome {
    let cost = alike("widen", |held| {
        let mut two = Two::with(held, &[one("one")])?;
        two.asker
            .0
            .want(two.w.project, [one("one"), one("other")])?;
        let cost = two.walk()?;
        assert_eq!(two.gaps(&one("other")), 0);
        Ok(cost)
    })?;
    assert_eq!(cost.given, 1);
    Ok(())
}

#[test]
fn an_entity_that_moves_costs_its_own_history() -> Outcome {
    let cost = alike("move", |held| {
        let mut two = Two::with(held, &[under("one")])?;
        two.write(relaxed("other", "in", b"one")?)?;
        two.walk()
    })?;
    assert!(cost.given <= 3, "{cost:?}");
    let cost = alike("move away", |held| {
        let mut two = Two::with(held, &[under("one")])?;
        two.write(relaxed("other", "in", b"one")?)?;
        two.walk()?;
        two.write(relaxed("other", "in", b"rest/1")?)?;
        two.walk()
    })?;
    assert!(cost.given <= 2, "{cost:?}");
    Ok(())
}

/// An asker that says it has nothing, or that names a number no chain has,
/// is given one reply of the room there is. It costs the source a read for
/// each entry of it.
#[test]
fn an_ask_costs_a_source_one_reply_whatever_it_claims() -> Outcome {
    for claimed in [None, Some(Sequence::LAST)] {
        let mut reads = Vec::new();
        for held in HELD {
            let mut two = Two::with(held, &[Part::All])?;
            let (source, count) = &mut two.source;
            let chain = ChainId::of(&source.key(), &two.w.project);
            let ask = Ask::Entries {
                root: two.w.project,
                bare: false,
                tips: Vec::new(),
                parts: [Part::All, Part::Evidence, under("rest"), one("one")]
                    .into_iter()
                    .map(|part| Wanted {
                        part,
                        members: None,
                        joining: false,
                        rest: claimed.is_some(),
                        upto: vec![(chain, claimed)],
                    })
                    .collect(),
            };
            count.reads.set(0);
            source.serve(&two.asker.0.key(), &ask.encode(), ROOM)?;
            reads.push(count.reads.get());
        }
        let [small, large] = reads.as_slice() else {
            return Err("two counts".into());
        };
        assert_eq!(small, large);
        assert!(*small < 40, "{small} reads for one ask");
    }
    Ok(())
}

/// A machine stops after it noted that a part is no longer wanted and before
/// the content was dropped. It finishes when it starts again.
#[test]
fn a_narrowing_that_a_stop_cut_short_is_finished_at_the_next_start() -> Outcome {
    let [held, _] = HELD;
    let Two { w, who, asker, .. } = Two::with(held, &[Part::All])?;
    let (mut node, count) = asker;
    let whole = |node: &CountingNode| {
        node.journal()
            .inner
            .records()
            .filter(|record| record.shelf == Shelf::Accepted)
            .filter(|record| matches!(record.delivery(), Delivery::Full(_)))
            .count()
    };
    assert!(whole(&node) > held);
    count.stops.set(true);
    assert!(node.want(w.project, [one("one")]).is_err());
    let disk = node.close().inner;
    let (node, _) = open(&w, who, disk)?;
    assert!(whole(&node) < 10, "{} entries are whole", whole(&node));
    assert_eq!(node.gaps(&w.project, &one("one")), []);
    assert_ne!(node.gaps(&w.project, &one("other")), []);
    Ok(())
}
