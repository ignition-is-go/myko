//! Random histories of signers that lack things.
//!
//! One principal, the borrower, owns a root. Two others lend it a node each.
//! It accepts, grants, lets act and removes, and so do voters that may not.
//! The nodes of the others write under all of these, and under statements that
//! nobody accepted, that are refused, or that are lost. Any of these chains
//! may fork.
//!
//! Three voters of the borrower and a signer with no vote sign their receipts
//! through real nodes. Each holds whatever part of the history it was handed,
//! in any order, whole or as headers. Each restarts now and then, and goes back
//! to an older disk. The voters decide versions of a strict record as well, by
//! promises and votes, and say them again.
//!
//! Four things are checked.
//!
//! - Each receipt says what [`next_receipt`] says of the disk of its signer.
//!   That function is the rule written plainly and shares no code with the node.
//! - The truth. The harness remembers what each signer held as it signed, which
//!   no rule reads. Work that a removal withdrew is shown only when a voter
//!   covered it that did not hold the removal, in any form. This check knows
//!   nothing of how a signer or a reader finds that out.
//! - What such a signer says stops its receipts (`Node::receipt_stops`), and
//!   that no version of the record has two values.
//! - What a reader answers, against [`mod@plain`] and as the set grows.
//!
//! `MYKO_JUDGED` sets how many histories run, `MYKO_HISTORY_FROM` the first,
//! and `MYKO_HISTORY_THREADS` on how many threads.

#![allow(clippy::panic_in_result_fn)]

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Access, ActsBy, ActsFor, ChainHead, ChainId, Content, DecisionId, Delivery, Durable, Edit,
    Entry, EntryId, Grant, Holder, Lending, LendingAccepted, Link, Opened, Opens, Place, Placed,
    PrincipalId, Receipt, RecordId, RecordVersion, Removal, Removed, Roles, Root, Scope,
    Signer as _, Signs, Statement, Subject, Unverified, WallTime,
};
use myko_journal::MemoryJournal;
use myko_node::{Awaiting, Refusal, Standing, StoppedBy, Verdict, WriteError, standing};
use myko_proof_slice::{
    EVERY_ROLE, Mesh, Outcome, Rewrite, Who, edited,
    finality::grow,
    garble, head_of, note,
    plain::{Plain, Said, next_receipt, plain},
    relaxed, renew,
};

const DEFAULT_HISTORIES: u64 = 300;

/// The cast, by place in [`Story::cast`].
const LENDERS: [usize; 2] = [0, 1];
const LENT: usize = 2;
/// The one voter of a second lender, and the node that it lends.
const OTHER_LENDER: usize = 3;
const OTHER_LENT: usize = 4;
/// The voters of the borrower that state and withdraw.
const STATERS: [usize; 2] = [5, 6];
/// The voters of the borrower that sign receipts through their nodes.
const VOTERS: [usize; 3] = [7, 8, 9];
/// It signs receipts through its node as well, and has no vote.
const SIGNER: usize = 10;
const CAST: usize = 11;

const CLOCKS: [u64; 4] = [20, 60, 150, 300];
const END: u64 = 100;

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

/// One entry of the history.
#[derive(Clone)]
struct Made {
    by: usize,
    entry: Entry,
    content: Content,
    name: String,
    /// The one before it in its chain.
    before: Option<EntryId>,
    /// Of a receipt, the entries its signer held as it signed. The signer of a
    /// forged one holds what it names.
    held: BTreeSet<EntryId>,
}

struct Story {
    mesh: Mesh,
    cast: Vec<Who>,
    principals: [PrincipalId; 3],
    root: Root,
    lines: BTreeMap<usize, Vec<Vec<Entry>>>,
    made: Vec<Made>,
    at: BTreeMap<EntryId, usize>,
    /// The statements a change may name.
    stated: Vec<EntryId>,
    lendings: Vec<EntryId>,
    /// Older disks of the real signers.
    disks: Vec<(usize, MemoryJournal)>,
    /// The signers that went back to one.
    put_back: BTreeSet<usize>,
    /// The one value of each strict version that the voters decided.
    versions: BTreeMap<RecordVersion, Edit>,
    wrong: Vec<String>,
}

fn read(entry: &Entry) -> Outcome<Content> {
    match entry.open()? {
        Opened::Content(content) => Ok(content),
        Opened::UnknownKind(kind) => Err(format!("this build does not read {kind}").into()),
    }
}

fn boxed(statement: Statement) -> Content {
    Content::Statement(Box::new(statement))
}

impl Story {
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
        let [l0, l1, lent, other, other_lent, b0, b1, v0, v1, v2, signer] = cast[..] else {
            return Err("a cast of eleven".into());
        };
        let (lender, first) =
            mesh.found_principal(l0, &[(l0, EVERY_ROLE), (l1, EVERY_ROLE), (lent, nothing)])?;
        let (second_lender, second) =
            mesh.found_principal(other, &[(other, EVERY_ROLE), (other_lent, nothing)])?;
        let (borrower, third) = mesh.found_principal(
            b0,
            &[
                (b0, EVERY_ROLE),
                (b1, EVERY_ROLE),
                (v0, EVERY_ROLE),
                (v1, EVERY_ROLE),
                (v2, EVERY_ROLE),
                (signer, receipts),
            ],
        )?;
        let mut story = Self {
            mesh,
            cast,
            principals: [lender, second_lender, borrower],
            root: Root::Principal(borrower),
            lines: BTreeMap::new(),
            made: Vec::new(),
            at: BTreeMap::new(),
            stated: Vec::new(),
            lendings: Vec::new(),
            disks: Vec::new(),
            put_back: BTreeSet::new(),
            versions: BTreeMap::new(),
            wrong: Vec::new(),
        };
        for (by, founding) in [(0, first), (OTHER_LENDER, second), (5, third.clone())] {
            let content = read(&founding)?;
            story.keep(by, founding, content, "founding", BTreeSet::new());
        }
        story.lines.insert(5, vec![vec![third.clone()]]);
        for by in VOTERS.into_iter().chain([SIGNER]) {
            let who = story.who(by)?;
            story.mesh.deliver(who, &third)?;
        }
        // A strict record of the borrower needs a level.
        let [by, ..] = VOTERS;
        let who = story.who(by)?;
        let level = story.mesh.raise(who, story.root, &[(&note().package, 1)])?;
        for voter in VOTERS.into_iter().chain([SIGNER]) {
            let who = story.who(voter)?;
            story.mesh.deliver(who, &level)?;
        }
        let content = read(&level)?;
        story.keep(by, level, content, "level", BTreeSet::new());
        Ok(story)
    }

    fn who(&self, at: usize) -> Outcome<Who> {
        Ok(*self.cast.get(at).ok_or("no such member of the cast")?)
    }

    /// Keeps `entry`, which was signed to say `content`.
    fn keep(
        &mut self,
        by: usize,
        entry: Entry,
        content: Content,
        name: &str,
        held: BTreeSet<EntryId>,
    ) {
        let id = entry.header().id();
        let before = match &entry.header().fields().place {
            Place::Next(link) => Some(link.previous()),
            Place::First { .. } | Place::Transient { .. } => None,
        };
        self.at.insert(id, self.made.len());
        self.made.push(Made {
            by,
            name: format!("{}: {name} by {by}", self.made.len()),
            entry,
            content,
            before,
            held,
        });
    }

    fn of(&self, id: &EntryId) -> Option<&Made> {
        self.made.get(*self.at.get(id)?)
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
        if dice.chance(4)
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
                opens: Opens::Under(self.root),
            },
            Some(last) => Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?),
        };
        let mut entry = self.mesh.forge_at(who, place, content)?;
        // Now and then a later build writes it in a form of its own, or it is
        // garbage.
        let (edit, name): (Option<Rewrite>, _) = match dice.below(100) {
            0..=1 => (Some(renew), format!("{name}, in a later form")),
            2..=3 => (Some(garble), format!("{name}, as garbage")),
            _ => (None, name.to_owned()),
        };
        if let Some(edit) = edit {
            entry = edited(&entry, &self.mesh.key(who)?, edit)?;
        }
        branch.push(entry.clone());
        let id = entry.header().id();
        // What a forged receipt names is what its signer held.
        let held = match content {
            Content::Receipt(receipt) => receipt.removals().iter().copied().collect(),
            _ => BTreeSet::new(),
        };
        self.keep(by, entry, content.clone(), &name, held);
        Ok(id)
    }

    fn end(dice: &mut Dice) -> Option<WallTime> {
        dice.chance(25).then_some(WallTime(END))
    }

    fn state(&mut self, dice: &mut Dice) -> Outcome {
        let [lender, second_lender, _] = self.principals;
        let not_after = Self::end(dice);
        let lent = self.mesh.node(self.who(LENT)?)?.id();
        let other_lent = self.mesh.node(self.who(OTHER_LENT)?)?.id();
        let Root::Principal(borrower) = self.root else {
            return Err("a principal's root".into());
        };
        let stater = dice.pick(&STATERS).ok_or("a stater")?;
        let (by, statement, name) = match dice.below(100) {
            0..=29 => {
                let first = dice.chance(75);
                let lending = Lending {
                    lender: if first { lender } else { second_lender },
                    node: if first { lent } else { other_lent },
                    borrower,
                    not_before: None,
                    not_after,
                };
                let by = if first {
                    dice.pick(&LENDERS).ok_or("a lender")?
                } else {
                    OTHER_LENDER
                };
                (by, Statement::Lending(lending), "lending".to_owned())
            }
            30..=59 if !self.lendings.is_empty() => {
                let lending = dice.pick(&self.lendings).ok_or("a lending")?;
                let accepted = LendingAccepted { lending };
                let name = format!("acceptance of {lending}");
                (stater, Statement::LendingAccepted(accepted), name)
            }
            60..=66 => {
                let acts = ActsFor {
                    node: lent,
                    principal: borrower,
                    not_before: None,
                    not_after,
                };
                (stater, Statement::ActsFor(acts), "acts-for".to_owned())
            }
            _ => {
                let holder = dice
                    .pick(&[
                        Holder::Node(lent),
                        Holder::Node(lent),
                        Holder::Node(other_lent),
                        Holder::Principal(lender),
                        Holder::Principal(second_lender),
                    ])
                    .ok_or("a holder")?;
                let grant = Grant {
                    holder,
                    access: Access::Write,
                    scope: Scope::Subject {
                        ty: note(),
                        subject: Subject::Entity("x".into()),
                    },
                    not_before: None,
                    not_after,
                };
                // Now and then somebody grants that may not.
                let by = if dice.chance(12) { LENT } else { stater };
                (by, Statement::Grant(grant), format!("grant to {holder:?}"))
            }
        };
        let lends = matches!(statement, Statement::Lending(_));
        let id = self.sign(dice, by, &boxed(statement), &name)?;
        self.stated.push(id);
        if lends {
            self.lendings.push(id);
        }
        Ok(())
    }

    fn write(&mut self, dice: &mut Dice) -> Outcome {
        let Root::Principal(borrower) = self.root else {
            return Err("a principal's root".into());
        };
        let value = u64::try_from(self.made.len())?.to_be_bytes();
        let draft = relaxed(if dice.chance(95) { "x" } else { "y" }, "f", &value)?;
        if dice.chance(12) {
            let by = dice.pick(&STATERS).ok_or("a stater")?;
            let change = self.mesh.change(self.who(by)?, borrower, draft)?;
            self.sign(dice, by, &Content::Change(Box::new(change)), "own write")?;
            return Ok(());
        }
        let on = dice.pick(&self.stated).ok_or("a statement")?;
        // Most often the node that the statement names.
        let mut by = if dice.chance(50) { LENT } else { OTHER_LENT };
        let mut through = None;
        if dice.chance(92)
            && let Some(Content::Statement(statement)) = self.of(&on).map(|made| &made.content)
        {
            let node = match &**statement {
                Statement::Lending(lending) => Some(lending.node),
                Statement::Grant(Grant {
                    holder: Holder::Node(node),
                    ..
                }) => Some(*node),
                Statement::Grant(Grant {
                    holder: Holder::Principal(holder),
                    ..
                }) => {
                    through = Some(*holder);
                    None
                }
                _ => Some(self.mesh.node(self.who(LENT)?)?.id()),
            };
            let [lender, ..] = self.principals;
            let lent = self.mesh.node(self.who(LENT)?)?.id();
            by = if node == Some(lent) || through == Some(lender) {
                LENT
            } else {
                OTHER_LENT
            };
        }
        let mut change = self
            .mesh
            .change(self.who(by)?, through.unwrap_or(borrower), draft)?;
        change.by = if through.is_some() {
            ActsBy::Grant {
                grant: on,
                list: DecisionId::founding(&through.unwrap_or(borrower)),
            }
        } else {
            ActsBy::Statement(on)
        };
        let name = format!("write under {on}");
        self.sign(dice, by, &Content::Change(Box::new(change)), &name)?;
        Ok(())
    }

    fn head_in(&self, dice: &mut Dice, by: usize) -> Option<ChainHead> {
        let branch = dice.pick(self.lines.get(&by)?)?;
        let at = if dice.chance(60) {
            branch.len().checked_sub(1)?
        } else {
            dice.below(branch.len())
        };
        head_of(branch.get(at)?).ok()
    }

    fn remove(&mut self, dice: &mut Dice) -> Outcome {
        let target = dice.pick(&self.stated).ok_or("a statement")?;
        let lends = match self.of(&target).map(|made| &made.content) {
            Some(Content::Statement(statement)) => match &**statement {
                Statement::Lending(lending) => Some(lending.lender),
                _ => None,
            },
            _ => None,
        };
        let [lender, ..] = self.principals;
        let by = match lends {
            _ if dice.chance(8) => dice.below(CAST.saturating_sub(4)),
            Some(by) if by == lender => dice.pick(&LENDERS).ok_or("a lender")?,
            Some(_) => OTHER_LENDER,
            None => dice.pick(&STATERS).ok_or("a stater")?,
        };
        let last: Vec<ChainHead> = if dice.chance(20) {
            self.head_in(dice, LENT).into_iter().collect()
        } else {
            Vec::new()
        };
        let name = format!("removal of {target} naming {last:?}");
        let removal = Removal::new(Removed::Statement(target), last).ok_or("each chain once")?;
        let id = self.sign(dice, by, &boxed(Statement::Removal(removal)), &name)?;
        if dice.chance(5) {
            self.stated.push(id);
        }
        Ok(())
    }

    /// A stater names one entry of a chain, so a branch of a fork may be
    /// covered.
    fn cover(&mut self, dice: &mut Dice) -> Outcome {
        let of = dice.below(CAST);
        let Some(head) = self.head_in(dice, of) else {
            return Ok(());
        };
        let Root::Principal(borrower) = self.root else {
            return Err("a principal's root".into());
        };
        for by in STATERS.into_iter().filter(|by| *by != of) {
            let receipt = Receipt::new(
                borrower,
                DecisionId::founding(&borrower),
                self.mesh.node(self.who(by)?)?.id(),
                vec![head],
                WallTime(20),
            )
            .ok_or("each chain once")?;
            let known = self
                .made
                .iter()
                .filter(|made| made.removes().is_some())
                .map(|made| made.entry.header().id())
                .filter(|_| dice.chance(50))
                .collect();
            let receipt = Content::Receipt(receipt.naming(known));
            self.sign(dice, by, &receipt, &format!("cover of {head:?}"))?;
        }
        Ok(())
    }

    /// Hands a real signer some entries, whole or as headers.
    fn hand_some(&mut self, dice: &mut Dice, to: usize) -> Outcome {
        let who = self.who(to)?;
        // Often it is handed nearly everything, so that what it lacks is what
        // a write rests on more than the write.
        if dice.chance(30) {
            let mut all: Vec<Entry> = Vec::new();
            for made in &self.made {
                let rare = matches!(&made.content, Content::Statement(statement)
                    if !matches!(**statement, Statement::Removal(_)));
                if !dice.chance(if rare { 35 } else { 5 }) {
                    all.push(made.entry.clone());
                }
            }
            if dice.chance(50) {
                dice.shuffle(&mut all);
            }
            for entry in &all {
                if dice.chance(12) {
                    self.mesh.deliver_header(who, entry)?;
                } else {
                    self.mesh.deliver(who, entry)?;
                }
            }
            return Ok(());
        }
        for _ in 0..dice.below(7) {
            let made = dice.pick(&self.made).ok_or("an entry")?;
            if dice.chance(25) {
                self.mesh.deliver_header(who, &made.entry)?;
            } else {
                self.mesh.deliver(who, &made.entry)?;
            }
        }
        Ok(())
    }

    fn on_disk(&self, who: Who) -> Outcome<Vec<Durable>> {
        Ok(self
            .mesh
            .snapshot(who)?
            .records()
            .map(|record| record.durable().clone())
            .collect())
    }

    /// A real signer signs. Its receipt is compared with the rule, read plainly
    /// from its disk.
    fn receipt(&mut self, by: usize, tally: &mut Tally) -> Outcome {
        let who = self.who(by)?;
        let disk = self.on_disk(who)?;
        let key = self.mesh.key(who)?.public();
        let expected = next_receipt(&disk, key, self.root);
        let own = ChainId::of(&key, &self.root);
        self.check_stops(who, &expected)?;
        let entry = match self.mesh.receipt(who, self.root) {
            Ok(entry) => entry,
            // A node whose own chain forked signs nothing more.
            Err(_) if self.mesh.node(who)?.is_frozen(&key) => return Ok(()),
            // A voter that was put back, and was shown a vote it no longer
            // knows of, signs no receipt until a new list names it again.
            Err(error)
                if self.put_back.contains(&by)
                    && matches!(error.downcast_ref(), Some(WriteError::NotAdmitted)) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let held: BTreeSet<EntryId> = disk.iter().map(|entry| entry.header().id()).collect();
        let content = read(&entry)?;
        self.keep(by, entry, content, "receipt", held);
        let made = self.made.last().ok_or("a receipt")?;
        let Content::Receipt(receipt) = &made.content else {
            return Err("a receipt".into());
        };
        let heads: BTreeSet<ChainHead> = receipt.heads().iter().copied().collect();
        let removals: BTreeSet<EntryId> = receipt.removals().iter().copied().collect();
        if heads != expected.heads || removals != expected.removals {
            self.wrong.push(format!(
                "{} says {heads:?} and {removals:?}, and the rule {expected:?}",
                made.name
            ));
        }
        tally.receipts = tally.receipts.saturating_add(1);
        let short = expected
            .left_out
            .iter()
            .filter(|(chain, first)| **chain != own && first.len() == 1);
        add(&mut tally.cut_short, u64::try_from(short.count())?);
        add(&mut tally.chains, u64::try_from(heads.len())?);
        add(&mut tally.named, u64::try_from(removals.len())?);
        Ok(())
    }

    /// What the node of a signer says stops its receipts, against the rule. It
    /// names the chains that the rule leaves short, at the same entries, and
    /// how far its receipts reached. It may also name what no chain links yet.
    fn check_stops(&mut self, who: Who, expected: &Said) -> Outcome {
        let node = self.mesh.node(who)?;
        let stops = node.receipt_stops(&self.root)?;
        for (chain, first) in &expected.left_out {
            let stop = stops.iter().find(|stop| stop.chain == *chain);
            let reached = stop.and_then(|stop| stop.reached);
            if !stop.is_some_and(|stop| stop.is_named && first.contains(&stop.entry))
                || reached != expected.reached.get(chain).copied()
            {
                self.wrong.push(format!(
                    "{chain} stops at {first:?} with {:?}, and {stop:?}",
                    expected.reached.get(chain)
                ));
            }
        }
        for stop in &stops {
            let waits = matches!(
                stop.by,
                StoppedBy::Awaiting(Awaiting::Predecessor { .. } | Awaiting::Rules(_))
            );
            if stop.is_named && !waits && !expected.left_out.contains_key(&stop.chain) {
                self.wrong.push(format!("nothing stops {stop:?}"));
            }
        }
        Ok(())
    }

    /// A real voter has the next version of a record decided by those it
    /// reaches, or carries a finished one that no entry it holds does.
    fn decide(&mut self, dice: &mut Dice, tally: &mut Tally) -> Outcome {
        let by = dice.pick(&VOTERS).ok_or("a voter")?;
        let who = self.who(by)?;
        let value = u64::try_from(self.made.len())?.to_be_bytes();
        let draft = relaxed("strict", "f", &value)?;
        let record = RecordId::new(self.root, &draft.ty, &draft.subject);
        let node = self.mesh.node_mut(who)?;
        let next = (node.last_change(&record)?.version.next()).ok_or("the last version")?;
        let entry = match node.uncarried()?.first().copied() {
            Some(newest) if dice.chance(35) => {
                match self.mesh.node_mut(who)?.carry(&newest) {
                    Ok(entries) => match entries.into_iter().next() {
                        Some(entry) => entry,
                        None => return Ok(()),
                    },
                    // Its chain forked, or it holds a copy that counts.
                    Err(WriteError::Journal(error)) => return Err(error.into()),
                    Err(_) => return Ok(()),
                }
            }
            _ => {
                let mut up = Vec::new();
                for voter in VOTERS {
                    if voter == by || dice.chance(90) {
                        up.push(self.who(voter)?);
                    }
                }
                let decided = self.mesh.commit_strict(who, self.root, &draft, next, &up)?;
                let Some(entry) = decided.entry else {
                    return Ok(());
                };
                add(&mut tally.decided, 1);
                entry
            }
        };
        let content = read(&entry)?;
        if let Content::Change(change) = &content
            && let Some(decision) = change.authority.decision()
        {
            let version = decision.version;
            let value = self
                .versions
                .entry(version)
                .or_insert_with(|| change.edit.clone());
            if *value != change.edit {
                self.wrong
                    .push(format!("two values were decided as version {}", version.0));
            }
        }
        let disk = self.on_disk(who)?;
        let held = disk.iter().map(|entry| entry.header().id()).collect();
        self.keep(by, entry, content, "a strict version", held);
        Ok(())
    }

    fn act(&mut self, dice: &mut Dice, tally: &mut Tally) -> Outcome {
        let by = dice.pick(&[7, 7, 8, 8, 9, SIGNER]).ok_or("a real signer")?;
        let who = self.who(by)?;
        match dice.below(100) {
            0..=54 => self.hand_some(dice, by)?,
            55..=84 => self.receipt(by, tally)?,
            85..=91 => self.mesh.restart(who)?,
            92..=95 => self.disks.push((by, self.mesh.snapshot(who)?)),
            _ => {
                if let Some((by, disk)) = dice.pick(&self.disks) {
                    self.put_back.insert(by);
                    self.mesh.roll_back(self.who(by)?, disk)?;
                }
            }
        }
        Ok(())
    }

    fn grow(&mut self, dice: &mut Dice, tally: &mut Tally) -> Outcome {
        self.state(dice)?;
        for _ in 0..dice.below(35).saturating_add(10) {
            match dice.below(100) {
                0..=13 => self.state(dice)?,
                14..=27 => self.write(dice)?,
                28..=35 => self.remove(dice)?,
                36..=38 => self.cover(dice)?,
                39..=43 => self.decide(dice, tally)?,
                44..=45 => self.mesh.set_now(dice.pick(&CLOCKS).ok_or("a clock")?),
                _ => self.act(dice, tally)?,
            }
        }
        Ok(())
    }

    fn durable(&self, made: &Made) -> Outcome<Durable> {
        let verified = Unverified::from(Delivery::Full(made.entry.clone()))
            .verify(&self.mesh.key(self.who(made.by)?)?.public())
            .map_err(|unsound| format!("{unsound:?}"))?;
        match verified.placed() {
            Placed::Durable(durable) => Ok(durable),
            Placed::Transient(_) => Err("no transient entry".into()),
        }
    }

    /// Whether `head` names the entry `id` or a later one that links back to
    /// it.
    fn links_back(&self, head: EntryId, id: &EntryId) -> bool {
        std::iter::successors(Some(head), |at| self.of(at)?.before).any(|at| at == *id)
    }

    /// The writes that a removal withdrew and that are shown, though each voter
    /// that covered them held the removal.
    fn shown_for_no_reason(
        &self,
        whole: &BTreeMap<EntryId, Standing>,
        tally: &mut Tally,
    ) -> Vec<String> {
        let permitted = |made: &Made| {
            whole
                .get(&made.entry.header().id())
                .is_some_and(Standing::is_permitted)
        };
        let removals: Vec<(&Made, EntryId, &Removal)> = self
            .made
            .iter()
            .filter(|made| permitted(made))
            .filter_map(|made| made.removes().map(|(on, removal)| (made, on, removal)))
            .collect();
        let mut wrong = Vec::new();
        for write in &self.made {
            let id = write.entry.header().id();
            let Content::Change(change) = &write.content else {
                continue;
            };
            let (ActsBy::Statement(under) | ActsBy::Grant { grant: under, .. }) = change.by else {
                continue;
            };
            let shown = whole
                .get(&id)
                .is_some_and(|stands| stands.verdict == Verdict::Accepted);
            for (removing, on, removal) in &removals {
                let accepts = matches!(self.of(on).map(|made| &made.content),
                    Some(Content::Statement(statement)) if matches!(&**statement,
                        Statement::LendingAccepted(accepted) if accepted.lending == under));
                if *on != under && !accepts
                    || removal.last_in(&write.entry.header().chain()).is_some()
                {
                    continue;
                }
                let removal = removing.entry.header().id();
                let finished = self
                    .made
                    .iter()
                    .filter(|made| VOTERS.contains(&made.by) || STATERS.contains(&made.by))
                    .filter(|made| permitted(made))
                    .filter(|made| match &made.content {
                        Content::Receipt(receipt) => receipt
                            .heads()
                            .iter()
                            .any(|head| self.links_back(head.entry, &id)),
                        _ => false,
                    })
                    .any(|made| {
                        !std::iter::successors(Some(made), |at| self.of(&at.before?))
                            .any(|at| at.held.contains(&removal))
                    });
                match (shown, finished) {
                    (true, false) => wrong.push(format!(
                        "{} is shown, and each voter that covered it held {}",
                        write.name, removing.name
                    )),
                    (true, true) => add(&mut tally.finished, 1),
                    (false, _) => add(&mut tally.withdrawn, 1),
                }
            }
        }
        wrong
    }

    /// Hands `to` everything, in some order, some of it first as headers.
    fn hand_all(&mut self, dice: &mut Dice, to: Who, headers: &BTreeSet<EntryId>) -> Outcome {
        let mut order: Vec<Entry> = self.made.iter().map(|made| made.entry.clone()).collect();
        for pass in 0..2 {
            dice.shuffle(&mut order);
            if pass > 0 {
                order.sort_by_key(|entry| entry.header().opening().is_none());
            }
            for entry in &order {
                if headers.contains(&entry.header().id()) || pass == 0 && dice.chance(25) {
                    self.mesh.deliver_header(to, entry)?;
                } else {
                    self.mesh.deliver(to, entry)?;
                }
                if dice.chance(2) {
                    self.mesh.restart(to)?;
                }
            }
        }
        Ok(())
    }

    /// A signer that is handed everything goes on where its chains stopped. It
    /// then leaves out only what no arrival lets it judge.
    fn catch_up(&mut self, dice: &mut Dice, tally: &mut Tally) -> Outcome {
        for by in VOTERS {
            let who = self.who(by)?;
            self.hand_all(dice, who, &BTreeSet::new())?;
            self.receipt(by, tally)?;
            let key = self.mesh.key(who)?.public();
            let set = self.on_disk(who)?;
            let left_out = next_receipt(&set, key, self.root).left_out;
            let stands = standing(&set, self.mesh.now());
            for (_, first) in left_out.iter().filter(|(_, first)| first.len() == 1) {
                let id = first.first().ok_or("an entry")?;
                let why = stands.get(id).map(|stands| match &stands.verdict {
                    Verdict::Pending(Awaiting::Statement(on)) if !self.at.contains_key(on) => {
                        "its statement is lost"
                    }
                    Verdict::Pending(Awaiting::Content(_))
                    | Verdict::Refused(Refusal::NoAcceptance) => "nobody accepted the lending",
                    Verdict::Pending(Awaiting::Statement(_)) => {
                        "its statement waits for one that is lost"
                    }
                    Verdict::Refused(
                        Refusal::NotOnAnyList | Refusal::NotTheirStatement | Refusal::NotTheirNode,
                    ) => "a list to come may name its signer",
                    Verdict::Pending(Awaiting::Reader(_)) => "it is in a later form",
                    Verdict::Withheld if !self.at.contains_key(id) => "its content is lost",
                    _ => "another reason",
                });
                if why == Some("another reason") {
                    self.wrong
                        .push(format!("{id} stops a chain though nothing is lost"));
                }
                let seen = tally
                    .stuck
                    .entry(why.unwrap_or("it is not kept"))
                    .or_default();
                add(seen, 1);
            }
        }
        Ok(())
    }
}

impl Made {
    /// The statement it removes, with the removal.
    fn removes(&self) -> Option<(EntryId, &Removal)> {
        match &self.content {
            Content::Statement(statement) => match &**statement {
                Statement::Removal(removal) => {
                    let Removed::Statement(on) = removal.removes;
                    Some((on, removal))
                }
                _ => None,
            },
            _ => None,
        }
    }
}

const fn add(sum: &mut u64, more: u64) {
    *sum = sum.saturating_add(more);
}

#[derive(Debug, Default)]
struct Tally {
    histories: u64,
    entries: u64,
    /// The receipts that real nodes signed, and the chains they cover.
    receipts: u64,
    chains: u64,
    /// The chains that such a receipt covers less of than its signer holds,
    /// for an entry that the signer could not judge.
    cut_short: u64,
    named: u64,
    /// The strict versions that real voters decided.
    decided: u64,
    /// The pairs of a removal that names no entry and a write that rests on
    /// what it removes: shown as finished, and not shown.
    finished: u64,
    withdrawn: u64,
    /// Those that are shown for no reason.
    vouched_by_silence: u64,
    /// The chains that a signer that holds everything still leaves short.
    stuck: BTreeMap<&'static str, u64>,
    endings: BTreeMap<Plain, u64>,
}

impl Tally {
    fn join(&mut self, other: Self) {
        for (sum, more) in [
            (&mut self.histories, other.histories),
            (&mut self.entries, other.entries),
            (&mut self.receipts, other.receipts),
            (&mut self.chains, other.chains),
            (&mut self.cut_short, other.cut_short),
            (&mut self.named, other.named),
            (&mut self.decided, other.decided),
            (&mut self.finished, other.finished),
            (&mut self.withdrawn, other.withdrawn),
            (&mut self.vouched_by_silence, other.vouched_by_silence),
        ] {
            add(sum, more);
        }
        for (why, more) in other.stuck {
            add(self.stuck.entry(why).or_default(), more);
        }
        for (ending, more) in other.endings {
            add(self.endings.entry(ending).or_default(), more);
        }
    }
}

fn run(seed: u64, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut story = Story::new()?;
    // The harness compares a node with its disk after each step. That is most
    // of the time a history takes, so some go without.
    story.mesh.unaudited = !dice.chance(30);
    story.grow(&mut dice, tally)?;
    // Sometimes an entry that others name reaches nobody any more.
    let lost = dice.chance(20).then(|| dice.below(story.made.len()));
    if let Some(lost) = lost.filter(|lost| *lost > 3) {
        story.made.remove(lost);
        story.at = (0_usize..)
            .zip(&story.made)
            .map(|(at, made)| (made.entry.header().id(), at))
            .collect();
    }
    story.catch_up(&mut dice, tally)?;

    let set: Vec<Durable> = story
        .made
        .iter()
        .map(|made| story.durable(made))
        .collect::<Outcome<_>>()?;
    let now = story.mesh.now();
    let whole = standing(&set, now);
    let mut wrong = std::mem::take(&mut story.wrong);
    let shown = story.shown_for_no_reason(&whole, tally);
    add(&mut tally.vouched_by_silence, u64::try_from(shown.len())?);
    wrong.extend(shown);

    let headers: BTreeSet<EntryId> = story
        .made
        .iter()
        .map(|made| made.entry.header().id())
        .filter(|_| dice.chance(20))
        .collect();
    let (one, partial) = (story.mesh.start("one")?, story.mesh.start("partial")?);
    story.hand_all(&mut dice, one, &BTreeSet::new())?;
    story.hand_all(&mut dice, partial, &headers)?;
    let plainly = plain(&set, now);
    let partly = plain(&story.on_disk(partial)?, now);
    for made in &story.made {
        let id = made.entry.header().id();
        let expected = whole.get(&id);
        let node = story.mesh.node(one)?.standing_of(&id);
        if node.as_ref() != expected {
            wrong.push(format!("{}: {expected:?}, and a node {node:?}", made.name));
        }
        if expected.map(Plain::of) != plainly.get(&id).copied() {
            wrong.push(format!(
                "{}: {expected:?}, plainly {:?}",
                made.name,
                plainly.get(&id)
            ));
        }
        let less = story.mesh.node(partial)?.standing_of(&id);
        if less.as_ref().map(Plain::of) != partly.get(&id).copied() {
            wrong.push(format!(
                "{}, with headers: {less:?}, plainly {:?}",
                made.name,
                partly.get(&id)
            ));
        }
        if less.is_some_and(|less| less.is_settled())
            && expected.is_none_or(|stands| {
                !matches!(
                    stands.verdict,
                    // A copy of a strict version, beside an earlier copy that
                    // this node holds as a header.
                    Verdict::Accepted | Verdict::Refused(Refusal::StaleRecordVersion)
                )
            })
        {
            wrong.push(format!(
                "{} is settled beside headers, and {expected:?}",
                made.name
            ));
        }
        if let Some(expected) = expected {
            add(tally.endings.entry(Plain::of(expected)).or_default(), 1);
        }
        add(&mut tally.entries, 1);
    }
    let mut order = set;
    dice.shuffle(&mut order);
    order.sort_by_key(|entry| entry.header().founds().is_none());
    wrong.extend(grow(&order, now).wrong);
    add(&mut tally.histories, 1);
    if wrong.is_empty() {
        return Ok(());
    }
    let listed: Vec<String> = story
        .made
        .iter()
        .map(|made| {
            let header = made.entry.header();
            let number = header.number().map(myko_entry::Sequence::get);
            format!("  {} = {} at {number:?}", made.name, header.id())
        })
        .collect();
    Err(format!("{}\n{}", listed.join("\n"), wrong.join("\n")).into())
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn a_signer_that_lacks_things_vouches_for_nothing_by_silence() -> Outcome {
    let histories = setting("MYKO_JUDGED", DEFAULT_HISTORIES);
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
        total.join(tally);
        failures.extend(failed);
    }
    println!("{total:#?}\ndisagreements {}", failures.len());
    if let Some(shortest) = failures.iter().min_by_key(|failure| failure.len()) {
        println!("{shortest}");
        return Err(format!("{} histories disagree", failures.len()).into());
    }
    if histories >= DEFAULT_HISTORIES {
        for seen in [
            total.cut_short,
            total.named,
            total.decided,
            total.finished,
            total.withdrawn,
        ] {
            assert!(seen > 0, "the histories hold too little: {total:?}");
        }
    }
    Ok(())
}
