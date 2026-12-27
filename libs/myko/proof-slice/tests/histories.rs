//! Random histories: how an entry stands depends on the entries a node
//! holds and on its clock, and on nothing else.
//!
//! Each history is a set of entries drawn at random: statements with and
//! without a start and an end, writes under them, removals that name right
//! and wrong entries, receipts, lendings and their acceptances, node-key
//! statements, level decisions with and without a majority, versions of a
//! strict record that several nodes say again, entries in a form of a later
//! build, garbage, and forks of any chain. Three nodes take the set, each in its own order, some entries as a
//! header first, with restarts, with restarts on a disk whose shelves are
//! stale, and with a clock that moves both ways. A fourth is never handed
//! the content of some entries. A fifth joins last and is handed each entry
//! once.
//!
//! Four things are checked. After every delivery, every restart and every
//! clock move, the node's answer is the standing function applied to its
//! disk. The harness does that in [`Mesh::audit`]. At the end, each node's
//! answer is the standing function applied to the whole set, which no node
//! computed and which has no order. That function shares its rules with the
//! node, so its answer is compared with [`mod@plain`], which shares nothing.
//! Then, the node that holds headers knows less than the others and never
//! says otherwise. Last, the set grows by one entry at a time in an order of
//! its own. No entry that a removal cut is shown again, and no settled answer
//! changes but for a removal or a fork, or for a later version when an earlier
//! copy of the same one is known.
//!
//! A history has two roots, and an entry under one names entries of the
//! other. A removal names one as what it removes and as the last entry it
//! leaves of a chain. A receipt names one as the head of a chain, and any
//! entry names one as the entry before it. So each root is also compared
//! with itself alone, which is the set without the entries of other roots.
//! Every entry of the root stands the same there.
//!
//! `MYKO_HISTORIES` sets how many histories run, and `MYKO_HISTORY_THREADS`
//! on how many threads. `MYKO_HISTORY_FROM` sets the number of the first. A
//! number names a history of this form of the generator alone. With
//! `MYKO_HISTORY_SHRINK` set, a history where the function and [`mod@plain`]
//! disagree is also printed as the smallest part that keeps both answers.

#![allow(clippy::panic_in_result_fn)]

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{
    Access, ActsBy, ActsFor, Authority, ChainHead, ChainId, Content, Delivery, Durable, Entry,
    EntryId, Grant, Holder, Lending, LendingAccepted, Link, ListVersion, NodeKey, Opened, Opens,
    Place, Placed, PrincipalId, PublicKey, Receipt, RecordVersion, Removal, Removed, Roles, Root,
    Scope, Sequence, Signer as _, Signs, Statement, Subject, Unverified, WallTime,
};
use myko_journal::{Journal as _, MemoryJournal, Record, Shelf};
use myko_node::{
    Awaiting, Draft, HeadReading, Lapse, LevelReading, Refusal, Standing, Verdict, standing,
};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Rewrite, Who, World, edited,
    finality::grow,
    garble, head_of, note,
    plain::{Plain, plain},
    reference, relaxed, renew,
};

/// Histories in an ordinary test run. The evidence run sets many more.
const DEFAULT_HISTORIES: u64 = 400;

/// The cast, by place in [`History::cast`]. Three voters, one node that
/// signs receipts and nothing else, two nodes that hold statements, a
/// person's node, the borrower's node and a stranger.
const VOTERS: [usize; 3] = [0, 1, 2];
const SIGNER: usize = 3;
const HOLDERS: [usize; 2] = [4, 5];
const PERSON: usize = 6;
const BORROWER: usize = 7;
const STRANGER: usize = 8;

/// The roots, by place: the owner's project and the borrower's own root.
const PROJECT: usize = 0;
const LENT: usize = 1;

/// The moments the clock is set to, the dates of receipts, and the starts
/// and ends of statements. They interleave, so every order of the three
/// occurs.
const CLOCKS: [u64; 7] = [0, 30, 70, 110, 160, 230, 1_000_000];
const RECEIPT_TIMES: [u64; 5] = [20, 60, 110, 150, 250];
const STARTS: [Option<u64>; 5] = [None, None, None, Some(40), Some(120)];
const ENDS: [Option<u64>; 4] = [None, None, Some(100), Some(200)];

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

    /// A number below `bound`, or zero when `bound` is zero.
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

/// What kind a statement is, for whoever writes under it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A grant to a node or an acts-for statement, for the holder at this
    /// place in [`HOLDERS`].
    Node(usize),
    /// A grant to the person.
    Person,
    /// A lending of the voter at this place.
    Lending(usize),
}

#[derive(Clone)]
struct Stated {
    entry: Entry,
    kind: Kind,
}

/// One entry of a history, with the key that signed it and a name for a
/// failure report.
#[derive(Clone)]
struct Made {
    name: String,
    entry: Entry,
    key: PublicKey,
    /// The root it lies under, by place.
    root: usize,
}

struct History {
    w: World,
    cast: Vec<Who>,
    /// Three nodes that end with every entry whole, one that ends with some
    /// as headers, and one that joins last.
    receivers: Vec<Who>,
    person: PrincipalId,
    borrower: PrincipalId,
    /// The branches of each chain, by signer and root. A chain forks when
    /// it has two.
    lines: BTreeMap<(usize, usize), Vec<Vec<Entry>>>,
    made: Vec<Made>,
    statements: Vec<Stated>,
    acceptances: Vec<Entry>,
    removals: Vec<(Entry, usize)>,
    /// The value of each strict version of one record, in order.
    versions: Vec<Draft>,
    written: u64,
}

impl History {
    fn new() -> Outcome<Self> {
        let receipts_only = Roles {
            signs: Signs::Receipts,
            hosts_proof_page: false,
        };
        let (mut w, listed) = World::with([
            ("a", EVERY_ROLE),
            ("b", EVERY_ROLE),
            ("c", EVERY_ROLE),
            ("d", receipts_only),
        ])?;
        let mut cast = listed.to_vec();
        for name in ["holder-1", "holder-2", "person", "borrower", "stranger"] {
            let who = w.mesh.start(name)?;
            w.join(who)?;
            cast.push(who);
        }
        let person_node = *cast.get(PERSON).ok_or("the person")?;
        let borrower_node = *cast.get(BORROWER).ok_or("the borrower")?;
        let (person, person_founding) = w
            .mesh
            .found_principal(person_node, &[(person_node, EVERY_ROLE)])?;
        let (borrower, borrower_founding) = w
            .mesh
            .found_principal(borrower_node, &[(borrower_node, EVERY_ROLE)])?;
        let mut receivers = Vec::new();
        for name in ["receiver-1", "receiver-2", "receiver-3", "headers", "late"] {
            let who = w.mesh.start(name)?;
            w.join(who)?;
            for founding in [&person_founding, &borrower_founding] {
                assert_eq!(w.mesh.deliver(who, founding)?, Verdict::Accepted);
            }
            receivers.push(who);
        }
        // The founder's chain under the project, and the borrower's chain
        // under its own root, each start with a founding.
        let mut lines = BTreeMap::new();
        let [_, project_founding] = &w.foundings;
        lines.insert((0, PROJECT), vec![vec![project_founding.clone()]]);
        lines.insert((BORROWER, LENT), vec![vec![borrower_founding]]);
        Ok(Self {
            w,
            cast,
            receivers,
            person,
            borrower,
            lines,
            made: Vec::new(),
            statements: Vec::new(),
            acceptances: Vec::new(),
            removals: Vec::new(),
            versions: Vec::new(),
            written: 0,
        })
    }

    fn who(&self, at: usize) -> Outcome<Who> {
        Ok(*self.cast.get(at).ok_or("no such member of the cast")?)
    }

    const fn root(&self, at: usize) -> Root {
        if at == PROJECT {
            self.w.project
        } else {
            Root::Principal(self.borrower)
        }
    }

    /// Signs `content` with the key of `by`, after the last entry of one
    /// branch of its chain under the root. The signer's own node checks
    /// nothing.
    fn sign(
        &mut self,
        dice: &mut Dice,
        by: usize,
        root: usize,
        content: &Content,
        name: String,
    ) -> Outcome<Entry> {
        let branches = self
            .lines
            .entry((by, root))
            .or_insert_with(|| vec![Vec::new()]);
        let chosen = dice.below(branches.len());
        // Now and then a later build writes it in a form of its own, or it is
        // garbage, or it says that it comes after an entry of the other root.
        let (edit, name): (Option<Rewrite>, _) = match dice.below(100) {
            0..=2 => (Some(renew), format!("{name}, in a later form")),
            3..=4 => (Some(garble), format!("{name}, as garbage")),
            5..=7 => {
                if let Some(before) = self.elsewhere(dice, root) {
                    return self.sign_across((by, root), &before, content, &name);
                }
                (None, name)
            }
            _ => (None, name),
        };
        self.sign_on(chosen, (by, root), content, name, edit)
    }

    /// A random entry that lies under the other root.
    fn elsewhere(&self, dice: &mut Dice, root: usize) -> Option<Entry> {
        let there: Vec<&Made> = self.made.iter().filter(|made| made.root != root).collect();
        there
            .get(dice.below(there.len()))
            .map(|made| made.entry.clone())
    }

    /// Signs `content` in a chain under one root, as the entry after `before`,
    /// which lies under the other. No branch of the chain goes on from it.
    fn sign_across(
        &mut self,
        (by, root): (usize, usize),
        before: &Entry,
        content: &Content,
        name: &str,
    ) -> Outcome<Entry> {
        let who = self.who(by)?;
        let key = self.w.mesh.key(who)?.public();
        let crossed = ChainHead {
            chain: ChainId::of(&key, &self.root(root)),
            ..head_of(before)?
        };
        let place = Place::Next(Link::after(&crossed).ok_or("the chain is full")?);
        let entry = self.w.mesh.forge_at(who, place, content)?;
        self.made.push(Made {
            name: format!("{name}, after an entry of the other root"),
            entry: entry.clone(),
            key,
            root,
        });
        Ok(entry)
    }

    /// Signs `content` at the end of one branch of a chain.
    fn sign_on(
        &mut self,
        chosen: usize,
        (by, root): (usize, usize),
        content: &Content,
        name: String,
        edit: Option<Rewrite>,
    ) -> Outcome<Entry> {
        let who = self.who(by)?;
        let key = self.w.mesh.key(who)?.public();
        let opens = Opens::Under(self.root(root));
        let branch = self
            .lines
            .get_mut(&(by, root))
            .and_then(|branches| branches.get_mut(chosen))
            .ok_or("no such branch")?;
        let place = match branch.last() {
            None => Place::First { key, opens },
            Some(last) => Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?),
        };
        let mut entry = self.w.mesh.forge_at(who, place, content)?;
        if let Some(edit) = edit {
            entry = edited(&entry, &self.w.mesh.key(who)?, edit)?;
        }
        branch.push(entry.clone());
        self.made.push(Made {
            name,
            entry: entry.clone(),
            key,
            root,
        });
        Ok(entry)
    }

    /// Starts a second or a third branch of one chain, from a random entry
    /// of its first one.
    fn fork(&mut self, dice: &mut Dice) {
        let forkable: Vec<(usize, usize)> = self
            .lines
            .iter()
            .filter(|(_, branches)| {
                branches.len() < 3 && branches.first().is_some_and(|first| first.len() > 1)
            })
            .map(|(line, _)| *line)
            .collect();
        let Ok(line) = dice.pick(&forkable) else {
            return;
        };
        if let Some(branches) = self.lines.get_mut(&line)
            && let Some(first) = branches.first()
        {
            let cut = dice.below(first.len().saturating_sub(1)).saturating_add(1);
            let branch: Vec<Entry> = first.iter().take(cut).cloned().collect();
            branches.push(branch);
        }
    }

    /// The signer of a removal signs a second entry with the removal's
    /// number, or with a number a little before it, as a copy of its disk
    /// does.
    fn fork_a_removal(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok((removal, _)) = dice.pick(&self.removals) else {
            return Ok(());
        };
        let found = self.lines.iter().find_map(|(line, branches)| {
            let (branch, at) = branches.iter().find_map(|branch| {
                Some((branch, branch.iter().position(|entry| *entry == removal)?))
            })?;
            Some((*line, branch.clone(), at, branches.len()))
        });
        let Some((line, mut branch, at, chosen)) = found.filter(|(.., taken)| *taken < 4) else {
            return Ok(());
        };
        branch.truncate(at.saturating_sub(dice.below(3)));
        let (by, root) = line;
        let owner = if root == PROJECT {
            self.w.owner
        } else {
            self.borrower
        };
        self.lines.entry(line).or_default().push(branch);
        self.written = self.written.wrapping_add(1);
        let draft = relaxed("own", "f", &self.written.to_be_bytes())?;
        let change = self.w.mesh.change(self.who(by)?, owner, draft)?;
        self.sign_on(
            chosen,
            line,
            &Content::Change(Box::new(change)),
            format!("{step}: a second entry beside a removal by {by}"),
            None,
        )?;
        Ok(())
    }

    /// A random entry of a random branch of one chain, as a removal or a
    /// receipt names it.
    fn head_in(&self, dice: &mut Dice, line: (usize, usize)) -> Option<ChainHead> {
        let branches = self.lines.get(&line)?;
        let branch = branches.get(dice.below(branches.len()))?;
        head_of(branch.get(dice.below(branch.len()))?).ok()
    }

    fn span(dice: &mut Dice) -> Outcome<(Option<WallTime>, Option<WallTime>)> {
        let start = dice.pick(&STARTS)?;
        let end = dice.pick(&ENDS)?;
        // A statement that starts after it ends is not well formed.
        let start = start.filter(|start| end.is_none_or(|end| *start <= end));
        Ok((start.map(WallTime), end.map(WallTime)))
    }

    /// A voter most times. Sometimes the node that signs receipts alone, or
    /// a holder, neither of which states anything for the owner.
    fn stater(dice: &mut Dice) -> Outcome<usize> {
        match dice.below(100) {
            0..=6 => Ok(SIGNER),
            7..=13 => dice.pick(&HOLDERS),
            _ => dice.pick(&VOTERS),
        }
    }

    fn state_for_owner(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let (not_before, not_after) = Self::span(dice)?;
        let holder = dice.below(HOLDERS.len());
        let node = self
            .w
            .mesh
            .node(self.who(*HOLDERS.get(holder).ok_or("a holder")?)?)?
            .id();
        let scope = match dice.below(3) {
            0 => Scope::Root,
            1 => Scope::Type(note()),
            _ => Scope::Subject {
                ty: note(),
                subject: Subject::Entity("x".into()),
            },
        };
        let (statement, kind, label) = match dice.below(5) {
            0 | 1 => (
                Statement::ActsFor(ActsFor {
                    node,
                    principal: self.w.owner,
                    not_before,
                    not_after,
                }),
                Kind::Node(holder),
                "acts-for",
            ),
            2 => (
                Statement::Grant(Grant {
                    holder: Holder::Principal(self.person),
                    access: Access::Write,
                    scope,
                    not_before,
                    not_after,
                }),
                Kind::Person,
                "grant to the person",
            ),
            _ => (
                Statement::Grant(Grant {
                    holder: Holder::Node(node),
                    access: Access::Write,
                    scope,
                    not_before,
                    not_after,
                }),
                Kind::Node(holder),
                "grant to a node",
            ),
        };
        let by = Self::stater(dice)?;
        let name = format!(
            "{step}: {label}, holder {holder}, {:?} to {:?}, by {by}",
            not_before.map(|time| time.0),
            not_after.map(|time| time.0)
        );
        let entry = self.sign(
            dice,
            by,
            PROJECT,
            &Content::Statement(Box::new(statement)),
            name,
        )?;
        self.statements.push(Stated { entry, kind });
        Ok(())
    }

    fn lend(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let (not_before, not_after) = Self::span(dice)?;
        let voter = dice.pick(&VOTERS)?;
        let lending = Lending {
            lender: self.w.owner,
            node: self.w.mesh.node(self.who(voter)?)?.id(),
            borrower: self.borrower,
            not_before,
            not_after,
        };
        let entry = self.sign(
            dice,
            voter,
            LENT,
            &Content::Statement(Box::new(Statement::Lending(lending))),
            format!("{step}: lending of {voter}"),
        )?;
        self.statements.push(Stated {
            entry,
            kind: Kind::Lending(voter),
        });
        Ok(())
    }

    fn accept(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let offers: Vec<EntryId> = self
            .statements
            .iter()
            .filter(|stated| matches!(stated.kind, Kind::Lending(_)))
            .map(|stated| stated.entry.header().id())
            .collect();
        let Ok(lending) = dice.pick(&offers) else {
            return Ok(());
        };
        let accepted = Statement::LendingAccepted(LendingAccepted { lending });
        let entry = self.sign(
            dice,
            BORROWER,
            LENT,
            &Content::Statement(Box::new(accepted)),
            format!("{step}: acceptance"),
        )?;
        self.acceptances.push(entry);
        Ok(())
    }

    fn state_key(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let by = match dice.below(4) {
            0 => STRANGER,
            1 => dice.pick(&VOTERS)?,
            _ => dice.pick(&HOLDERS)?,
        };
        // Most state their own key. Some state another node's id.
        let named = if dice.chance(85) { by } else { STRANGER };
        let stated = NodeKey {
            node: self.w.mesh.node(self.who(named)?)?.id(),
            key: self.w.mesh.node(self.who(by)?)?.key(),
            endpoint: None,
        };
        self.sign(
            dice,
            by,
            PROJECT,
            &Content::Statement(Box::new(Statement::NodeKey(stated))),
            format!("{step}: node key of {named} by {by}"),
        )?;
        Ok(())
    }

    fn write(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        self.written = self.written.wrapping_add(1);
        let value = self.written.to_be_bytes();
        let mut draft = relaxed(if dice.chance(70) { "x" } else { "y" }, "f", &value)?;
        if dice.chance(20) {
            draft.ty.major = 2;
        }
        if dice.chance(10) || self.statements.is_empty() {
            // A voter's own write for the owner, under no statement.
            let by = dice.pick(&VOTERS)?;
            let change = self.w.mesh.change(self.who(by)?, self.w.owner, draft)?;
            self.sign(
                dice,
                by,
                PROJECT,
                &Content::Change(Box::new(change)),
                format!("{step}: owner write by {by}"),
            )?;
            return Ok(());
        }
        let stated = dice.pick(&self.statements)?;
        let under = stated.entry.header().id();
        let (by, made_for, root, acts_by) = match stated.kind {
            Kind::Node(holder) => {
                // Sometimes the other holder, or the stranger, writes under
                // a statement that names neither.
                let by = match dice.below(20) {
                    0 => STRANGER,
                    1 => dice.pick(&HOLDERS)?,
                    _ => *HOLDERS.get(holder).ok_or("a holder")?,
                };
                (by, self.w.owner, PROJECT, ActsBy::Statement(under))
            }
            Kind::Person => (
                PERSON,
                self.person,
                PROJECT,
                // Now and then a person's write names no grant.
                if dice.chance(6) {
                    ActsBy::Designation(ListVersion::FIRST)
                } else {
                    ActsBy::Grant {
                        grant: under,
                        list: ListVersion::FIRST,
                    }
                },
            ),
            Kind::Lending(voter) => (voter, self.borrower, LENT, ActsBy::Statement(under)),
        };
        let mut change = self.w.mesh.change(self.who(by)?, made_for, draft)?;
        change.by = acts_by;
        self.sign(
            dice,
            by,
            root,
            &Content::Change(Box::new(change)),
            format!("{step}: write by {by} under {under}"),
        )?;
        Ok(())
    }

    /// A level decision, carried by a voter or by a node that holds a
    /// statement, with the votes of a majority or of one voter.
    fn raise(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let level = u32::try_from(dice.below(3))?.saturating_add(2);
        let raises = BTreeMap::from([(note().package, level)]);
        let founder = self.who(0)?;
        let (mut draft, record) = self
            .w
            .mesh
            .node(founder)?
            .draft_levels(self.w.project, &raises)?;
        let signers = if dice.chance(75) { 2 } else { 1 };
        let voters = VOTERS
            .iter()
            .take(signers)
            .map(|voter| self.who(*voter))
            .collect::<Outcome<Vec<_>>>()?;
        draft.authority =
            self.w
                .mesh
                .decide(self.w.owner, self.w.project, &draft, record, &voters)?;
        let stated = dice.pick(&self.statements)?;
        let (by, acts_by) = match stated.kind {
            Kind::Node(holder) => (
                *HOLDERS.get(holder).ok_or("a holder")?,
                ActsBy::Statement(stated.entry.header().id()),
            ),
            _ => (dice.pick(&VOTERS)?, ActsBy::Designation(ListVersion::FIRST)),
        };
        let mut change = self.w.mesh.change(self.who(by)?, self.w.owner, draft)?;
        change.by = acts_by;
        self.sign(
            dice,
            by,
            PROJECT,
            &Content::Change(Box::new(change)),
            format!("{step}: level {level} by {by} with {signers} votes"),
        )?;
        Ok(())
    }

    /// A version of a strict record: the next one, or an older one again. A
    /// voter, a holder or the person carries it, each on its own chain. Most
    /// have the votes of a majority. Some have one vote, and some name a later
    /// list. Now and then the voters break their word, and a version has
    /// another value.
    fn decide(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        self.written = self.written.wrapping_add(1);
        let fresh = relaxed("x", "f", &self.written.to_be_bytes())?;
        let version = if self.versions.is_empty() || dice.chance(45) {
            self.versions.push(fresh.clone());
            self.versions.len()
        } else {
            dice.below(self.versions.len()).saturating_add(1)
        };
        let mut draft = if dice.chance(4) {
            fresh
        } else {
            self.versions
                .get(version.saturating_sub(1))
                .ok_or("a version")?
                .clone()
        };
        let mut voters = VOTERS.to_vec();
        dice.shuffle(&mut voters);
        voters.truncate(dice.pick(&[2, 2, 2, 2, 3, 3, 1])?);
        let cast = voters
            .iter()
            .map(|voter| self.who(*voter))
            .collect::<Outcome<Vec<_>>>()?;
        let record = RecordVersion(u64::try_from(version)?);
        draft.authority =
            self.w
                .mesh
                .decide(self.w.owner, self.w.project, &draft, record, &cast)?;
        let mut list = ListVersion::FIRST;
        if dice.chance(6) {
            list = list.next().ok_or("a second list")?;
        }
        if let Authority::Strict(decision) = &mut draft.authority {
            decision.list = list;
        }
        let stated = dice.pick(&self.statements)?;
        let under = stated.entry.header().id();
        let (by, made_for, acts_by) = match stated.kind {
            Kind::Node(holder) => (
                *HOLDERS.get(holder).ok_or("a holder")?,
                self.w.owner,
                ActsBy::Statement(under),
            ),
            Kind::Person => (
                PERSON,
                self.person,
                ActsBy::Grant {
                    grant: under,
                    list: ListVersion::FIRST,
                },
            ),
            Kind::Lending(_) => (
                dice.pick(&VOTERS)?,
                self.w.owner,
                ActsBy::Designation(ListVersion::FIRST),
            ),
        };
        let mut change = self.w.mesh.change(self.who(by)?, made_for, draft)?;
        change.by = acts_by;
        self.sign(
            dice,
            by,
            PROJECT,
            &Content::Change(Box::new(change)),
            format!("{step}: version {version} by {by} with votes of {voters:?}, {list:?}"),
        )?;
        Ok(())
    }

    fn remove(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        // What is removed: a statement most times, an acceptance or an
        // earlier removal sometimes, and now and then an entry of the other
        // root, which is no statement under this one.
        let far = [PROJECT, LENT].map(|root| self.elsewhere(dice, root));
        let (target, root, by) = match (dice.below(10), far) {
            (0, _) if !self.acceptances.is_empty() => {
                (dice.pick(&self.acceptances)?, LENT, BORROWER)
            }
            (1, _) if !self.removals.is_empty() => {
                let (removal, root) = dice.pick(&self.removals)?;
                (removal, root, dice.pick(&VOTERS)?)
            }
            (2, [Some(far), _]) if dice.chance(50) => (far, PROJECT, Self::stater(dice)?),
            (2, [_, Some(far)]) => {
                let by = if dice.chance(70) {
                    BORROWER
                } else {
                    dice.pick(&VOTERS)?
                };
                (far, LENT, by)
            }
            _ => {
                let stated = dice.pick(&self.statements)?;
                match stated.kind {
                    // Any voter of the lender withdraws, not only the one lent.
                    Kind::Lending(voter) if dice.chance(50) => (stated.entry, LENT, voter),
                    Kind::Lending(_) => (stated.entry, LENT, dice.pick(&VOTERS)?),
                    Kind::Node(_) | Kind::Person => (stated.entry, PROJECT, Self::stater(dice)?),
                }
            }
        };
        let mut last = Vec::new();
        let writers = [HOLDERS.as_slice(), &[PERSON], VOTERS.as_slice()].concat();
        for writer in writers {
            if !dice.chance(65) {
                continue;
            }
            let Some(mut head) = self.head_in(dice, (writer, root)) else {
                continue;
            };
            match dice.below(100) {
                // A number the named entry does not have.
                0..=11 => {
                    head.number = Sequence::new(u64::try_from(dice.below(6))?.saturating_add(1))
                        .ok_or("a number above zero")?;
                }
                // The id of an entry of another chain.
                12..=19 => {
                    if let Ok(other) = dice.pick(&self.made) {
                        head.entry = other.entry.header().id();
                    }
                }
                // The id of an entry of the other root.
                20..=25 => {
                    if let Some(other) = self.elsewhere(dice, root) {
                        head.entry = other.header().id();
                    }
                }
                _ => {}
            }
            last.push(head);
        }
        let named: Vec<(u64, EntryId)> = last
            .iter()
            .map(|head| (head.number.get(), head.entry))
            .collect();
        let removal = Removal::new(Removed::Statement(target.header().id()), last)
            .ok_or("a removal names each chain once")?;
        let entry = self.sign(
            dice,
            by,
            root,
            &Content::Statement(Box::new(Statement::Removal(removal))),
            format!(
                "{step}: removal of {} by {by}, naming {named:?}",
                target.header().id()
            ),
        )?;
        self.removals.push((entry, root));
        Ok(())
    }

    fn receipt(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        // A holder signs no receipts, and its receipt counts for nothing.
        let by = match dice.below(20) {
            0 => dice.pick(&HOLDERS)?,
            1..=4 => SIGNER,
            _ => dice.pick(&VOTERS)?,
        };
        // Under the borrower's root its own node signs for it. A voter of the
        // lender signs there now and then, and counts for nothing.
        let root = if dice.chance(75) { PROJECT } else { LENT };
        let (by, owner) = if root == LENT && dice.chance(90) {
            (BORROWER, self.borrower)
        } else {
            (by, self.w.owner)
        };
        let mut heads = Vec::new();
        let writers = [HOLDERS.as_slice(), &[PERSON], VOTERS.as_slice()].concat();
        for writer in writers {
            if writer != by
                && dice.chance(70)
                && let Some(mut head) = self.head_in(dice, (writer, root))
            {
                // The id of an entry of the other root, which covers nothing.
                if dice.chance(6)
                    && let Some(other) = self.elsewhere(dice, root)
                {
                    head.entry = other.header().id();
                }
                heads.push(head);
            }
        }
        // Some signers know every removal under the root, some know a few, and
        // some name an entry that is no removal.
        let share = dice.pick(&[0, 0, 50, 100, 100])?;
        let mut known: Vec<EntryId> = self
            .removals
            .iter()
            .filter(|(_, under)| *under == root)
            .map(|(removal, _)| removal.header().id())
            .collect();
        known.retain(|_| dice.chance(share));
        if dice.chance(5)
            && let Ok(other) = dice.pick(&self.made)
        {
            known.push(other.entry.header().id());
        }
        let time = dice.pick(&RECEIPT_TIMES)?;
        let named: Vec<(u64, EntryId)> = heads
            .iter()
            .map(|head| (head.number.get(), head.entry))
            .collect();
        let receipt = Receipt::new(
            owner,
            ListVersion::FIRST,
            self.w.mesh.node(self.who(by)?)?.id(),
            heads,
            WallTime(time),
        )
        .ok_or("a receipt names each chain once")?
        .naming(known.clone());
        self.sign(
            dice,
            by,
            root,
            &Content::Receipt(receipt),
            format!("{step}: receipt at {time} by {by}, naming {named:?}, knowing {known:?}"),
        )?;
        Ok(())
    }

    fn grow(&mut self, dice: &mut Dice, size: usize) -> Outcome {
        for step in 0..size {
            if dice.chance(12) {
                self.fork(dice);
            }
            match dice.below(100) {
                _ if self.statements.is_empty() => self.state_for_owner(dice, step)?,
                0..=17 => self.state_for_owner(dice, step)?,
                18..=22 => self.lend(dice, step)?,
                23..=27 => self.accept(dice, step)?,
                28..=30 => self.state_key(dice, step)?,
                31..=33 => self.raise(dice, step)?,
                34..=52 => self.write(dice, step)?,
                53..=61 => self.decide(dice, step)?,
                62..=79 => {
                    self.remove(dice, step)?;
                    if dice.chance(35) {
                        self.fork_a_removal(dice, step)?;
                    }
                }
                _ => self.receipt(dice, step)?,
            }
        }
        Ok(())
    }
}

/// What one run counted.
#[derive(Default, Clone)]
struct Tally {
    histories: u64,
    deliveries: u64,
    restarts: u64,
    stale_restarts: u64,
    clock_moves: u64,
    forked_histories: u64,
    /// Histories whose set was grown one entry at a time.
    grown: u64,
    /// How often a settled answer changed there, by what arrived.
    changed: BTreeMap<&'static str, u64>,
    /// Histories where the node that holds headers lacks the content of
    /// changes alone.
    only_changes_withheld: u64,
    /// Entries final beside a missing content, and shown by a full holder.
    final_beside_headers: u64,
    /// Entries for now beside a missing content, and final for a full
    /// holder.
    less_sure_beside_headers: u64,
    /// Entries that a voter's receipt covers beside a missing content, by
    /// whether a full holder shows them.
    covered_and_shown: u64,
    covered_and_withdrawn: u64,
    /// How the entries stood at the end, by the name of the answer.
    endings: BTreeMap<&'static str, u64>,
}

impl Tally {
    fn count(&mut self, ending: &'static str) {
        let seen = self.endings.entry(ending).or_default();
        *seen = seen.saturating_add(1);
    }

    fn changed(&mut self, changed: &BTreeMap<&'static str, u64>) {
        for (why, seen) in changed {
            let total = self.changed.entry(why).or_default();
            *total = total.saturating_add(*seen);
        }
    }

    fn add(&mut self, other: &Self) {
        self.changed(&other.changed);
        self.histories = self.histories.saturating_add(other.histories);
        self.deliveries = self.deliveries.saturating_add(other.deliveries);
        self.restarts = self.restarts.saturating_add(other.restarts);
        self.stale_restarts = self.stale_restarts.saturating_add(other.stale_restarts);
        self.clock_moves = self.clock_moves.saturating_add(other.clock_moves);
        self.forked_histories = self.forked_histories.saturating_add(other.forked_histories);
        self.grown = self.grown.saturating_add(other.grown);
        self.only_changes_withheld = self
            .only_changes_withheld
            .saturating_add(other.only_changes_withheld);
        self.final_beside_headers = self
            .final_beside_headers
            .saturating_add(other.final_beside_headers);
        self.less_sure_beside_headers = self
            .less_sure_beside_headers
            .saturating_add(other.less_sure_beside_headers);
        self.covered_and_shown = self
            .covered_and_shown
            .saturating_add(other.covered_and_shown);
        self.covered_and_withdrawn = self
            .covered_and_withdrawn
            .saturating_add(other.covered_and_withdrawn);
        for (ending, seen) in &other.endings {
            let total = self.endings.entry(ending).or_default();
            *total = total.saturating_add(*seen);
        }
    }
}

const fn ending(standing: &Standing) -> &'static str {
    match &standing.verdict {
        Verdict::Accepted if standing.provisional => "accepted for now",
        Verdict::Accepted => "accepted",
        Verdict::Withheld => "withheld",
        Verdict::Duplicate => "duplicate",
        Verdict::Pending(Awaiting::Reader(_)) => "in a later form",
        Verdict::Pending(_) => "waiting",
        Verdict::Unjudged(_) => "not judged by this build",
        Verdict::Held => "held past a fork",
        Verdict::Forked(_) => "forked",
        Verdict::NotInForce(Lapse::Expired { .. }) => "expired",
        Verdict::NotInForce(Lapse::NotYet { .. }) => "not yet started",
        Verdict::NotInForce(Lapse::SetAside { .. }) => "under a statement set aside",
        Verdict::NotInForce(Lapse::Removed { .. }) => "removed",
        Verdict::NotInForce(Lapse::KeyForked { .. }) => "after a fork of a session key",
        Verdict::Refused(Refusal::StaleRecordVersion) => "replaced by a later version",
        Verdict::Refused(Refusal::Malformed(_)) => "garbage",
        Verdict::Refused(_) => "refused",
        Verdict::NotCopied(_) => "not copied",
    }
}

/// The shelf and the form of each entry on a node's disk.
fn disk(w: &World, at: Who, entries: &[Made]) -> Outcome<Vec<Option<(Shelf, bool)>>> {
    entries
        .iter()
        .map(|made| {
            let record = w
                .mesh
                .node(at)?
                .journal()
                .entry(&made.entry.header().id())?;
            Ok(record.map(|record| (record.shelf, matches!(record.delivery(), Delivery::Full(_)))))
        })
        .collect()
}

/// Starts the node again on a disk where some shelves are stale: each is a
/// shelf the entry could have lain on earlier. A journal stores a batch
/// whole or not at all, so a correct node leaves no such disk. A node that
/// opens must not depend on that.
///
/// An entry lies on the accepted shelf only after every entry before it in
/// its chain is stored, and a node opens by that. So only an entry that is
/// held now is moved back to the accepted shelf here.
fn restart_stale(w: &mut World, at: Who, dice: &mut Dice) -> Outcome {
    let mut stale: MemoryJournal = w.mesh.snapshot(at)?;
    let records: Vec<Record> = stale.records().cloned().collect();
    let mut wrong = Vec::new();
    for _ in 0..3 {
        if let Ok(record) = dice.pick(&records) {
            let shelf = match (record.shelf, dice.below(2)) {
                (Shelf::Held, 0) => Shelf::Accepted,
                (Shelf::Held | Shelf::Accepted, _) => Shelf::Quarantined,
                (Shelf::Quarantined, _) => Shelf::Held,
            };
            wrong.push(Record::new(record.durable().clone(), shelf));
        }
    }
    stale.commit(wrong)?;
    w.mesh.roll_back(at, stale)
}

fn durable(made: &Made) -> Outcome<Durable> {
    placed(made, Delivery::Full(made.entry.clone()))
}

fn header(made: &Made) -> Outcome<Durable> {
    placed(made, Delivery::Withheld(made.entry.header().clone()))
}

fn placed(made: &Made, delivery: Delivery) -> Outcome<Durable> {
    let verified = Unverified::from(delivery)
        .verify(&made.key)
        .map_err(|unsound| format!("{}: {unsound:?}", made.name))?;
    match verified.placed() {
        Placed::Durable(durable) => Ok(durable),
        Placed::Transient(_) => Err("a history holds no transient entry".into()),
    }
}

/// One node takes `entries` in its own order until it keeps nothing new.
///
/// It is handed the entries in `headers` without their content each time.
fn deliver(
    w: &mut World,
    at: Who,
    entries: &[Made],
    headers: &BTreeSet<EntryId>,
    dice: &mut Dice,
    tally: &mut Tally,
) -> Outcome {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    if dice.chance(60) {
        dice.shuffle(&mut order);
    } else {
        // Nearly the order the entries were written in.
        for _ in 0..entries.len() / 3 {
            let (one, other) = (dice.below(entries.len()), dice.below(entries.len()));
            order.swap(one, other);
        }
    }
    w.mesh.set_now(dice.pick(&CLOCKS)?);
    w.mesh.expire(at)?;
    for pass in 0_u32.. {
        // The first two passes are rough. Every later one hands over
        // every entry whole, until one changes nothing.
        let rough = pass < 2;
        let before = disk(w, at, entries)?;
        for index in &order {
            let made = entries.get(*index).ok_or("no such entry")?;
            if headers.contains(&made.entry.header().id()) || pass == 0 && dice.chance(10) {
                w.mesh.deliver_header(at, &made.entry)?;
            } else {
                w.mesh.deliver(at, &made.entry)?;
            }
            tally.deliveries = tally.deliveries.saturating_add(1);
            if rough && dice.chance(6) {
                w.mesh.restart(at)?;
                tally.restarts = tally.restarts.saturating_add(1);
            }
            if rough && dice.chance(4) {
                restart_stale(w, at, dice)?;
                tally.stale_restarts = tally.stale_restarts.saturating_add(1);
            }
            if rough && dice.chance(10) {
                w.mesh.set_now(dice.pick(&CLOCKS)?);
                w.mesh.expire(at)?;
                tally.clock_moves = tally.clock_moves.saturating_add(1);
            }
        }
        if !rough && before == disk(w, at, entries)? {
            break;
        }
        dice.shuffle(&mut order);
    }
    Ok(())
}

/// A node that joins late takes each entry once. The entries of one chain
/// come in their order, as a sender hands them over, and the chains
/// interleave at random. Nothing is handed over twice.
fn join_late(w: &mut World, at: Who, entries: &[Made], dice: &mut Dice) -> Outcome {
    let mut chains: BTreeMap<ChainId, Vec<&Made>> = BTreeMap::new();
    for made in entries {
        chains
            .entry(made.entry.header().chain())
            .or_default()
            .push(made);
    }
    let mut waiting: Vec<Vec<&Made>> = chains
        .into_values()
        .map(|mut line| {
            line.sort_by_key(|made| Reverse(made.entry.header().number()));
            line
        })
        .collect();
    while !waiting.is_empty() {
        let chosen = dice.below(waiting.len());
        match waiting.get_mut(chosen).and_then(Vec::pop) {
            Some(made) => {
                w.mesh.deliver(at, &made.entry)?;
            }
            None => {
                waiting.swap_remove(chosen);
            }
        }
    }
    Ok(())
}

/// The entries whose content one node is never handed, and whether they are
/// changes alone.
fn withhold(dice: &mut Dice, entries: &[Made]) -> (BTreeSet<EntryId>, bool) {
    let (percent, only_changes) = match dice.below(4) {
        0 => (100, false),
        1 => (15, false),
        2 => (40, false),
        _ => (50, true),
    };
    let headers = entries
        .iter()
        .filter(|made| {
            !only_changes || matches!(made.entry.open(), Ok(Opened::Content(Content::Change(_))))
        })
        .filter(|_| dice.chance(percent))
        .map(|made| made.entry.header().id())
        .collect();
    (headers, only_changes)
}

/// What a node that holds some entries as headers says against what a node
/// that holds them whole says. It may know less. It may not say otherwise.
fn contradictions(
    w: &World,
    (partial, whole): (Who, Who),
    entries: &[Made],
    headers: &BTreeSet<EntryId>,
    only_changes: bool,
    tally: &mut Tally,
) -> Outcome<Vec<String>> {
    let mut found = Vec::new();
    for made in entries {
        let id = made.entry.header().id();
        let (less, more) = (
            w.mesh.node(partial)?.standing_of(&id)?,
            w.mesh.node(whole)?.standing_of(&id)?,
        );
        let (Some(less), Some(more)) = (&less, &more) else {
            if less != more {
                found.push(format!("{}: {less:?} and {more:?}", made.name));
            }
            continue;
        };
        // A full holder may know a later version, or an earlier copy of this
        // one, that the other holds as a header.
        let replaced = more.verdict == Verdict::Refused(Refusal::StaleRecordVersion);
        let shown = more.verdict == Verdict::Accepted || replaced;
        let is_final = less.is_settled();
        let judged = |standing: &Standing| {
            matches!(
                Plain::of(standing),
                Plain::Held | Plain::ForNow | Plain::Final
            )
        };
        let agrees =
            // A place in a chain is never taken back.
            (!less.in_chain || more.in_chain)
            // What is final stays shown.
            && (!is_final || shown)
            // It says which entry it lacks wherever that could matter.
            && (less.lacks.is_some()
                || headers.contains(&id)
                || !judged(less)
                || replaced
                || Plain::of(less) == Plain::of(more))
            // What is refused for good is refused.
            && (!matches!(&less.verdict, Verdict::Refused(_)) || less.verdict == more.verdict)
            // Changes say nothing of other entries, but for a later version.
            && (!only_changes
                || replaced
                || headers.contains(&id)
                || less.lacks.is_some()
                || less.verdict == more.verdict
                    && less.in_chain == more.in_chain
                    && (less.provisional || !more.provisional));
        if !agrees {
            found.push(format!("{}: {less:?} and {more:?}", made.name));
        }
        if is_final {
            tally.final_beside_headers = tally.final_beside_headers.saturating_add(1);
        } else if less.provisional && shown && !more.provisional {
            tally.less_sure_beside_headers = tally.less_sure_beside_headers.saturating_add(1);
        } else if Plain::of(less) == Plain::Covered {
            let counted = if shown {
                &mut tally.covered_and_shown
            } else {
                &mut tally.covered_and_withdrawn
            };
            *counted = counted.saturating_add(1);
        }
        // Forks are read from headers.
        let chain = made.entry.header().chain();
        let less = w.mesh.node(partial)?.head(&chain)?;
        let more = w.mesh.node(whole)?.head(&chain)?;
        let fork = |head: &HeadReading| match head {
            HeadReading::Forked(fork) => Some(fork.number),
            _ => None,
        };
        if less != HeadReading::Unknown && fork(&less) != fork(&more) {
            found.push(format!("{}: {less:?} and {more:?}", made.name));
        }
    }
    let level = |at: Who| -> Outcome<Option<u32>> {
        let held = reference::held(w.mesh.node(at)?.journal())?;
        Ok(reference::level(&held, &w.project, &note().package))
    };
    if level(partial)? > level(whole)? {
        found.push("a level that a full holder does not know".to_owned());
    }
    Ok(found)
}

/// Fails unless the node reads the level that its entries give.
fn check_level(w: &World, at: Who) -> Outcome {
    let node = w.mesh.node(at)?;
    let held = reference::held(node.journal())?;
    let expected = reference::level(&held, &w.project, &note().package);
    let read = match node.level(&w.project, &note().package) {
        LevelReading::At(level) | LevelReading::Held { root: level, .. } => Some(level),
        LevelReading::NotLinked { root } => Some(root),
        LevelReading::Unrecorded | LevelReading::Stopped => None,
    };
    if read == expected {
        Ok(())
    } else {
        Err(format!("the level is {expected:?}, and the node reads {read:?}").into())
    }
}

/// Every entry of a history whole, with the foundings that each node was
/// handed before it began.
fn whole_set(w: &World, holder: Who, entries: &[Made]) -> Outcome<Vec<Durable>> {
    let mut set: Vec<Durable> = entries.iter().map(durable).collect::<Outcome<_>>()?;
    let generated: BTreeSet<EntryId> = entries
        .iter()
        .map(|made| made.entry.header().id())
        .collect();
    for record in w.mesh.node(holder)?.journal().records() {
        if !generated.contains(&record.header().id()) {
            set.push(record.durable().clone());
        }
    }
    Ok(set)
}

/// Where an entry stands otherwise in `set` than beside its own root alone,
/// or where the plain rule answers otherwise there.
///
/// Its own root alone is the set without the entries of other roots. A
/// founding stays, since a root names its owner, a lender and a person by
/// theirs. The plain forms are compared. An entry that names a statement of
/// another root is refused where that is held and waits where it is not, and
/// neither is shown.
fn apart(set: &[Durable], now: WallTime) -> Vec<String> {
    let roots: BTreeMap<ChainId, Root> = set
        .iter()
        .filter_map(|durable| Some((durable.header().chain(), durable.header().opening()?.1)))
        .collect();
    let under = |durable: &Durable, root: Root| roots.get(&durable.header().chain()) == Some(&root);
    let together = standing(set.iter(), now);
    let mut failures = Vec::new();
    for root in roots.values().copied().collect::<BTreeSet<Root>>() {
        let alone: Vec<Durable> = set
            .iter()
            .filter(|durable| under(durable, root) || durable.header().founds().is_some())
            .cloned()
            .collect();
        let stands = standing(alone.iter(), now);
        for id in alone
            .iter()
            .filter(|durable| under(durable, root))
            .map(|durable| durable.header().id())
        {
            let (beside, apart) = (
                together.get(&id).map(Plain::of),
                stands.get(&id).map(Plain::of),
            );
            if beside != apart {
                failures.push(format!(
                    "{id}: {beside:?} beside other roots, and {apart:?} without them"
                ));
            }
        }
        for (id, (plainly, function)) in disagreed(&alone, now) {
            failures.push(format!(
                "{id}, without other roots: plainly {plainly:?}, and the function {function:?}"
            ));
        }
    }
    failures
}

/// Where a node that holds every entry whole answers anything but the
/// standing function, or the function anything but its plain form.
fn against_the_functions(
    w: &World,
    whole: [Who; 4],
    entries: &[Made],
    tally: &mut Tally,
) -> Outcome<Vec<String>> {
    let [first, ..] = whole;
    let mut failures = Vec::new();
    // The standing function, on the whole set. No node computed it, and
    // it has no order.
    let set = whole_set(w, first, entries)?;
    let expected = standing(set.iter(), w.mesh.now());
    let plainly = plain(set.iter(), w.mesh.now());
    failures.extend(apart(&set, w.mesh.now()));
    for made in entries {
        let id = made.entry.header().id();
        // The function leaves out an entry of a chain whose first entry is
        // not in the set. No node can keep one: it has no key to check.
        let reference = expected.get(&id);
        for (place, receiver) in whole.iter().enumerate() {
            let node = w.mesh.node(*receiver)?.standing_of(&id)?;
            // A node keeps every entry it can place, and no entry with a
            // broken link.
            let agrees = match (&node, reference) {
                (Some(node), Some(reference)) => node == reference,
                (None, Some(reference)) => {
                    reference.verdict == Verdict::Refused(Refusal::BrokenLink)
                }
                (node, None) => node.is_none(),
            };
            if !agrees {
                failures.push(format!(
                    "{}\n    the whole set: {reference:?}\n    receiver {place}: {node:?}",
                    made.name
                ));
            }
        }
        if reference.map(Plain::of) != plainly.get(&id).copied() {
            failures.push(format!(
                "{}\n    plainly: {:?}\n    the function: {reference:?}",
                made.name,
                plainly.get(&id)
            ));
        }
        if let Some(reference) = reference {
            tally.count(ending(reference));
        }
    }
    Ok(failures)
}

/// What `node` holds, for a set that grows by one entry at a time: the entries
/// no history made, some of the others as headers, and then all of them.
fn one_by_one(w: &World, node: Who, entries: &[Made], dice: &mut Dice) -> Outcome<Vec<Durable>> {
    let mut arrivals = Vec::new();
    for record in w.mesh.node(node)?.journal().records() {
        let id = record.header().id();
        if entries.iter().all(|made| made.entry.header().id() != id) {
            arrivals.push(record.durable().clone());
        }
    }
    let mut order = entries.to_vec();
    dice.shuffle(&mut order);
    for made in &order {
        if dice.chance(30) {
            arrivals.push(header(made)?);
        }
    }
    dice.shuffle(&mut order);
    for made in &order {
        arrivals.push(durable(made)?);
    }
    Ok(arrivals)
}

/// The entries of `set` that the standing function and its plain form answer
/// differently for, each with both answers.
fn disagreed(set: &[Durable], now: WallTime) -> BTreeMap<EntryId, (Option<Plain>, Plain)> {
    let plainly = plain(set.iter(), now);
    standing(set.iter(), now)
        .iter()
        .map(|(id, standing)| (*id, (plainly.get(id).copied(), Plain::of(standing))))
        .filter(|(_, (plainly, function))| *plainly != Some(*function))
        .collect()
}

/// The smallest part of `set` that keeps the two answers `pair` about `about`.
/// An entry held as a header is held whole where that keeps them too.
fn shrink(
    mut set: Vec<Durable>,
    now: WallTime,
    about: EntryId,
    pair: (Option<Plain>, Plain),
    entries: &[Made],
) -> Outcome<Vec<Durable>> {
    let keeps = |set: &[Durable]| disagreed(set, now).get(&about) == Some(&pair);
    loop {
        let before = set.clone();
        let mut at = 0;
        while at < set.len() {
            let mut less = set.clone();
            less.remove(at);
            if keeps(&less) {
                set = less;
            } else {
                at = at.saturating_add(1);
            }
        }
        for at in 0..set.len() {
            let held = set.get(at).ok_or("an entry")?;
            let id = held.header().id();
            let made = entries.iter().find(|made| made.entry.header().id() == id);
            if let (Delivery::Withheld(_), Some(made)) = (held.delivery(), made) {
                let mut whole = set.clone();
                *whole.get_mut(at).ok_or("an entry")? = durable(made)?;
                if keeps(&whole) {
                    set = whole;
                }
            }
        }
        if set == before {
            return Ok(set);
        }
    }
}

/// Prints, for each entry of `set` that the standing function and its plain
/// form answer differently for, the smallest part of `set` that keeps both
/// answers.
fn print_shrunk(label: &str, set: &[Durable], now: WallTime, entries: &[Made]) -> Outcome {
    for (about, pair) in disagreed(set, now) {
        println!("shrunk, {label}, clock {}, about {about}: {pair:?}", now.0);
        for durable in shrink(set.to_vec(), now, about, pair, entries)? {
            let header = durable.header();
            let name = entries
                .iter()
                .find(|made| made.entry.header().id() == header.id())
                .map_or("a founding", |made| made.name.as_str());
            let form = match durable.delivery() {
                Delivery::Full(_) => "whole",
                Delivery::Withheld(_) => "header",
            };
            println!(
                "  {form}: {name} = {} at {:?} of {}",
                header.id(),
                header.number().map(Sequence::get),
                header.chain()
            );
        }
    }
    Ok(())
}

/// Runs one history. An error names what disagreed.
fn run(seed: u64, size: usize, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(seed);
    let mut history = History::new()?;
    history.grow(&mut dice, size)?;
    if history.lines.values().any(|branches| branches.len() > 1) {
        tally.forked_histories = tally.forked_histories.saturating_add(1);
    }

    // Now and then no node is handed one or two of the entries, so what
    // names them names something missing.
    let mut entries = history.made.clone();
    if dice.chance(25) {
        for _ in 0..dice.below(2).saturating_add(1) {
            if entries.len() > 1 {
                entries.remove(dice.below(entries.len()));
            }
        }
    }
    let mut w = history.w;
    let [one, two, three, partial, late] = history.receivers.as_slice() else {
        return Err("five receivers".into());
    };
    let whole = [*one, *two, *three, *late];
    for receiver in [one, two, three] {
        deliver(
            &mut w,
            *receiver,
            &entries,
            &BTreeSet::new(),
            &mut dice,
            tally,
        )?;
    }
    let (headers, only_changes) = withhold(&mut dice, &entries);
    deliver(&mut w, *partial, &entries, &headers, &mut dice, tally)?;
    join_late(&mut w, *late, &entries, &mut dice)?;
    if only_changes {
        tally.only_changes_withheld = tally.only_changes_withheld.saturating_add(1);
    }

    // One last moment, the same for every node.
    w.mesh.set_now(dice.pick(&CLOCKS)?);
    for receiver in &history.receivers {
        w.mesh.expire(*receiver)?;
        check_level(&w, *receiver)?;
    }
    let mut failures = contradictions(
        &w,
        (*partial, *one),
        &entries,
        &headers,
        only_changes,
        tally,
    )?;
    let on_disk = w.mesh.snapshot(*partial)?;
    let disk: Vec<Durable> = on_disk.records().map(Record::durable).cloned().collect();
    failures.extend(apart(&disk, w.mesh.now()));
    let expected = plain(disk.iter(), w.mesh.now());
    for (id, expected) in expected {
        let node = w.mesh.node(*partial)?.standing_of(&id)?;
        if node.as_ref().map(Plain::of) != Some(expected) {
            failures.push(format!("{id}: plainly {expected:?}, with headers {node:?}"));
        }
    }

    failures.extend(against_the_functions(&w, whole, &entries, tally)?);
    if dice.chance(50) {
        let arrivals = one_by_one(&w, *one, &entries, &mut dice)?;
        let grown = grow(&arrivals, w.mesh.now(), &[]);
        failures.extend(grown.wrong);
        tally.changed(&grown.changed);
        tally.grown = tally.grown.saturating_add(1);
    }
    tally.histories = tally.histories.saturating_add(1);
    if failures.is_empty() {
        return Ok(());
    }
    if std::env::var_os("MYKO_HISTORY_SHRINK").is_some() {
        for (label, set) in [
            ("the whole set", whole_set(&w, *one, &entries)?),
            ("the disk with headers", disk),
        ] {
            print_shrunk(label, &set, w.mesh.now(), &entries)?;
        }
    }
    let listed: Vec<String> = entries
        .iter()
        .map(|made| {
            format!(
                "  {} = {} at {:?}",
                made.name,
                made.entry.header().id(),
                made.entry.header().number().map(Sequence::get)
            )
        })
        .collect();
    Err(format!(
        "seed {seed}, size {size}\n{}\n{}",
        listed.join("\n"),
        failures.join("\n")
    )
    .into())
}

/// Runs the histories numbered `from` up to `to`, and gives what it counted
/// with every failure.
fn span_of_histories(from: u64, to: u64) -> (Tally, Vec<String>) {
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for number in from..to {
        let size = [5, 9, 14, 20, 28]
            .get(usize::try_from(number % 5).unwrap_or(0))
            .copied()
            .unwrap_or(14);
        let seed = number.wrapping_mul(7919).wrapping_add(17);
        if let Err(failure) = run(seed, size, &mut tally) {
            failures.push(format!(
                "history {number}, seed {seed}, size {size}\n{failure}"
            ));
        }
    }
    (tally, failures)
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn every_node_stands_where_the_standing_function_puts_the_whole_set() -> Outcome {
    let histories = setting("MYKO_HISTORIES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    // The number of the first history, to run one again by its number.
    let first = setting("MYKO_HISTORY_FROM", 0);
    let share = histories.div_ceil(threads);
    let mut workers = Vec::new();
    for thread in 0..threads {
        let from = thread.saturating_mul(share).min(histories);
        let to = from.saturating_add(share).min(histories);
        let (from, to) = (first.saturating_add(from), first.saturating_add(to));
        workers.push(std::thread::spawn(move || span_of_histories(from, to)));
    }
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker stopped")?;
        tally.add(&counted);
        failures.extend(failed);
    }
    println!(
        "histories {}, with a fork {}, deliveries {}, restarts {}, restarts on a stale disk {}, \
         clock moves {}, grown one by one {}, disagreements {}\nbeside headers: changes alone withheld in {}, final {}, \
         for now where a full holder is sure {}, covered and naming what it lacks {}, of which \
         withdrawn for a full holder {}",
        tally.histories,
        tally.forked_histories,
        tally.deliveries,
        tally.restarts,
        tally.stale_restarts,
        tally.clock_moves,
        tally.grown,
        failures.len(),
        tally.only_changes_withheld,
        tally.final_beside_headers,
        tally.less_sure_beside_headers,
        tally
            .covered_and_shown
            .saturating_add(tally.covered_and_withdrawn),
        tally.covered_and_withdrawn
    );
    for (ending, seen) in &tally.endings {
        println!("  {ending}: {seen}");
    }
    println!("settled answers that changed: {:?}", tally.changed);
    for failure in &failures {
        println!("{}", failure.lines().next().unwrap_or_default());
    }
    if let Some(first) = failures.iter().min_by_key(|failure| failure.len()) {
        println!("{first}");
        return Err(format!("{} histories disagree", failures.len()).into());
    }
    assert_eq!(tally.histories, histories);
    // The histories reach every answer the rules can give.
    if histories >= DEFAULT_HISTORIES {
        for reached in [
            "accepted",
            "accepted for now",
            "waiting",
            "held past a fork",
            "forked",
            "expired",
            "not yet started",
            "under a statement set aside",
            "removed",
            "refused",
            "replaced by a later version",
            "garbage",
            "in a later form",
            "not judged by this build",
        ] {
            assert!(
                tally.endings.get(reached).copied().unwrap_or(0) > 0,
                "no entry ended as {reached}"
            );
        }
    }
    Ok(())
}
