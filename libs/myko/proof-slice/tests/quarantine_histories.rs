//! Random histories on nodes whose quarantine is small.
//!
//! An owner's voters grant, lend, remove and sign receipts. Guests write
//! before anything names them. A lender offers a node, writes beside its
//! offer and forks its chain. Strangers with keys of their own write what
//! nobody asked for: chains, twins, entries that link into other chains and
//! entries that name real statements. Receipts and removals name entries of
//! all of them, right and wrong.
//!
//! Two nodes have limits of their own and take the entries in orders of
//! their own, some as a header first, with restarts and clock moves. A third
//! has no limit. After every delivery:
//!
//! - the node is audited against the standing function on its disk,
//! - an entry there was no room for changed nothing on the disk,
//! - what the node counts is what a reading of the disk counts, and
//! - what the owner's limits cover is within them.
//!
//! Then each node is sent what it did not keep, until nothing changes. Every
//! entry that is in its chain when nothing is missing stands then as the
//! standing function has it for the whole set, on every node. Histories where
//! the lender offers after a write of its own are left out of that, for the
//! nodes with a limit. Such an offer waits behind an entry that nothing names,
//! and may find no room as long as that has none.
//!
//! `MYKO_QUARANTINES` sets how many histories run, `MYKO_HISTORY_THREADS` on
//! how many threads and `MYKO_HISTORY_FROM` where they start.

#![allow(clippy::panic_in_result_fn)]

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Access, ActsBy, ChainHead, ChainId, Content, Delivery, Durable, Entry, EntryId, Grant, Holder,
    Lending, LendingAccepted, Link, ListVersion, Opened, Opens, Place, Placed, PrincipalId,
    PublicKey, Receipt, Removal, Removed, Root, Scope, Signer as _, Statement, Unverified,
    WallTime,
};
use myko_journal::Shelf;
use myko_node::{QuarantineLimit, Room, Standing, Verdict, standing};
use myko_proof_slice::{
    EVERY_ROLE, Mesh, Outcome, Who, head_of,
    plain::{Plain, plain},
    relaxed,
};

const DEFAULT_HISTORIES: u64 = 300;

/// The cast, by place in [`History::cast`].
const VOTERS: [usize; 3] = [0, 1, 2];
const GUESTS: [usize; 2] = [3, 4];
const LENDER: usize = 5;
const LENT: usize = 6;
const STRANGERS: [usize; 4] = [7, 8, 9, 10];
const CAST: usize = 11;

const CLOCKS: [u64; 3] = [0, 50, 150];

/// Random numbers that repeat for a seed.
struct Dice(u64);

impl Dice {
    const fn roll(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 8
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
            .cloned()
            .ok_or("nothing to pick from")?)
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last.saturating_add(1)));
        }
    }

    fn limit(&mut self) -> Outcome<QuarantineLimit> {
        let bytes = [u64::MAX, u64::MAX, 1_500, 4_000];
        Ok(QuarantineLimit {
            each: Room {
                entries: self.pick(&[0, 1, 2, 4])?,
                bytes: self.pick(&bytes)?,
            },
            strangers: Room {
                entries: self.pick(&[0, 1, 3, 6])?,
                bytes: self.pick(&bytes)?,
            },
        })
    }
}

struct History {
    mesh: Mesh,
    cast: Vec<Who>,
    owner: PrincipalId,
    lender: PrincipalId,
    foundings: [Entry; 2],
    lines: BTreeMap<usize, Vec<Entry>>,
    made: Vec<(Entry, String)>,
    statements: Vec<EntryId>,
    lendings: Vec<EntryId>,
}

impl History {
    fn new() -> Outcome<Self> {
        let mut mesh = Mesh::new();
        let cast: Vec<Who> = (0..CAST)
            .map(|at| mesh.start(&format!("cast-{at}")))
            .collect::<Outcome<_>>()?;
        let of = |at: usize| cast.get(at).copied().ok_or("no such member of the cast");
        let [a, b, c] = VOTERS;
        let (owner, ours) = mesh.found_principal(
            of(a)?,
            &[
                (of(a)?, EVERY_ROLE),
                (of(b)?, EVERY_ROLE),
                (of(c)?, EVERY_ROLE),
            ],
        )?;
        let (lender, theirs) = mesh.found_principal(
            of(LENDER)?,
            &[(of(LENDER)?, EVERY_ROLE), (of(LENT)?, EVERY_ROLE)],
        )?;
        Ok(Self {
            mesh,
            cast,
            owner,
            lender,
            lines: BTreeMap::from([(a, vec![ours.clone()])]),
            foundings: [ours, theirs],
            made: Vec::new(),
            statements: Vec::new(),
            lendings: Vec::new(),
        })
    }

    const fn root(&self) -> Root {
        Root::Principal(self.owner)
    }

    fn strangers(&self) -> &[Who] {
        self.cast.get(STRANGERS[0]..).unwrap_or_default()
    }

    fn who(&self, at: usize) -> Outcome<Who> {
        Ok(*self.cast.get(at).ok_or("no such member of the cast")?)
    }

    fn sign(
        &mut self,
        dice: &mut Dice,
        by: usize,
        content: &Content,
        name: &str,
    ) -> Outcome<EntryId> {
        let who = self.who(by)?;
        let key = self.mesh.key(who)?.public();
        let root = self.root();
        let trusted = VOTERS.contains(&by);
        let line = self.lines.entry(by).or_default();
        let fork = dice.chance(if trusted { 3 } else { 12 }) && line.len() > 1;
        let after = if fork {
            line.get(dice.below(line.len().saturating_sub(1)))
        } else {
            line.last()
        };
        let place = match after {
            None => Place::First {
                key,
                opens: Opens::Under(root),
            },
            Some(last) => Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?),
        };
        let entry = self.mesh.forge_at(who, place, content)?;
        if !fork {
            line.push(entry.clone());
        }
        let id = entry.header().id();
        self.made
            .push((entry, format!("{}: {name} by {by}", self.made.len())));
        Ok(id)
    }

    fn state(
        &mut self,
        dice: &mut Dice,
        by: usize,
        statement: Statement,
        name: &str,
    ) -> Outcome<EntryId> {
        let id = self.sign(dice, by, &Content::Statement(Box::new(statement)), name)?;
        self.statements.push(id);
        Ok(id)
    }

    fn grant(&mut self, dice: &mut Dice) -> Outcome {
        let to = dice.pick(&GUESTS)?;
        // A stranger may say so too, and it is worth nothing.
        let by = if dice.chance(15) {
            dice.pick(&STRANGERS)?
        } else {
            dice.pick(&VOTERS)?
        };
        let grant = Grant {
            holder: Holder::Node(self.mesh.node(self.who(to)?)?.id()),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after: dice.chance(40).then_some(WallTime(100)),
        };
        self.state(dice, by, Statement::Grant(grant), &format!("grant to {to}"))?;
        Ok(())
    }

    fn lend(&mut self, dice: &mut Dice) -> Outcome {
        let lending = Lending {
            lender: self.lender,
            node: self.mesh.node(self.who(LENT)?)?.id(),
            borrower: self.owner,
            not_before: None,
            not_after: None,
        };
        let id = self.state(dice, LENDER, Statement::Lending(lending), "lending")?;
        self.lendings.push(id);
        Ok(())
    }

    fn accept(&mut self, dice: &mut Dice) -> Outcome {
        let lending = if self.lendings.is_empty() || dice.chance(15) {
            dice.pick(&self.made)?.0.header().id()
        } else {
            dice.pick(&self.lendings)?
        };
        let by = dice.pick(&VOTERS)?;
        let accepted = Statement::LendingAccepted(LendingAccepted { lending });
        self.state(dice, by, accepted, &format!("acceptance of {lending}"))?;
        Ok(())
    }

    fn write(&mut self, dice: &mut Dice, by: usize) -> Outcome {
        let value = u64::try_from(self.made.len())?.to_be_bytes();
        // Some are large, so bytes run out before entries do.
        let value = value.repeat(dice.pick(&[1, 1, 100])?);
        let draft = relaxed("x", "f", &value)?;
        let mut change = self.mesh.change(self.who(by)?, self.owner, draft)?;
        let name = if !VOTERS.contains(&by) && !self.statements.is_empty() && dice.chance(85) {
            let under = dice.pick(&self.statements)?;
            change.by = ActsBy::Statement(under);
            format!("write under {under}")
        } else {
            "write".to_owned()
        };
        self.sign(dice, by, &Content::Change(Box::new(change)), &name)?;
        Ok(())
    }

    /// An entry that links to one of another signer's chain, with a number
    /// that fits or not.
    fn cross(&mut self, dice: &mut Dice) -> Outcome {
        let by = dice.pick(&STRANGERS)?;
        let Some(own) = self.lines.get(&by).and_then(|line| line.last()) else {
            return self.write(dice, by);
        };
        let mut head = head_of(own)?;
        head.entry = dice.pick(&self.made)?.0.header().id();
        if dice.chance(50) {
            head.number = head.number.next().ok_or("the chain is full")?;
        }
        let draft = relaxed("x", "f", b"crossed")?;
        let who = self.who(by)?;
        let change = self.mesh.change(who, self.owner, draft)?;
        let place = Place::Next(Link::after(&head).ok_or("the chain is full")?);
        let entry = self
            .mesh
            .forge_at(who, place, &Content::Change(Box::new(change)))?;
        self.made
            .push((entry, format!("{}: crossed by {by}", self.made.len())));
        Ok(())
    }

    /// An entry anybody signed, now and then under the wrong number or chain.
    fn heads(&self, dice: &mut Dice, share: usize) -> Outcome<Vec<ChainHead>> {
        let mut heads = BTreeMap::new();
        for line in self.lines.values() {
            if !line.is_empty() && dice.chance(share) {
                let head = head_of(&dice.pick(line)?)?;
                heads.insert(head.chain, head);
            }
        }
        if dice.chance(20)
            && let Some(head) = heads.values_mut().next()
        {
            head.entry = dice.pick(&self.made)?.0.header().id();
        }
        Ok(heads.into_values().collect())
    }

    fn remove(&mut self, dice: &mut Dice) -> Outcome {
        let removed = if self.statements.is_empty() || dice.chance(10) {
            dice.pick(&self.made)?.0.header().id()
        } else {
            dice.pick(&self.statements)?
        };
        let by = if self.lendings.contains(&removed) {
            LENDER
        } else {
            dice.pick(&VOTERS)?
        };
        let last = self.heads(dice, 30)?;
        let name = format!("removal of {removed} naming {last:?}");
        let removal = Removal::new(Removed::Statement(removed), last).ok_or("each chain once")?;
        self.state(dice, by, Statement::Removal(removal), &name)?;
        Ok(())
    }

    fn receipt(&mut self, dice: &mut Dice) -> Outcome {
        let by = dice.pick(&VOTERS)?;
        let heads = self.heads(dice, 60)?;
        let name = format!("receipt naming {heads:?}");
        let receipt = Receipt::new(
            self.owner,
            ListVersion::FIRST,
            self.mesh.node(self.who(by)?)?.id(),
            heads,
            WallTime(dice.pick(&[20, 120])?),
        )
        .ok_or("each chain once")?;
        self.sign(dice, by, &Content::Receipt(receipt), &name)?;
        Ok(())
    }

    fn grow(&mut self, dice: &mut Dice, size: usize) -> Outcome {
        self.grant(dice)?;
        for _ in 0..size {
            match dice.below(100) {
                0..=9 => self.grant(dice)?,
                10..=16 => self.lend(dice)?,
                17..=25 => self.accept(dice)?,
                26..=45 => {
                    let by = dice.pick(&GUESTS)?;
                    self.write(dice, by)?;
                }
                46..=53 => {
                    // Now and then the lender writes before it offers.
                    let by = if self.lines.contains_key(&LENDER) || dice.chance(10) {
                        dice.pick(&[LENDER, LENT])?
                    } else {
                        LENT
                    };
                    self.write(dice, by)?;
                }
                54..=70 => {
                    let by = dice.pick(&STRANGERS)?;
                    self.write(dice, by)?;
                }
                71..=75 => self.cross(dice)?,
                76..=85 => self.remove(dice)?,
                _ => self.receipt(dice)?,
            }
        }
        Ok(())
    }

    fn durables(&self) -> Outcome<Vec<Durable>> {
        let mut keys = BTreeMap::new();
        for who in &self.cast {
            let key = self.mesh.key(*who)?.public();
            for root in [self.root(), Root::Principal(self.lender)] {
                keys.insert(ChainId::of(&key, &root), key);
            }
        }
        self.made
            .iter()
            .map(|(entry, _)| entry)
            .chain(&self.foundings)
            .map(|entry| {
                let key = match entry.header().opening() {
                    Some((key, _)) => key,
                    None => *keys
                        .get(&entry.header().chain())
                        .ok_or("a chain of nobody")?,
                };
                let verified = Unverified::from(Delivery::Full(entry.clone()))
                    .verify(&key)
                    .map_err(|unsound| format!("{unsound:?}"))?;
                match verified.placed() {
                    Placed::Durable(durable) => Ok(durable),
                    Placed::Transient(_) => Err("no transient entry".into()),
                }
            })
            .collect()
    }
}

/// A record on a node's disk: its shelf, and whether it is whole.
type Disk = BTreeMap<EntryId, (Shelf, bool)>;

fn disk(mesh: &Mesh, at: Who) -> Outcome<Disk> {
    Ok(mesh
        .node(at)?
        .journal()
        .records()
        .map(|record| {
            let whole = matches!(record.delivery(), Delivery::Full(_));
            (record.header().id(), (record.shelf, whole))
        })
        .collect())
}

/// The entries that an answer about an entry in its chain can turn on. The
/// limits do not cover them.
fn needed(
    mesh: &Mesh,
    at: Who,
    stands: &BTreeMap<EntryId, Standing>,
) -> Outcome<BTreeSet<EntryId>> {
    let node = mesh.node(at)?;
    let in_chain = |id: &EntryId| stands.get(id).is_some_and(|standing| standing.in_chain);
    let mut chains = BTreeSet::new();
    let mut needed = BTreeSet::new();
    for record in node.journal().records() {
        let id = record.header().id();
        if !in_chain(&id) {
            continue;
        }
        chains.insert(record.header().chain());
        let Delivery::Full(entry) = record.delivery() else {
            continue;
        };
        let Ok(Opened::Content(content)) = entry.open() else {
            continue;
        };
        let heads = match &content {
            Content::Receipt(receipt) => receipt.heads(),
            Content::Statement(statement) => match &**statement {
                Statement::Removal(removal) => removal.last(),
                _ => &[],
            },
            _ => &[],
        };
        needed.extend(rests_on(&content));
        needed.extend(heads.iter().map(|head| head.entry));
    }
    // Every entry of a chain that has one in it may fork it.
    for record in node.journal().records() {
        if chains.contains(&record.header().chain()) {
            needed.insert(record.header().id());
        }
    }
    // What a needed entry waits for in turn: the one before it, and the
    // statement it names.
    loop {
        let known = needed.len();
        for record in node.journal().records() {
            if !needed.contains(&record.header().id()) {
                continue;
            }
            if let Place::Next(link) = &record.header().fields().place {
                needed.insert(link.previous());
            }
            if let Delivery::Full(entry) = record.delivery()
                && let Ok(Opened::Content(content)) = entry.open()
            {
                needed.extend(rests_on(&content));
            }
        }
        if needed.len() == known {
            return Ok(needed);
        }
    }
}

/// The statement an entry names.
fn rests_on(content: &Content) -> Option<EntryId> {
    match content {
        Content::Change(change) => match change.by {
            ActsBy::Statement(named) => Some(named),
            _ => None,
        },
        Content::Statement(statement) => match &**statement {
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                Some(removed)
            }
            Statement::LendingAccepted(accepted) => Some(accepted.lending),
            _ => None,
        },
        _ => None,
    }
}

/// Compares what `at` counts with its disk, and with its limits.
fn check_counts(mesh: &Mesh, strangers: &[Who], at: Who) -> Outcome {
    let node = mesh.node(at)?;
    let records: Vec<_> = node.journal().records().collect();
    let stands = standing(records.iter().map(|record| record.durable()), mesh.now());
    let needed = needed(mesh, at, &stands)?;
    let openings: BTreeMap<ChainId, PublicKey> = records
        .iter()
        .filter_map(|record| Some((record.header().chain(), record.header().opening()?.0)))
        .collect();
    let mut waiting: BTreeMap<PublicKey, Room> = BTreeMap::new();
    let mut covered: BTreeMap<PublicKey, Room> = BTreeMap::new();
    let add = |to: &mut BTreeMap<PublicKey, Room>, key: PublicKey, bytes: u64| {
        let room = to.entry(key).or_default();
        room.entries = room.entries.saturating_add(1);
        room.bytes = room.bytes.saturating_add(bytes);
    };
    for record in &records {
        let id = record.header().id();
        if stands.get(&id).is_some_and(|standing| standing.in_chain) {
            continue;
        }
        let key = *openings.get(&record.header().chain()).ok_or("no opening")?;
        let bytes = u64::try_from(record.delivery().encode().len())?;
        add(&mut waiting, key, bytes);
        if !needed.contains(&id) {
            add(&mut covered, key, bytes);
        }
    }
    let quarantine = node.quarantine();
    let counted: BTreeMap<PublicKey, Room> = quarantine
        .signers()
        .iter()
        .filter(|(_, signer)| signer.waiting != Room::default())
        .map(|(key, signer)| (*key, signer.waiting))
        .collect();
    if counted != waiting {
        return Err(format!("the node counts {counted:?}, and its disk holds {waiting:?}").into());
    }
    let Some(limit) = quarantine.limit() else {
        return Ok(());
    };
    for (key, room) in &covered {
        if room.entries > limit.each.entries || room.bytes > limit.each.bytes {
            return Err(format!("{key:?} has {room:?}, over {:?}", limit.each).into());
        }
    }
    // These keys sign nothing but what strangers do, whatever is named.
    let mut shared = Room::default();
    for stranger in strangers {
        let key = mesh.key(*stranger)?.public();
        let room = covered.get(&key).copied().unwrap_or_default();
        shared.entries = shared.entries.saturating_add(room.entries);
        shared.bytes = shared.bytes.saturating_add(room.bytes);
    }
    if shared.entries > limit.strangers.entries || shared.bytes > limit.strangers.bytes {
        return Err(format!("strangers have {shared:?}, over {:?}", limit.strangers).into());
    }
    Ok(())
}

#[derive(Default)]
struct Tally {
    histories: u64,
    deliveries: u64,
    no_room: u64,
    kept_later: u64,
    never_kept: u64,
    in_chain: u64,
    forks: u64,
    /// Histories where the lender offers after a write of its own.
    late: u64,
}

/// A node that is handed entries, with what it answered.
struct Reader {
    at: Who,
    /// What it had no room for since it opened.
    refused: u64,
}

impl Reader {
    fn hand(
        &mut self,
        history: &mut History,
        entry: &Entry,
        header: bool,
        tally: &mut Tally,
    ) -> Outcome<Verdict> {
        let before = disk(&history.mesh, self.at)?;
        let verdict = if header {
            history.mesh.deliver_header(self.at, entry)?
        } else {
            history.mesh.deliver(self.at, entry)?
        };
        tally.deliveries = tally.deliveries.saturating_add(1);
        if verdict == Verdict::NoRoom {
            tally.no_room = tally.no_room.saturating_add(1);
            self.refused = self.refused.saturating_add(1);
            if disk(&history.mesh, self.at)? != before {
                return Err("an entry there was no room for changed the disk".into());
            }
        }
        let counted = history.mesh.node(self.at)?.quarantine().refused().entries;
        if counted != self.refused {
            return Err(format!("{} refused, and {counted} counted", self.refused).into());
        }
        check_counts(&history.mesh, history.strangers(), self.at)?;
        Ok(verdict)
    }
}

fn run(seed: u64, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut history = History::new()?;
    let size = dice.below(24).saturating_add(6);
    history.grow(&mut dice, size)?;
    let names: Vec<String> = history
        .made
        .iter()
        .map(|(entry, name)| {
            let number = entry.header().number().map(myko_entry::Sequence::get);
            format!("  {name} = {} at {number:?}", entry.header().id())
        })
        .collect();
    compare(&mut history, &mut dice, tally)
        .map_err(|wrong| format!("{}\n{wrong}", names.join("\n")).into())
}

fn compare(history: &mut History, dice: &mut Dice, tally: &mut Tally) -> Outcome {
    let limits = [Some(dice.limit()?), Some(dice.limit()?), None];
    let mut readers = Vec::new();
    for (at, limit) in limits.into_iter().enumerate() {
        let at = history.mesh.start(&format!("reader-{at}"))?;
        for founding in history.foundings.clone() {
            history.mesh.deliver(at, &founding)?;
        }
        history.mesh.limit_quarantine(at, limit)?;
        readers.push(Reader { at, refused: 0 });
    }
    let mut entries: Vec<Entry> = history
        .made
        .iter()
        .map(|(entry, _)| entry.clone())
        .collect();
    for reader in &mut readers {
        dice.shuffle(&mut entries);
        for entry in &entries {
            let header = dice.chance(15);
            reader.hand(history, entry, header, tally)?;
            if dice.chance(4) {
                history.mesh.restart(reader.at)?;
                reader.refused = 0;
                check_counts(&history.mesh, history.strangers(), reader.at)?;
            }
            if dice.chance(4) {
                history.mesh.set_now(dice.pick(&CLOCKS)?);
                history.mesh.expire(reader.at)?;
            }
        }
        // The sender still has what was not kept. It sends it again as long
        // as that brings anything.
        loop {
            let before = disk(&history.mesh, reader.at)?;
            dice.shuffle(&mut entries);
            for entry in &entries {
                let held = before
                    .get(&entry.header().id())
                    .is_some_and(|(_, whole)| *whole);
                if !held {
                    let verdict = reader.hand(history, entry, false, tally)?;
                    if verdict != Verdict::NoRoom {
                        tally.kept_later = tally.kept_later.saturating_add(1);
                    }
                }
            }
            if disk(&history.mesh, reader.at)? == before {
                break;
            }
        }
    }
    history.mesh.set_now(dice.pick(&CLOCKS)?);
    for reader in &readers {
        history.mesh.expire(reader.at)?;
    }

    let set = history.durables()?;
    let whole = standing(set.iter(), history.mesh.now());
    let plainly = plain(set.iter(), history.mesh.now());
    let mut wrong = Vec::new();
    let mut forked = false;
    let lender = history.mesh.key(history.who(LENDER)?)?.public();
    let late = offers_late(&history.made, &lender, &history.root());
    tally.late = tally.late.saturating_add(u64::from(late));
    for (entry, name) in &history.made {
        let id = entry.header().id();
        let expected = whole.get(&id).ok_or("the function answers for all")?;
        forked |= matches!(expected.verdict, Verdict::Forked(_));
        if Some(Plain::of(expected)) != plainly.get(&id).copied() {
            wrong.push(format!(
                "{name}: {expected:?}, plainly {:?}",
                plainly.get(&id)
            ));
        }
        for reader in &readers {
            let node = history.mesh.node(reader.at)?;
            let answered = node.standing_of(&id);
            let limited = node.quarantine().limit().is_some();
            if expected.in_chain {
                if answered.as_ref() != Some(expected) && !(late && limited) {
                    wrong.push(format!("{name}: {expected:?}, and a node {answered:?}"));
                }
            } else if answered.is_none() {
                tally.never_kept = tally.never_kept.saturating_add(1);
            }
        }
        tally.in_chain = tally.in_chain.saturating_add(u64::from(expected.in_chain));
    }
    tally.forks = tally.forks.saturating_add(u64::from(forked));
    tally.histories = tally.histories.saturating_add(1);
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(wrong.join("\n").into())
    }
}

/// Whether an offer or a removal of the lender comes after a write of its
/// own. The write is worth nothing until an offer is accepted, so the offer
/// waits behind an entry that nothing names.
fn offers_late(made: &[(Entry, String)], lender: &PublicKey, root: &Root) -> bool {
    let chain = ChainId::of(lender, root);
    let own: BTreeMap<EntryId, (&Entry, bool)> = made
        .iter()
        .map(|(entry, _)| entry)
        .filter(|entry| entry.header().chain() == chain)
        .map(|entry| {
            let writes = matches!(entry.open(), Ok(Opened::Content(Content::Change(_))));
            (entry.header().id(), (entry, writes))
        })
        .collect();
    own.values().any(|(entry, writes)| {
        let mut at = (!writes).then_some(*entry);
        while let Some(entry) = at {
            let Place::Next(link) = &entry.header().fields().place else {
                return false;
            };
            match own.get(&link.previous()) {
                Some((_, true)) => return true,
                before => at = before.map(|(entry, _)| *entry),
            }
        }
        false
    })
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn a_small_quarantine_changes_no_answer_about_another_entry() -> Outcome {
    let histories = setting("MYKO_QUARANTINES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 1);
    let workers: Vec<_> = (0..threads)
        .map(|thread| {
            std::thread::spawn(move || {
                let mut tally = Tally::default();
                let mut failures = Vec::new();
                for seed in (first..first.saturating_add(histories))
                    .filter(|seed| seed.checked_rem(threads) == Some(thread))
                {
                    if let Err(failure) = run(seed, &mut tally) {
                        failures.push(format!("history {seed}\n{failure}"));
                    }
                }
                (tally, failures)
            })
        })
        .collect();
    let mut total = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (tally, failed) = worker.join().map_err(|_| "a worker stopped")?;
        for (into, from) in [
            (&mut total.histories, tally.histories),
            (&mut total.deliveries, tally.deliveries),
            (&mut total.no_room, tally.no_room),
            (&mut total.kept_later, tally.kept_later),
            (&mut total.never_kept, tally.never_kept),
            (&mut total.in_chain, tally.in_chain),
            (&mut total.forks, tally.forks),
            (&mut total.late, tally.late),
        ] {
            *into = into.saturating_add(from);
        }
        failures.extend(failed);
    }
    println!(
        "histories {}, with a fork {}, deliveries {}, no room {}, kept when sent again {}, \
         never kept {}, entries in their chain {}, late offers {}, disagreements {}",
        total.histories,
        total.forks,
        total.deliveries,
        total.no_room,
        total.kept_later,
        total.never_kept,
        total.in_chain,
        total.late,
        failures.len()
    );
    if let Some(shortest) = failures.iter().min_by_key(|failure| failure.len()) {
        println!("{shortest}");
        return Err(format!("{} histories disagree", failures.len()).into());
    }
    assert!(total.no_room > 0 && total.kept_later > 0 && total.never_kept > 0);
    Ok(())
}
