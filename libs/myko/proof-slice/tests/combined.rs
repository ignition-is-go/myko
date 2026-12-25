//! Random histories of statements and levels together.
//!
//! Three designated nodes, a node that holds statements and a person's node
//! grant, remove, write, migrate, raise, sign receipts, restart, go back to
//! an older disk and hand each other what they hold. Three receivers take the
//! whole of it in orders of their own, some entries as a header first, with
//! restarts and a clock that moves both ways. A fourth joins when that is
//! over and takes everything from the first.
//!
//! The reference is made of the two units' own. After every delivery
//! [`Mesh::audit`] compares a node with the standing function applied to its
//! disk, and its levels are compared with `reference::level`, which reads
//! that function. At the end each node is compared with both, applied to the
//! whole set, and all four show the same. No pair is left out.
//!
//! `COMBINED_HISTORIES` sets how many histories run, `COMBINED_FROM` the
//! number of the first and `COMBINED_THREADS` on how many threads.

#![allow(clippy::panic_in_result_fn)]

use std::{collections::BTreeMap, sync::Arc};

use myko_entry::{
    Access, ActsFor, Authority, Delivery, Edit, Entry, EntryId, FieldEdit, FieldEdits, Grant,
    Holder, Payload, PrincipalId, Removal, Removed, Root, Scope, Seen, Statement, Subject,
    TypeName, WallTime,
};
use myko_journal::{Record, Shelf};
use myko_node::{Build, Draft, LevelReading, Verdict, standing};
use myko_proof_slice::{EVERY_ROLE, Outcome, Shown, Who, World, note, reference};

const DEFAULT_HISTORIES: u64 = 60;
const LAMPS: &str = "proof-slice-lamps";
const FIELDS: [&str; 2] = ["title", "body"];
const IDS: [&str; 2] = ["one", "two"];
const TYPES: [&str; 2] = ["Note", "Task"];
const CLOCKS: [u64; 5] = [10, 50, 90, 130, 1_000];
const ENDS: [Option<u64>; 4] = [None, None, Some(60), Some(120)];

/// The cast. The first three are designated with every role.
const VOTERS: [usize; 3] = [0, 1, 2];
const HOLDER: usize = 3;
const PERSON: usize = 4;

/// Random numbers that repeat for a seed.
struct Dice(u64);

impl Dice {
    const fn roll(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.roll().checked_rem(bound).unwrap_or(0)).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> Outcome<T> {
        Ok(from
            .get(self.below(from.len()))
            .ok_or("nothing to pick from")?
            .clone())
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last.saturating_add(1)));
        }
    }
}

/// What the histories did, so that a run shows it reached every kind of step.
#[derive(Debug, Default)]
struct Tally {
    histories: u64,
    written: u64,
    under_a_statement: u64,
    stated: u64,
    removed: u64,
    migrated: u64,
    raised: u64,
    raised_with_forks: u64,
    forked: u64,
    restarts: u64,
    deliveries: u64,
    /// Entries that ended accepted, held and quarantined.
    accepted: u64,
    held: u64,
    quarantined: u64,
}

impl Tally {
    const fn fields(&mut self) -> [&mut u64; 14] {
        [
            &mut self.histories,
            &mut self.written,
            &mut self.under_a_statement,
            &mut self.stated,
            &mut self.removed,
            &mut self.migrated,
            &mut self.raised,
            &mut self.raised_with_forks,
            &mut self.forked,
            &mut self.restarts,
            &mut self.deliveries,
            &mut self.accepted,
            &mut self.held,
            &mut self.quarantined,
        ]
    }

    fn add(&mut self, mut other: Self) {
        for (total, more) in self.fields().into_iter().zip(other.fields()) {
            *total = total.saturating_add(*more);
        }
    }
}

const fn bump(count: &mut u64) {
    *count = count.saturating_add(1);
}

fn notes() -> Arc<str> {
    note().package
}

fn reader() -> Build {
    Build::storing()
        .reading(&notes(), 3)
        .reading(LAMPS, 3)
        .upgrading(
            &notes(),
            1,
            Arc::new(|_, _, value| Some(value.to_ascii_uppercase())),
        )
        .upgrading(
            &notes(),
            2,
            Arc::new(|_, _, value| Some([value, b"!".as_slice()].concat())),
        )
}

struct History {
    w: World,
    cast: Vec<Who>,
    person: PrincipalId,
    /// Every entry any of the cast ever held, with its content.
    made: BTreeMap<EntryId, Record>,
    statements: Vec<EntryId>,
    written: u64,
}

impl History {
    fn new() -> Outcome<Self> {
        let (mut w, listed) = World::trio()?;
        let mut cast = listed.to_vec();
        for who in listed {
            w.mesh.install(who, reader())?;
        }
        for name in ["holder", "person"] {
            let who = w.mesh.start_built(name, reader())?;
            w.join(who)?;
            cast.push(who);
        }
        let device = *cast.get(PERSON).ok_or("the person")?;
        let (person, founding) = w.mesh.found_principal(device, &[(device, EVERY_ROLE)])?;
        for who in cast.iter().take(PERSON) {
            assert_eq!(w.mesh.deliver(*who, &founding)?, Verdict::Accepted);
        }
        let mut history = Self {
            w,
            cast,
            person,
            made: BTreeMap::new(),
            statements: Vec::new(),
            written: 0,
        };
        for who in history.cast.clone() {
            history.gather(who)?;
        }
        Ok(history)
    }

    fn who(&self, at: usize) -> Outcome<Who> {
        Ok(*self.cast.get(at).ok_or("no such member of the cast")?)
    }

    /// Takes in what one node holds.
    fn gather(&mut self, who: Who) -> Outcome {
        for record in self.w.mesh.node(who)?.journal().records() {
            if matches!(record.delivery(), Delivery::Full(_)) {
                self.made
                    .entry(record.header().id())
                    .or_insert_with(|| record.clone());
            }
        }
        Ok(())
    }

    fn write(&mut self, dice: &mut Dice, by: usize, tally: &mut Tally) -> Outcome {
        self.written = self.written.wrapping_add(1);
        let root = self.w.project;
        let who = self.who(by)?;
        let LevelReading::At(major) = self.w.mesh.node(who)?.level(&root, &notes()) else {
            return Ok(());
        };
        let text = match major {
            1 => format!("v{}", self.written),
            2 => format!("V{}", self.written),
            _ => format!("V{}!", self.written),
        };
        let field = dice.pick(&FIELDS)?;
        // Some name what they replace, and it need not be what is current.
        let seen = if dice.chance(60) {
            let all: Vec<EntryId> = self.made.keys().copied().collect();
            let any = dice.pick(&all)?;
            let subject = Subject::Entity("one".into());
            let node = self.w.mesh.node(who)?;
            Seen::new(match node.shown(root, &note(), &subject, field).value {
                Shown::Collision(alternates) => {
                    alternates.into_iter().map(|one| one.entry).collect()
                }
                _ => vec![any],
            })
        } else {
            Seen::default()
        };
        let edits = FieldEdits::new(vec![FieldEdit {
            field: field.into(),
            value: dice.chance(85).then(|| Payload::new(text.into_bytes())),
            seen,
        }])
        .ok_or("one field")?;
        let draft = Draft {
            ty: TypeName::new(&notes(), dice.pick(&TYPES)?, major),
            subject: Subject::Entity(dice.pick(&IDS)?.into()),
            edit: Edit::Fields(edits),
            authority: Authority::Relaxed,
        };
        let person = self.person;
        let under = dice.pick(&self.statements).ok();
        let node = self.w.mesh.node_mut(who)?;
        let wrote = match (by, under) {
            (PERSON, _) => node.write_for(root, person, draft),
            (HOLDER, Some(statement)) => node.write_under(root, statement, draft),
            (HOLDER, None) => return Ok(()),
            _ if dice.chance(50) => node.write_seen(root, draft),
            _ => node.write(root, draft),
        };
        if wrote.is_ok() {
            bump(&mut tally.written);
            if by >= HOLDER {
                bump(&mut tally.under_a_statement);
            }
        }
        Ok(())
    }

    fn state(&mut self, dice: &mut Dice, by: usize, tally: &mut Tally) -> Outcome {
        let node = self.w.mesh.node(self.who(HOLDER)?)?.id();
        let not_after = dice.pick(&ENDS)?.map(WallTime);
        // The major a grant names its type at is any, and plays no part.
        let ty = TypeName::new(&notes(), dice.pick(&TYPES)?, dice.pick(&[1, 2, 3])?);
        let scope = match dice.below(4) {
            0 => Scope::Root,
            1 => Scope::Subject {
                ty,
                subject: Subject::Entity("one".into()),
            },
            _ => Scope::Type(ty),
        };
        let statement = if dice.chance(25) {
            Statement::ActsFor(ActsFor {
                node,
                principal: self.w.owner,
                not_before: None,
                not_after,
            })
        } else {
            Statement::Grant(Grant {
                holder: if dice.chance(50) {
                    Holder::Node(node)
                } else {
                    Holder::Principal(self.person)
                },
                access: Access::Write,
                scope,
                not_before: None,
                not_after,
            })
        };
        let (who, root) = (self.who(by)?, self.w.project);
        if let Ok(entry) = self.w.mesh.node_mut(who)?.state(root, statement) {
            bump(&mut tally.stated);
            self.statements.push(entry.header().id());
            // It is of use only where its holder has it.
            for holder in [HOLDER, PERSON] {
                if dice.chance(70) {
                    self.hand(by, holder)?;
                }
            }
        }
        Ok(())
    }

    /// Removes a statement, naming for each chain it names any entry there.
    fn remove(&mut self, dice: &mut Dice, by: usize, tally: &mut Tally) -> Outcome {
        let Ok(statement) = dice.pick(&self.statements) else {
            return Ok(());
        };
        let mut last = BTreeMap::new();
        let mut heads: Vec<_> = self
            .made
            .values()
            .filter_map(|record| record.header().head())
            .collect();
        dice.shuffle(&mut heads);
        for head in heads {
            last.entry(head.chain).or_insert(head);
        }
        let last = last
            .into_values()
            .filter(|_| dice.chance(70))
            .collect::<Vec<_>>();
        let removal = Removal::new(Removed::Statement(statement), last)
            .ok_or("a removal names each chain once")?;
        let (who, root) = (self.who(by)?, self.w.project);
        let node = self.w.mesh.node_mut(who)?;
        if node.state(root, Statement::Removal(removal)).is_ok() {
            bump(&mut tally.removed);
        }
        Ok(())
    }

    fn migrate(&mut self, dice: &mut Dice, by: usize, tally: &mut Tally) -> Outcome {
        let to = dice.pick(&[2, 3])?;
        let (who, root) = (self.who(by)?, self.w.project);
        let node = self.w.mesh.node_mut(who)?;
        if node
            .migrate(root, &notes(), to)
            .is_ok_and(|migration| !migration.values.is_empty())
        {
            bump(&mut tally.migrated);
        }
        Ok(())
    }

    fn raise(&mut self, dice: &mut Dice, by: usize, tally: &mut Tally) -> Outcome {
        let to = dice.pick(&[2, 2, 3])?;
        let raises: &[(&str, u32)] = match dice.below(4) {
            0 => &[(LAMPS, 1)],
            1 => &[("proof-slice-notes", to), (LAMPS, to)],
            _ => &[("proof-slice-notes", to)],
        };
        if dice.chance(50) {
            self.migrate(dice, by, tally)?;
        }
        let (who, root) = (self.who(by)?, self.w.project);
        if self.w.mesh.raise(who, root, raises).is_ok() {
            bump(&mut tally.raised);
        }
        Ok(())
    }

    /// Hands one node what another holds.
    fn hand(&mut self, from: usize, to: usize) -> Outcome {
        let (from, to) = (self.who(from)?, self.who(to)?);
        for record in reference::held(&self.w.mesh.snapshot(from)?)? {
            self.w.mesh.deliver_bytes(to, &record.delivery().encode())?;
        }
        Ok(())
    }

    /// Anything one node can write.
    fn act(&mut self, dice: &mut Dice, by: usize, tally: &mut Tally) -> Outcome {
        if by >= HOLDER {
            return self.write(dice, by, tally);
        }
        match dice.below(10) {
            0..=2 => self.write(dice, by, tally),
            3 | 4 => self.state(dice, by, tally),
            5 | 6 => self.remove(dice, by, tally),
            7 => self.migrate(dice, by, tally),
            _ => self.raise(dice, by, tally),
        }
    }

    fn grow(&mut self, dice: &mut Dice, size: usize, tally: &mut Tally) -> Outcome {
        self.w.mesh.set_now(10);
        let everyone = [0, 1, 2, HOLDER, HOLDER, PERSON, PERSON];
        self.state(dice, 0, tally)?;
        for _ in 0..size {
            let by = dice.pick(&everyone)?;
            let who = self.who(by)?;
            match dice.below(20) {
                0..=10 => self.act(dice, by, tally)?,
                11 | 12 => {
                    let by = dice.pick(&VOTERS)?;
                    let (who, root) = (self.who(by)?, self.w.project);
                    drop(self.w.mesh.node_mut(who)?.sign_receipt(root));
                }
                13..=16 => self.hand(dice.pick(&everyone)?, by)?,
                17 => self.w.mesh.set_now(dice.pick(&CLOCKS)?),
                18 => {
                    bump(&mut tally.restarts);
                    self.w.mesh.restart(who)?;
                }
                // The node writes, goes back to its older disk and writes on.
                _ => {
                    let disk = self.w.mesh.snapshot(who)?;
                    self.act(dice, by, tally)?;
                    self.gather(who)?;
                    self.w.mesh.roll_back(who, disk)?;
                    self.act(dice, by, tally)?;
                }
            }
            for who in self.cast.clone() {
                self.gather(who)?;
            }
        }
        Ok(())
    }
}

type Levels = Vec<Option<u32>>;

/// The reference's levels of a set of entries.
fn expected_levels(w: &World, held: &[Record]) -> Levels {
    [w.project, Root::Principal(w.owner)]
        .iter()
        .flat_map(|root| [&*notes(), LAMPS].map(|package| reference::level(held, root, package)))
        .collect()
}

fn levels(w: &World, who: Who) -> Outcome<Levels> {
    let node = w.mesh.node(who)?;
    Ok([w.project, Root::Principal(w.owner)]
        .iter()
        .flat_map(|root| {
            [&*notes(), LAMPS].map(|package| match node.level(root, package) {
                LevelReading::At(level) | LevelReading::Held { root: level, .. } => Some(level),
                LevelReading::NotLinked { root } => Some(root),
                LevelReading::Unrecorded | LevelReading::Stopped => None,
            })
        })
        .collect())
}

/// Fails unless the node's levels are the reference's for its own disk. Its
/// standing was compared in the delivery.
fn compared(w: &World, who: Who) -> Outcome {
    let held: Vec<Record> = w.mesh.node(who)?.journal().records().cloned().collect();
    let (read, expected) = (levels(w, who)?, expected_levels(w, &held));
    if read == expected {
        Ok(())
    } else {
        Err(format!("levels {read:?}, and the reference gives {expected:?}").into())
    }
}

fn shown(w: &World, who: Who) -> Outcome<Vec<Shown>> {
    let mut all = Vec::new();
    for ty in TYPES {
        for id in IDS {
            for field in FIELDS {
                all.push(
                    w.mesh
                        .node(who)?
                        .shown(
                            w.project,
                            &TypeName::new(&notes(), ty, 1),
                            &Subject::Entity(id.into()),
                            field,
                        )
                        .value,
                );
            }
        }
    }
    Ok(all)
}

/// How each entry of the set lies on a node's disk.
fn disk(w: &World, who: Who) -> Outcome<BTreeMap<EntryId, (Shelf, bool)>> {
    Ok(w.mesh
        .node(who)?
        .journal()
        .records()
        .map(|record| {
            let full = matches!(record.delivery(), Delivery::Full(_));
            (record.header().id(), (record.shelf, full))
        })
        .collect())
}

/// One node takes the set in its own order until nothing changes.
fn deliver(
    w: &mut World,
    who: Who,
    entries: &[Entry],
    dice: &mut Dice,
    tally: &mut Tally,
) -> Outcome {
    let mut order: Vec<&Entry> = entries.iter().collect();
    for pass in 0_u32.. {
        dice.shuffle(&mut order);
        let before = disk(w, who)?;
        for entry in &order {
            if pass == 0 && dice.chance(10) {
                w.mesh.deliver_header(who, entry)?;
            } else {
                w.mesh.deliver(who, entry)?;
            }
            bump(&mut tally.deliveries);
            compared(w, who)?;
            if pass < 2 && dice.chance(8) {
                let was = (levels(w, who)?, shown(w, who)?);
                w.mesh.restart(who)?;
                bump(&mut tally.restarts);
                if was != (levels(w, who)?, shown(w, who)?) {
                    return Err("a restart changed what the node shows".into());
                }
            }
            if pass < 2 && dice.chance(8) {
                w.mesh.set_now(dice.pick(&CLOCKS)?);
                w.mesh.expire(who)?;
                compared(w, who)?;
            }
        }
        if pass > 0 && before == disk(w, who)? {
            break;
        }
    }
    Ok(())
}

fn run(number: u64, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(number.wrapping_mul(7919).wrapping_add(23));
    let mut history = History::new()?;
    let size = dice.pick(&[8, 14, 20, 28])?;
    let raised = tally.raised;
    history.grow(&mut dice, size, tally)?;
    let raised = tally.raised > raised;
    let History { mut w, made, .. } = history;

    // Now and then nobody is handed one of the entries.
    let missing = dice.chance(20).then(|| dice.below(made.len()));
    let whole: Vec<Record> = made
        .into_values()
        .enumerate()
        .filter(|(at, record)| Some(*at) != missing || record.header().founds().is_some())
        .map(|(_, record)| record)
        .collect();
    let entries: Vec<Entry> = whole
        .iter()
        .filter_map(|record| match record.delivery() {
            Delivery::Full(entry) => Some(entry.clone()),
            Delivery::Withheld(_) => None,
        })
        .collect();
    let mut receivers = Vec::new();
    for name in ["receiver-1", "receiver-2", "receiver-3"] {
        let who = w.mesh.start_built(name, reader())?;
        deliver(&mut w, who, &entries, &mut dice, tally)?;
        receivers.push(who);
    }
    let late = w.mesh.start_built("late", reader())?;
    let first = *receivers.first().ok_or("a receiver")?;
    let from: Vec<Record> = w.mesh.node(first)?.journal().records().cloned().collect();
    loop {
        let before = disk(&w, late)?;
        for record in &from {
            w.mesh.deliver_bytes(late, &record.delivery().encode())?;
            compared(&w, late)?;
        }
        if before == disk(&w, late)? {
            break;
        }
    }
    receivers.push(late);

    w.mesh.set_now(dice.pick(&CLOCKS)?);
    let expected = standing(whole.iter().map(Record::durable), w.mesh.now());
    let expected_levels = expected_levels(&w, &whole);
    let mut one = None;
    for (place, who) in receivers.iter().enumerate() {
        w.mesh.expire(*who)?;
        for (id, reference) in &expected {
            let node = w.mesh.node(*who)?.standing_of(id)?;
            // A node keeps nothing it refused on arrival. The function puts
            // that in quarantine, where it is evidence of nothing.
            let agrees = node.as_ref().map_or_else(
                || reference.shelf() == Shelf::Quarantined,
                |node| node == reference,
            );
            if !agrees {
                return Err(format!(
                    "receiver {place}: {id} stands as {node:?}, and in the set as {reference:?}"
                )
                .into());
            }
        }
        let read = levels(&w, *who)?;
        if read != expected_levels {
            return Err(format!(
                "receiver {place}: levels {read:?}, and of the set {expected_levels:?}"
            )
            .into());
        }
        let shows = shown(&w, *who)?;
        if *one.get_or_insert_with(|| shows.clone()) != shows {
            return Err(format!("receiver {place} shows {shows:?}, and the first {one:?}").into());
        }
    }
    let mut forked = false;
    for standing in expected.values() {
        forked |= matches!(standing.verdict, Verdict::Forked(_));
        bump(match standing.shelf() {
            Shelf::Accepted => &mut tally.accepted,
            Shelf::Held => &mut tally.held,
            Shelf::Quarantined => &mut tally.quarantined,
        });
    }
    bump(&mut tally.histories);
    if forked {
        bump(&mut tally.forked);
        if raised {
            bump(&mut tally.raised_with_forks);
        }
    }
    Ok(())
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn every_node_gives_the_standing_and_the_levels_of_the_whole_set() -> Outcome {
    let histories = setting("COMBINED_HISTORIES", DEFAULT_HISTORIES);
    let first = setting("COMBINED_FROM", 0);
    let threads = setting("COMBINED_THREADS", 2).max(1);
    let mut workers = Vec::new();
    for thread in 0..threads {
        workers.push(std::thread::spawn(move || {
            let mut tally = Tally::default();
            let mut failures = Vec::new();
            for number in (thread..histories).step_by(usize::try_from(threads).unwrap_or(1)) {
                let number = first.saturating_add(number);
                if let Err(failure) = run(number, &mut tally) {
                    failures.push(format!("history {number}: {failure}"));
                }
            }
            (tally, failures)
        }));
    }
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker stopped")?;
        tally.add(counted);
        failures.extend(failed);
    }
    println!("{tally:?}, mismatches {}", failures.len());
    if let Some(failure) = failures.first() {
        println!("{failure}");
        return Err(format!("{} histories disagree", failures.len()).into());
    }
    assert_eq!(tally.histories, histories);
    if histories >= DEFAULT_HISTORIES {
        for count in tally.fields() {
            assert!(*count > 0, "a kind of step or of answer was never reached");
        }
    }
    Ok(())
}
