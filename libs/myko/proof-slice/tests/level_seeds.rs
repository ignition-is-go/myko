//! Random histories, each from its seed. Three nodes write, migrate, raise,
//! go back to an older disk and write another branch. Receivers take all of
//! it, the foundings too, in orders of their own.
//!
//! After every delivery each receiver is at the level `reference::level`
//! works out from its journal. One of them restarts after every delivery, so
//! it is compared after every restart too. In the end two receivers that hold
//! every entry on the same shelf show the same. Two that do not differ in
//! which entries stand, and that is not for the levels to settle. They are
//! counted and never skipped in silence.
//!
//! `LEVEL_SEEDS` sets how many seeds each test runs. It is 12 when not set.

#![allow(clippy::panic_in_result_fn)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    Authority, Edit, Entry, EntryId, FieldEdit, FieldEdits, Payload, Root, Seen, Subject, TypeName,
};
use myko_journal::Shelf;
use myko_node::{Build, Draft, LevelReading, Verdict};
use myko_proof_slice::{Outcome, Shown, Who, World, note, reference};

const LAMPS: &str = "proof-slice-lamps";
const FIELDS: [&str; 2] = ["title", "body"];
const IDS: [&str; 2] = ["one", "two"];

/// A small random source whose seed the test names.
struct Random(u64);

impl Random {
    const fn seeded(seed: u64) -> Self {
        Self(seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32
    }

    fn below(&mut self, limit: usize) -> Outcome<usize> {
        Ok(usize::try_from(
            self.next()
                .checked_rem(u64::try_from(limit)?)
                .ok_or("no range")?,
        )?)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> Outcome<T> {
        let at = self.below(from.len())?;
        Ok(*from.get(at).ok_or("nothing to pick")?)
    }

    fn order(&mut self, len: usize) -> Outcome<Vec<usize>> {
        let mut order: Vec<usize> = (0..len).collect();
        for at in (1..len).rev() {
            let pick = self.below(at.saturating_add(1))?;
            order.swap(at, pick);
        }
        Ok(order)
    }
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

/// What each kind of step did, so a run shows that it reached them all.
#[derive(Debug, Default)]
struct Reached {
    written: usize,
    migrated: usize,
    raised: usize,
    forked: usize,
}

/// Every entry a history made, by id.
#[derive(Default)]
struct History {
    entries: Vec<Entry>,
    ids: BTreeSet<EntryId>,
}

impl History {
    fn add(&mut self, entry: Entry) {
        if self.ids.insert(entry.header().id()) {
            self.entries.push(entry);
        }
    }
}

/// One write of one field by `by`, at the level it is at. `None` when the
/// node refuses, as one whose key it knows to have forked does.
fn write(w: &mut World, by: Who, random: &mut Random, tag: usize) -> Outcome<Option<Entry>> {
    let root = w.project;
    let node = w.mesh.node_mut(by)?;
    let LevelReading::At(major) = node.level(&root, &notes()) else {
        return Ok(None);
    };
    let text = match major {
        1 => format!("v{tag}"),
        2 => format!("V{tag}"),
        _ => format!("V{tag}!"),
    };
    let edits = FieldEdits::new(vec![FieldEdit {
        field: random.pick(&FIELDS)?.into(),
        value: (random.below(5)? > 0).then(|| Payload::new(text.into_bytes())),
        seen: Seen::default(),
    }])
    .ok_or("one field")?;
    let draft = Draft {
        ty: TypeName { major, ..note() },
        subject: Subject::Entity(random.pick(&IDS)?.into()),
        edit: Edit::Fields(edits),
        authority: Authority::Relaxed,
    };
    Ok(if random.below(3)? == 0 {
        node.write(root, draft).ok()
    } else {
        node.write_seen(root, draft).ok()
    })
}

/// Drafts and writes one decision. `None` when a node refuses it.
fn raise(w: &mut World, by: Who, random: &mut Random) -> Outcome<Option<Entry>> {
    let to = random.pick(&[2, 2, 3])?;
    let raises: &[(&str, u32)] = match random.below(4)? {
        0 => &[(LAMPS, 1)],
        1 => &[("proof-slice-notes", to), (LAMPS, to)],
        _ => &[("proof-slice-notes", to)],
    };
    if random.below(2)? == 0 {
        // Some raises follow a migration by the same node, and some do not.
        w.mesh
            .node_mut(by)?
            .migrate(w.project, &notes(), to)
            .map(drop)
            .unwrap_or_default();
    }
    Ok(w.mesh.raise(by, w.project, raises).ok())
}

fn history(seed: u64, forks: bool, reached: &mut Reached) -> Outcome<(World, Vec<Entry>)> {
    let mut random = Random::seeded(seed);
    let (mut w, nodes) = World::trio()?;
    let root = w.project;
    for who in nodes {
        w.mesh.install(who, reader())?;
    }
    let mut history = History::default();
    for founding in w.foundings.clone() {
        history.add(founding);
    }
    let steps = random.below(7)?.saturating_add(6);
    for step in 0..steps {
        let by = random.pick(&nodes)?;
        match random.below(if forks { 10 } else { 8 })? {
            0..=2 => {
                if let Some(entry) = write(&mut w, by, &mut random, step)? {
                    reached.written = reached.written.saturating_add(1);
                    history.add(entry);
                }
            }
            3 => {
                let to = random.pick(&[2, 3])?;
                if let Ok(migration) = w.mesh.node_mut(by)?.migrate(root, &notes(), to) {
                    if !migration.values.is_empty() {
                        reached.migrated = reached.migrated.saturating_add(1);
                    }
                    for entry in migration.values {
                        history.add(entry);
                    }
                }
            }
            4 => {
                if let Some(entry) = raise(&mut w, by, &mut random)? {
                    reached.raised = reached.raised.saturating_add(1);
                    history.add(entry);
                }
            }
            5 => {
                if let Ok(receipt) = w.mesh.node_mut(by)?.sign_receipt(root) {
                    history.add(receipt);
                }
            }
            6 | 7 => {
                let to = random.pick(&nodes)?;
                let from = w.mesh.snapshot(by)?;
                for record in reference::held(&from)? {
                    w.mesh.deliver_bytes(to, &record.delivery().encode())?;
                }
            }
            // The node writes, goes back to its older disk and writes again.
            _ => {
                let disk = w.mesh.snapshot(by)?;
                let mut made = Vec::new();
                for branch in 0..2 {
                    made.extend(if random.below(2)? == 0 {
                        raise(&mut w, by, &mut random)?
                    } else {
                        write(&mut w, by, &mut random, step.saturating_add(100))?
                    });
                    if branch == 0 {
                        w.mesh.roll_back(by, disk.clone())?;
                    }
                }
                if made.len() == 2 {
                    reached.forked = reached.forked.saturating_add(1);
                }
                for entry in made {
                    history.add(entry);
                }
            }
        }
        // NOTE(ts): a raise and a rolled back branch can migrate before they
        // write, so what each journal holds is taken in as well.
        for who in nodes {
            for record in reference::held(&w.mesh.snapshot(who)?)? {
                if let myko_entry::Delivery::Full(entry) = record.delivery() {
                    history.add(entry.clone());
                }
            }
        }
    }
    Ok((w, history.entries))
}

type Levels = Vec<Option<u32>>;

/// What `who` says of each root and package, compared with the reference.
fn compared(w: &World, who: Who, seed: u64) -> Outcome<Levels> {
    let node = w.mesh.node(who)?;
    let held = reference::held(node.journal())?;
    let mut levels = Vec::new();
    for root in [w.project, Root::Principal(w.owner)] {
        for package in [&*notes(), LAMPS] {
            let read = match node.level(&root, package) {
                LevelReading::At(level) | LevelReading::Held { root: level, .. } => Some(level),
                LevelReading::NotLinked { root } => Some(root),
                LevelReading::Unrecorded => None,
            };
            assert_eq!(
                read,
                reference::level(&held, &root, package),
                "seed {seed}, {package} under {root}"
            );
            levels.push(read);
        }
    }
    Ok(levels)
}

fn shown(w: &World, who: Who) -> Outcome<Vec<Shown>> {
    let mut all = Vec::new();
    for id in IDS {
        for field in FIELDS {
            all.push(w.mesh.node(who)?.shown(
                w.project,
                &note(),
                &Subject::Entity(id.into()),
                field,
            ));
        }
    }
    Ok(all)
}

/// Gives `who` every entry in this order, again and again until a round
/// brings nothing new. An entry whose chain is not yet known is refused.
fn deliver(
    w: &mut World,
    who: Who,
    entries: &[Entry],
    order: &[usize],
    restarts: bool,
    seed: u64,
) -> Outcome<usize> {
    let mut checked = 0_usize;
    loop {
        let mut news = false;
        for at in order {
            let entry = entries.get(*at).ok_or("no such entry")?;
            if matches!(
                w.mesh.deliver(who, entry)?,
                Verdict::Duplicate | Verdict::Refused(_)
            ) {
                continue;
            }
            news = true;
            let levels = compared(w, who, seed)?;
            checked = checked.saturating_add(1);
            if restarts {
                let before = shown(w, who)?;
                w.mesh.restart(who)?;
                assert_eq!(compared(w, who, seed)?, levels, "seed {seed}");
                assert_eq!(shown(w, who)?, before, "seed {seed}");
            }
        }
        if !news {
            return Ok(checked);
        }
    }
}

/// Runs the seeds and answers how many pairs of receivers did not agree on
/// which entries stand.
fn run(forks: bool) -> Outcome<usize> {
    let seeds: u64 = std::env::var("LEVEL_SEEDS").map_or(Ok(12), |seeds| seeds.parse())?;
    let mut reached = Reached::default();
    let (mut checked, mut apart, mut other_level) = (0_usize, 0_usize, 0_usize);
    for seed in 0..seeds {
        let (mut w, entries) = history(seed, forks, &mut reached)?;
        let mut random = Random::seeded(seed ^ 0xffff_0000);
        let mut ends: Vec<(BTreeMap<EntryId, Shelf>, Levels, Vec<Shown>)> = Vec::new();
        for receiver in 0..3 {
            let who = w.mesh.start_built("receiver", reader())?;
            let order = random.order(entries.len())?;
            checked = checked.saturating_add(deliver(
                &mut w,
                who,
                &entries,
                &order,
                receiver == 0,
                seed,
            )?);
            let shelves = reference::held(w.mesh.node(who)?.journal())?
                .into_iter()
                .map(|record| (record.header().id(), record.shelf))
                .collect();
            ends.push((shelves, compared(&w, who, seed)?, shown(&w, who)?));
        }
        for (at, left) in ends.iter().enumerate() {
            for right in ends.iter().skip(at.saturating_add(1)) {
                if left.0 == right.0 {
                    assert_eq!(left.1, right.1, "seed {seed}");
                    assert_eq!(left.2, right.2, "seed {seed}");
                } else {
                    apart = apart.saturating_add(1);
                    if left.1 != right.1 {
                        other_level = other_level.saturating_add(1);
                    }
                }
            }
        }
    }
    println!(
        "{seeds} seeds, forks {forks}: {reached:?}, {checked} deliveries compared, \
         {apart} pairs with other shelves, {other_level} of them at other levels"
    );
    assert!(reached.written > 0 && reached.migrated > 0 && reached.raised > 0);
    assert_eq!(reached.forked > 0, forks);
    Ok(apart)
}

#[test]
fn every_seed_without_a_fork_gives_the_reference_level() -> Outcome {
    assert_eq!(run(false)?, 0, "without a fork every order gives one shelf");
    Ok(())
}

#[test]
fn every_seed_with_forks_gives_the_reference_level() -> Outcome {
    run(true).map(drop)
}
