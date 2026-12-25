//! Random histories of one lending: what a signer had seen, what a removed
//! acceptance ends, and what a node says when it lacks a content.
//!
//! One principal lends a node to another. Its two voters offer and withdraw.
//! The borrower's three voters accept, accept twice, withdraw and sign
//! receipts, and a fourth node of the borrower signs receipts and votes for
//! nothing. The lent node writes. Any chain may fork. Receipts name old
//! heads, forget chains they named, and name entries that nobody holds.
//!
//! Two nodes take every entry whole, each in its own order with restarts and
//! clock moves. A third is never given the content of some. After every
//! delivery [`Mesh::audit`] compares each with the standing function on its
//! disk. At the end the function is compared with [`mod@plain`], which shares
//! no code with it, on the whole set and on what the third node holds.
//!
//! A fourth voter of the borrower signs receipts through its own node, first
//! when it holds part of the history and then when it holds all. A receipt of
//! it shows nothing again that a removal cut which it held.
//!
//! `MYKO_LENDINGS` sets how many histories run, and `MYKO_HISTORY_THREADS` on
//! how many threads.
//!
//! [`Mesh::audit`]: myko_proof_slice::Mesh::audit

#![allow(clippy::panic_in_result_fn)]

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, ChainHead, Content, DecisionId, Delivery, Durable, Entry, EntryId, Lending,
    LendingAccepted, Link, Opens, Place, Placed, PrincipalId, Receipt, Removal, Removed, Roles,
    Root, Signer as _, Signs, Statement, Unverified, WallTime,
};
use myko_node::{Lapse, Refusal, Standing, Verdict, standing};
use myko_proof_slice::{
    EVERY_ROLE, Mesh, Outcome, Who,
    finality::grow,
    head_of,
    plain::{Plain, plain},
    relaxed,
};

const DEFAULT_HISTORIES: u64 = 300;

/// The cast, by place in [`Loan::cast`].
const LENDERS: [usize; 2] = [0, 1];
const LENT: usize = 2;
const BORROWERS: [usize; 3] = [3, 4, 5];
const SIGNER: usize = 6;
/// A voter of the borrower that signs nothing in a history. It then signs
/// receipts through its own node.
const HONEST: usize = 7;
const CAST: usize = 8;

const CLOCKS: [u64; 4] = [0, 50, 150, 1_000];
const DATES: [u64; 3] = [20, 100, 300];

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

    fn pick<T: Clone>(&mut self, from: &[T]) -> Option<T> {
        from.get(self.below(from.len())).cloned()
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last.saturating_add(1)));
        }
    }
}

struct Loan {
    mesh: Mesh,
    cast: Vec<Who>,
    foundings: [(usize, Entry); 2],
    lender: PrincipalId,
    borrower: PrincipalId,
    /// The branches of each signer's chain under the borrower.
    lines: BTreeMap<usize, Vec<Vec<Entry>>>,
    /// Every entry, with the place of its signer and a name.
    made: Vec<(usize, Entry, String)>,
    lendings: Vec<EntryId>,
    acceptances: Vec<EntryId>,
    removals: Vec<EntryId>,
}

impl Loan {
    fn new() -> Outcome<Self> {
        let nothing = Roles {
            signs: Signs::Nothing,
            hosts_proof_page: false,
        };
        let receipts = Roles {
            signs: Signs::Receipts,
            hosts_proof_page: false,
        };
        let mut mesh = Mesh::new();
        let cast: Vec<Who> = (0..CAST)
            .map(|at| mesh.start(&format!("cast-{at}")))
            .collect::<Outcome<_>>()?;
        let [l0, l1, lent, b0, b1, b2, signer, honest] = cast[..] else {
            return Err("a cast of eight".into());
        };
        let (lender, theirs) =
            mesh.found_principal(l0, &[(l0, EVERY_ROLE), (l1, EVERY_ROLE), (lent, nothing)])?;
        let (borrower, ours) = mesh.found_principal(
            b0,
            &[
                (b0, EVERY_ROLE),
                (b1, EVERY_ROLE),
                (b2, EVERY_ROLE),
                (signer, receipts),
                (honest, EVERY_ROLE),
            ],
        )?;
        let [first_lender, _] = LENDERS;
        let [first_borrower, ..] = BORROWERS;
        Ok(Self {
            mesh,
            cast,
            lines: BTreeMap::from([(first_borrower, vec![vec![ours.clone()]])]),
            foundings: [(first_lender, theirs), (first_borrower, ours)],
            lender,
            borrower,
            made: Vec::new(),
            lendings: Vec::new(),
            acceptances: Vec::new(),
            removals: Vec::new(),
        })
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
        let branches = self.lines.entry(by).or_insert_with(|| vec![Vec::new()]);
        // Now and then the chain forks from an entry it holds.
        if dice.chance(5)
            && branches.len() < 3
            && let Some(first) = branches.first()
            && first.len() > 1
        {
            let cut = dice.below(first.len().saturating_sub(1)).saturating_add(1);
            let branch = first.iter().take(cut).cloned().collect();
            branches.push(branch);
        }
        let chosen = dice.below(branches.len());
        let branch = branches.get_mut(chosen).ok_or("a branch")?;
        let place = match branch.last() {
            None => Place::First {
                key,
                opens: Opens::Under(Root::Principal(self.borrower)),
            },
            Some(last) => Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?),
        };
        let entry = self.mesh.forge_at(who, place, content)?;
        branch.push(entry.clone());
        let id = entry.header().id();
        self.made
            .push((by, entry, format!("{}: {name} by {by}", self.made.len())));
        Ok(id)
    }

    fn state(
        &mut self,
        dice: &mut Dice,
        by: usize,
        statement: Statement,
        name: &str,
    ) -> Outcome<EntryId> {
        self.sign(dice, by, &Content::Statement(Box::new(statement)), name)
    }

    /// An entry of a signer's chain, most often its newest.
    fn head_in(&self, dice: &mut Dice, by: usize) -> Option<ChainHead> {
        let branch = dice.pick(self.lines.get(&by)?)?;
        let at = if dice.chance(60) {
            branch.len().checked_sub(1)?
        } else {
            dice.below(branch.len())
        };
        head_of(branch.get(at)?).ok()
    }

    fn lend(&mut self, dice: &mut Dice) -> Outcome {
        let by = dice.pick(&LENDERS).ok_or("a lender")?;
        let lending = Lending {
            lender: self.lender,
            node: self.mesh.node(self.who(LENT)?)?.id(),
            borrower: self.borrower,
            not_before: None,
            not_after: dice.chance(50).then_some(WallTime(100)),
        };
        let id = self.state(dice, by, Statement::Lending(lending), "lending")?;
        self.lendings.push(id);
        Ok(())
    }

    fn accept(&mut self, dice: &mut Dice) -> Outcome {
        let by = dice.pick(&BORROWERS).ok_or("a borrower")?;
        let lending = dice.pick(&self.lendings).ok_or("a lending")?;
        let accepted = Statement::LendingAccepted(LendingAccepted { lending });
        let id = self.state(dice, by, accepted, &format!("acceptance of {lending}"))?;
        self.acceptances.push(id);
        Ok(())
    }

    fn write(&mut self, dice: &mut Dice) -> Outcome {
        let value = u64::try_from(self.made.len())?.to_be_bytes();
        let draft = relaxed("x", "f", &value)?;
        // A voter's own data, whose header a node may hold alone.
        if dice.chance(20) {
            let by = dice.pick(&BORROWERS).ok_or("a borrower")?;
            let change = self.mesh.change(self.who(by)?, self.borrower, draft)?;
            self.sign(dice, by, &Content::Change(Box::new(change)), "own write")?;
            return Ok(());
        }
        let lending = dice.pick(&self.lendings).ok_or("a lending")?;
        let mut change = self.mesh.change(self.who(LENT)?, self.borrower, draft)?;
        change.by = ActsBy::Statement(lending);
        let name = format!("lent write under {lending}");
        self.sign(dice, LENT, &Content::Change(Box::new(change)), &name)?;
        Ok(())
    }

    fn remove(&mut self, dice: &mut Dice) -> Outcome {
        let (by, target) = if dice.chance(50)
            && let Some(acceptance) = dice.pick(&self.acceptances)
        {
            (dice.pick(&BORROWERS), acceptance)
        } else {
            (
                dice.pick(&LENDERS),
                dice.pick(&self.lendings).ok_or("a lending")?,
            )
        };
        let last = if dice.chance(45) {
            self.head_in(dice, LENT).into_iter().collect()
        } else {
            Vec::new()
        };
        let name = format!("removal of {target} naming {last:?}");
        let removal = Removal::new(Removed::Statement(target), last).ok_or("each chain once")?;
        let id = self.state(
            dice,
            by.ok_or("a voter")?,
            Statement::Removal(removal),
            &name,
        )?;
        self.removals.push(id);
        Ok(())
    }

    fn receipt(&mut self, dice: &mut Dice) -> Outcome {
        let by = dice
            .pick(&[SIGNER, SIGNER, 3, 4, 5])
            .ok_or("a receipt signer")?;
        let mut heads = Vec::new();
        for of in 0..CAST {
            if of != by
                && dice.chance(if of == LENT { 80 } else { 45 })
                && let Some(head) = self.head_in(dice, of)
            {
                heads.push(head);
            }
        }
        let time = dice.pick(&DATES).ok_or("a date")?;
        let share = dice.pick(&[0, 0, 50, 100]).ok_or("a share")?;
        let mut known = self.removals.clone();
        known.retain(|_| dice.chance(share));
        let name = format!("receipt at {time} naming {heads:?}, knowing {known:?}");
        let receipt = Receipt::new(
            self.borrower,
            DecisionId::founding(&self.borrower),
            self.mesh.node(self.who(by)?)?.id(),
            heads,
            WallTime(time),
        )
        .ok_or("each chain once")?
        .naming(known);
        self.sign(dice, by, &Content::Receipt(receipt), &name)?;
        Ok(())
    }

    /// Two voters of the borrower name one entry of one chain, so a branch of
    /// a fork is covered.
    fn cover(&mut self, dice: &mut Dice) -> Outcome {
        let mut voters = BORROWERS;
        dice.shuffle(&mut voters);
        let of = dice.below(CAST);
        let Some(head) = self.head_in(dice, of) else {
            return Ok(());
        };
        for by in voters.into_iter().filter(|by| *by != of).take(2) {
            let receipt = Receipt::new(
                self.borrower,
                DecisionId::founding(&self.borrower),
                self.mesh.node(self.who(by)?)?.id(),
                vec![head],
                WallTime(20),
            )
            .ok_or("each chain once")?;
            let name = format!("cover of {head:?}");
            self.sign(dice, by, &Content::Receipt(receipt), &name)?;
        }
        Ok(())
    }

    fn grow(&mut self, dice: &mut Dice, size: usize) -> Outcome {
        self.lend(dice)?;
        for _ in 0..size {
            match dice.below(100) {
                0..=5 => self.lend(dice)?,
                6..=21 => self.accept(dice)?,
                22..=47 => self.write(dice)?,
                48..=65 => self.remove(dice)?,
                66..=74 => self.cover(dice)?,
                _ => self.receipt(dice)?,
            }
        }
        Ok(())
    }

    fn receiver(&mut self, name: &str) -> Outcome<Who> {
        let who = self.mesh.start(name)?;
        for (_, founding) in &self.foundings {
            self.mesh.deliver(who, founding)?;
        }
        Ok(who)
    }

    /// Hands `to` everything twice, in two orders. It is never given the
    /// content of what is in `headers`.
    fn hand_all(&mut self, dice: &mut Dice, to: Who, headers: &BTreeSet<EntryId>) -> Outcome {
        let mut order: Vec<Entry> = self
            .made
            .iter()
            .map(|(_, entry, _)| entry.clone())
            .collect();
        for pass in 0..2 {
            if pass > 0 || dice.chance(70) {
                dice.shuffle(&mut order);
            }
            // An entry of a chain not opened yet is not kept, so the first
            // entries are handed over before the last pass.
            if pass > 0 {
                order.sort_by_key(|entry| entry.header().opening().is_none());
            }
            for entry in &order {
                if headers.contains(&entry.header().id()) || pass == 0 && dice.chance(25) {
                    self.mesh.deliver_header(to, entry)?;
                } else {
                    self.mesh.deliver(to, entry)?;
                }
                if dice.chance(3) {
                    self.mesh.restart(to)?;
                }
                if dice.chance(5) {
                    self.mesh.set_now(dice.pick(&CLOCKS).ok_or("a clock")?);
                    self.mesh.expire(to)?;
                }
            }
        }
        Ok(())
    }

    fn durables(&self) -> Outcome<Vec<Durable>> {
        self.made
            .iter()
            .map(|(by, entry, _)| (by, entry))
            .chain(self.foundings.iter().map(|(by, entry)| (by, entry)))
            .map(|(by, entry)| self.durable(*by, entry))
            .collect()
    }

    fn durable(&self, by: usize, entry: &Entry) -> Outcome<Durable> {
        let verified = Unverified::from(Delivery::Full(entry.clone()))
            .verify(&self.mesh.key(self.who(by)?)?.public())
            .map_err(|unsound| format!("{unsound:?}"))?;
        match verified.placed() {
            Placed::Durable(durable) => Ok(durable),
            Placed::Transient(_) => Err("no transient entry".into()),
        }
    }

    /// A node signs a receipt when it holds part of the history, and another
    /// when it holds all of it. Gives back what a receipt shows again though
    /// its signer held the removal that cut it, and how often a receipt showed
    /// something again.
    fn honest_receipts(&mut self, dice: &mut Dice, set: &[Durable]) -> Outcome<(Vec<String>, u64)> {
        let who = self.who(HONEST)?;
        for (_, founding) in self.foundings.clone() {
            self.mesh.deliver(who, &founding)?;
        }
        let mut entries: Vec<Entry> = self
            .made
            .iter()
            .map(|(_, entry, _)| entry.clone())
            .collect();
        if dice.chance(50) {
            dice.shuffle(&mut entries);
        }
        let share = dice.pick(&[30, 60, 90]).ok_or("a share")?;
        for entry in &entries {
            if dice.chance(share) {
                if dice.chance(20) {
                    self.mesh.deliver_header(who, entry)?;
                } else {
                    self.mesh.deliver(who, entry)?;
                }
            }
        }
        let mut set = set.to_vec();
        let mut before = standing(set.iter(), self.mesh.now());
        let (mut wrong, mut again) = (Vec::new(), 0_u64);
        for _ in 0..2 {
            let root = Root::Principal(self.borrower);
            let receipt = self.mesh.receipt(who, root)?;
            set.push(self.durable(HONEST, &receipt)?);
            let after = standing(set.iter(), self.mesh.now());
            for (id, stood) in &before {
                let Verdict::NotInForce(Lapse::Removed { removal, .. }) = &stood.verdict else {
                    continue;
                };
                if after.get(id).map(|now| &now.verdict) != Some(&Verdict::Accepted) {
                    continue;
                }
                again = again.saturating_add(1);
                if self.mesh.node(who)?.standing_of(removal).is_some() {
                    wrong.push(format!(
                        "{} shows {id} again, and its signer held {removal}",
                        receipt.header().id()
                    ));
                }
            }
            before = after;
            for pass in 0..2 {
                entries.sort_by_key(|entry| pass > 0 && entry.header().opening().is_none());
                for entry in &entries {
                    self.mesh.deliver(who, entry)?;
                }
            }
        }
        Ok((wrong, again))
    }
}

#[derive(Default)]
struct Tally {
    histories: u64,
    entries: u64,
    endings: BTreeMap<Plain, u64>,
    beside_headers: BTreeMap<Plain, u64>,
    /// Entries that a voter's receipt covers beside a missing content and
    /// that a full holder does not show.
    covered_and_withdrawn: u64,
    /// How often the receipt of a voter that did not hold a removal showed
    /// what that one cut.
    shown_by_a_voter: u64,
    /// How often a settled answer changed as a set grew, by what arrived.
    changed: BTreeMap<&'static str, u64>,
}

fn count(endings: &mut BTreeMap<Plain, u64>, ending: Plain) {
    let seen = endings.entry(ending).or_default();
    *seen = seen.saturating_add(1);
}

/// Whether what a node says that lacks some contents fits what a node says
/// that holds all: the same, or that it lacks one, or less.
fn fits(less: &Standing, more: &Standing) -> bool {
    let shown = more.verdict == Verdict::Accepted;
    if less.is_settled() && !shown {
        return false;
    }
    if less.lacks.is_some() {
        return !matches!(less.verdict, Verdict::Refused(_));
    }
    match &less.verdict {
        Verdict::Accepted | Verdict::Held | Verdict::Forked(_) | Verdict::NotInForce(_) => {
            Plain::of(less) == Plain::of(more)
        }
        Verdict::Refused(_) => less.verdict == more.verdict,
        _ => true,
    }
}

fn run(seed: u64, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut loan = Loan::new()?;
    let size = dice.below(22).saturating_add(5);
    loan.grow(&mut dice, size)?;
    // Sometimes an entry that others name reaches nobody.
    if dice.chance(20) {
        let lost = dice.below(loan.made.len());
        loan.made.remove(lost);
    }
    let headers: BTreeSet<EntryId> = {
        let percent = dice.pick(&[10, 25, 60]).ok_or("a share")?;
        let ids = loan.made.iter().map(|(_, entry, _)| entry.header().id());
        ids.filter(|_| dice.chance(percent)).collect()
    };
    let (one, other, partial) = (
        loan.receiver("one")?,
        loan.receiver("other")?,
        loan.receiver("partial")?,
    );
    loan.hand_all(&mut dice, one, &BTreeSet::new())?;
    loan.hand_all(&mut dice, other, &BTreeSet::new())?;
    loan.hand_all(&mut dice, partial, &headers)?;
    loan.mesh.set_now(dice.pick(&CLOCKS).ok_or("a clock")?);
    for who in [one, other, partial] {
        loan.mesh.expire(who)?;
    }

    let set = loan.durables()?;
    let expected = standing(set.iter(), loan.mesh.now());
    let plainly = plain(set.iter(), loan.mesh.now());
    let on_disk = loan.mesh.snapshot(partial)?;
    let partly = plain(
        on_disk.records().map(myko_journal::Record::durable),
        loan.mesh.now(),
    );
    let mut wrong = Vec::new();
    for (_, entry, name) in &loan.made {
        let id = entry.header().id();
        let whole = expected.get(&id);
        for who in [one, other] {
            let node = loan.mesh.node(who)?.standing_of(&id);
            let unkept = Verdict::Refused(Refusal::BrokenLink);
            if node.as_ref() != whole && whole.is_none_or(|whole| whole.verdict != unkept) {
                wrong.push(format!("{name}: {whole:?}, and a node {node:?}"));
            }
        }
        if whole.map(Plain::of) != plainly.get(&id).copied() {
            wrong.push(format!(
                "{name}: {whole:?}, and plainly {:?}",
                plainly.get(&id)
            ));
        }
        let less = loan.mesh.node(partial)?.standing_of(&id);
        if less.as_ref().map(Plain::of) != partly.get(&id).copied() {
            wrong.push(format!(
                "{name}, with headers: {less:?}, and plainly {:?}",
                partly.get(&id)
            ));
        }
        if let (Some(less), Some(whole)) = (&less, whole) {
            if !headers.contains(&id) && !fits(less, whole) {
                wrong.push(format!(
                    "{name}, with headers: {less:?}, and whole {whole:?}"
                ));
            }
            if Plain::of(less) == Plain::Covered && whole.verdict != Verdict::Accepted {
                tally.covered_and_withdrawn = tally.covered_and_withdrawn.saturating_add(1);
            }
            count(&mut tally.endings, Plain::of(whole));
            count(&mut tally.beside_headers, Plain::of(less));
        }
        tally.entries = tally.entries.saturating_add(1);
    }
    let (dishonest, again) = loan.honest_receipts(&mut dice, &set)?;
    wrong.extend(dishonest);
    tally.shown_by_a_voter = tally.shown_by_a_voter.saturating_add(again);
    // The set grows one entry at a time. Nothing a removal cut comes back,
    // and nothing settled changes but for a removal or a fork.
    let mut order = set;
    dice.shuffle(&mut order);
    order.sort_by_key(|entry| entry.header().founds().is_none());
    let grown = grow(&order, loan.mesh.now());
    wrong.extend(grown.wrong);
    for (why, seen) in grown.changed {
        let total = tally.changed.entry(why).or_default();
        *total = total.saturating_add(seen);
    }
    tally.histories = tally.histories.saturating_add(1);
    if wrong.is_empty() {
        return Ok(());
    }
    Err(format!("{}\n{}", listed(&loan, &headers), wrong.join("\n")).into())
}

/// The entries of a history, one on each line.
fn listed(loan: &Loan, headers: &BTreeSet<EntryId>) -> String {
    let lines: Vec<String> = loan
        .made
        .iter()
        .map(|(_, entry, name)| {
            let id = entry.header().id();
            let number = entry.header().number().map(myko_entry::Sequence::get);
            let form = if headers.contains(&id) {
                " (header)"
            } else {
                ""
            };
            format!("  {name} = {id} at {number:?}{form}")
        })
        .collect();
    lines.join("\n")
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn every_node_judges_a_lending_as_the_rules_read() -> Outcome {
    let histories = setting("MYKO_LENDINGS", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 1);
    let workers: Vec<_> = (0..threads)
        .map(|thread| {
            std::thread::spawn(move || {
                let mut tally = Tally::default();
                let mut failures = Vec::new();
                let step = usize::try_from(threads).unwrap_or(1);
                for seed in (first..first.saturating_add(histories))
                    .skip(usize::try_from(thread).unwrap_or(0))
                    .step_by(step)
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
        total.histories = total.histories.saturating_add(tally.histories);
        total.entries = total.entries.saturating_add(tally.entries);
        total.covered_and_withdrawn = total
            .covered_and_withdrawn
            .saturating_add(tally.covered_and_withdrawn);
        total.shown_by_a_voter = total
            .shown_by_a_voter
            .saturating_add(tally.shown_by_a_voter);
        for (why, seen) in tally.changed {
            let sum = total.changed.entry(why).or_default();
            *sum = sum.saturating_add(seen);
        }
        for (into, from) in [
            (&mut total.endings, tally.endings),
            (&mut total.beside_headers, tally.beside_headers),
        ] {
            for (ending, seen) in from {
                let sum = into.entry(ending).or_default();
                *sum = sum.saturating_add(seen);
            }
        }
        failures.extend(failed);
    }
    println!(
        "histories {}, entries {}, disagreements {}\n  held whole: {:?}\n  with headers: {:?}\n  \
         covered beside a header, and withdrawn for a full holder: {}\n  \
         shown again by a voter that did not hold the removal: {}\n  \
         settled answers that changed: {:?}",
        total.histories,
        total.entries,
        failures.len(),
        total.endings,
        total.beside_headers,
        total.covered_and_withdrawn,
        total.shown_by_a_voter,
        total.changed
    );
    if let Some(shortest) = failures.iter().min_by_key(|failure| failure.len()) {
        println!("{shortest}");
        return Err(format!("{} histories disagree", failures.len()).into());
    }
    if histories >= DEFAULT_HISTORIES {
        for ending in [Plain::Held, Plain::ForNow, Plain::Final, Plain::Refused] {
            assert!(total.endings.contains_key(&ending), "none ended {ending:?}");
        }
        for ending in [Plain::Covered, Plain::Unproven, Plain::Header] {
            assert!(
                total.beside_headers.contains_key(&ending),
                "none ended {ending:?} beside headers"
            );
        }
    }
    Ok(())
}
