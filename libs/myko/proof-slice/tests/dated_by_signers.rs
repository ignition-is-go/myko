//! Random histories of what dates a write when signers fork.
//!
//! A guest writes under a grant with an end, and every clock is past it. So a
//! write stands only for a receipt dated in time. Three voters and two signers
//! with no vote sign receipts, which name the writes and one another, and any
//! of their chains may fork.
//!
//! Each history is compared with [`mod@plain`] whole, and at a node that takes
//! it in some order, some of it first as headers, with restarts. Then the set
//! grows by one entry at a time. A signer with no vote that forks its chain
//! expires no write whose receipt a voter had named.
//!
//! `MYKO_DATED` sets how many histories run, and `MYKO_HISTORY_FROM` the first.

#![allow(clippy::panic_in_result_fn)]

use std::collections::BTreeMap;

use myko_entry::{
    Access, ActsBy, Content, DecisionId, Delivery, Durable, Entry, EntryId, Grant, Holder, Link,
    Opens, Place, Placed, Receipt, Roles, Root, Scope, Signer as _, Signs, Statement, Unverified,
    WallTime,
};
use myko_node::{Lapse, Standing, Verdict, standing};
use myko_proof_slice::{
    EVERY_ROLE, Mesh, Outcome, Who, head_of, note,
    plain::{Plain, plain},
    relaxed,
};

const DEFAULT_HISTORIES: u64 = 500;
const END: u64 = 100;
/// Two of the three voters. The other one founds and grants as well.
const VOTERS: [usize; 2] = [1, 2];
const SIGNERS: [usize; 2] = [3, 4];
const GUEST: usize = 5;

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

struct Made {
    by: usize,
    entry: Entry,
    content: Content,
    before: Option<EntryId>,
}

#[derive(Debug, Default)]
struct Tally {
    histories: u64,
    dated: u64,
    expired: u64,
    /// The steps at which a fork by a signer with no vote took a write back.
    expired_by_a_fork: u64,
    /// The steps at which a voter's word kept one from doing so.
    kept_by_a_voter: u64,
    /// The steps at which a write expired only until the rest of the forked
    /// chain came, which a voter had named.
    expired_for_now: u64,
}

struct Story {
    mesh: Mesh,
    cast: Vec<Who>,
    root: Root,
    lines: BTreeMap<usize, Vec<Vec<Entry>>>,
    made: Vec<Made>,
}

impl Story {
    fn new(dice: &mut Dice) -> Outcome<Self> {
        let receipts = Roles {
            signs: Signs::Receipts,
            hosts_proof_page: false,
        };
        let mut mesh = Mesh::new();
        let cast: Vec<Who> = (0..6)
            .map(|at| mesh.start(&format!("cast-{at}")))
            .collect::<Outcome<_>>()?;
        let [founder, v0, v1, s0, s1, guest] = cast[..] else {
            return Err("a cast of six".into());
        };
        let (owner, founding) = mesh.found_principal(
            founder,
            &[
                (founder, EVERY_ROLE),
                (v0, EVERY_ROLE),
                (v1, EVERY_ROLE),
                (s0, receipts),
                (s1, receipts),
            ],
        )?;
        let root = Root::Principal(owner);
        let mut story = Self {
            cast,
            root,
            lines: BTreeMap::from([(0, vec![vec![founding.clone()]])]),
            made: Vec::new(),
            mesh,
        };
        story.keep(0, founding)?;
        let grant = Statement::Grant(Grant {
            holder: Holder::Node(story.mesh.node(guest)?.id()),
            access: Access::Write,
            scope: Scope::Type(note()),
            not_before: None,
            not_after: Some(WallTime(END)),
        });
        let grant = story.sign(dice, 0, &Content::Statement(Box::new(grant)), 0)?;
        for _ in 0..2 {
            let mut change = story
                .mesh
                .change(guest, owner, relaxed("note", "title", b"1")?)?;
            change.by = ActsBy::Statement(grant);
            story.sign(dice, GUEST, &Content::Change(Box::new(change)), 0)?;
        }
        for _ in 0..dice.below(12).saturating_add(4) {
            let by = dice.pick(&[0, 1, 2, 3, 4, 3, 4]).ok_or("a signer")?;
            let mut heads = Vec::new();
            for of in [&[GUEST][..], &VOTERS, &SIGNERS].concat() {
                if of != by
                    && dice.chance(55)
                    && let Some(branch) = story.lines.get(&of).and_then(|line| dice.pick(line))
                    && let Some(entry) = dice.pick(&branch)
                {
                    heads.push(head_of(&entry)?);
                }
            }
            let time = WallTime(dice.pick(&[50, 50, 150]).ok_or("a time")?);
            let node = story.mesh.node(story.who(by)?)?.id();
            let receipt = Receipt::new(owner, DecisionId::founding(&owner), node, heads, time)
                .ok_or("each chain once")?;
            story.sign(dice, by, &Content::Receipt(receipt), 25)?;
        }
        Ok(story)
    }

    fn who(&self, at: usize) -> Outcome<Who> {
        Ok(*self.cast.get(at).ok_or("no such member of the cast")?)
    }

    fn keep(&mut self, by: usize, entry: Entry) -> Outcome {
        let myko_entry::Opened::Content(content) = entry.open()? else {
            return Err("a kind this build reads".into());
        };
        let before = match &entry.header().fields().place {
            Place::Next(link) => Some(link.previous()),
            Place::First { .. } | Place::Transient { .. } => None,
        };
        self.made.push(Made {
            by,
            entry,
            content,
            before,
        });
        Ok(())
    }

    fn sign(
        &mut self,
        dice: &mut Dice,
        by: usize,
        content: &Content,
        forks: usize,
    ) -> Outcome<EntryId> {
        let who = self.who(by)?;
        let key = self.mesh.key(who)?.public();
        let branches = self.lines.entry(by).or_insert_with(|| vec![Vec::new()]);
        let first = branches.first().ok_or("a branch")?.clone();
        if first.len() > 1 && branches.len() < 3 && dice.chance(forks) {
            let cut = dice.below(first.len().saturating_sub(1)).saturating_add(1);
            branches.push(first.into_iter().take(cut).collect());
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
        let entry = self.mesh.forge_at(who, place, content)?;
        branch.push(entry.clone());
        let id = entry.header().id();
        self.keep(by, entry)?;
        Ok(id)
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

    fn links_back(&self, head: EntryId, id: &EntryId) -> bool {
        let before = |at: &EntryId| {
            self.made
                .iter()
                .find(|made| made.entry.header().id() == *at)?
                .before
        };
        std::iter::successors(Some(head), before).any(|at| at == *id)
    }

    fn names(&self, receipt: &Made, id: &EntryId) -> bool {
        matches!(&receipt.content, Content::Receipt(receipt)
            if receipt.heads().iter().any(|head| self.links_back(head.entry, id)))
    }

    /// Whether two of the first `count` entries in `order` that `by` signed
    /// share a number.
    fn forked(held: &[&Made], by: usize) -> bool {
        let numbers = |made: &&&Made| made.by == by;
        held.iter().filter(numbers).any(|a| {
            held.iter().filter(numbers).any(|b| {
                a.entry.header().id() != b.entry.header().id()
                    && a.entry.header().number() == b.entry.header().number()
            })
        })
    }

    /// Whether `held` has each entry in the chain of `by` that `word` or a
    /// receipt before it in its chain names.
    fn names_only_what_is_held(&self, held: &[&Made], word: &Made, by: usize) -> bool {
        let is_held = |id: &EntryId| held.iter().any(|made| made.entry.header().id() == *id);
        self.made
            .iter()
            .filter(|made| {
                made.by == word.by
                    && self.links_back(word.entry.header().id(), &made.entry.header().id())
            })
            .filter_map(|made| match &made.content {
                Content::Receipt(receipt) => Some(receipt.heads()),
                _ => None,
            })
            .flatten()
            .filter(|head| {
                self.made
                    .iter()
                    .any(|made| made.by == by && made.entry.header().id() == head.entry)
            })
            .all(|head| is_held(&head.entry))
    }

    /// Whether a voter whose chain has no fork named a receipt of `by` that
    /// dates `write` in time, and named nothing in that chain before it that is
    /// not held. An entry that is not held may lie on another branch.
    fn a_voter_holds(&self, held: &[&Made], by: usize, write: &EntryId) -> bool {
        held.iter()
            .filter(|made| made.by == by && self.names(made, write))
            .filter(
                |made| matches!(&made.content, Content::Receipt(it) if it.time <= WallTime(END)),
            )
            .any(|dating| {
                held.iter().any(|word| {
                    VOTERS.contains(&word.by)
                        && !Self::forked(held, word.by)
                        && self.names(word, &dating.entry.header().id())
                        && self.names_only_what_is_held(held, word, by)
                })
            })
    }
}

fn run(seed: u64, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut story = Story::new(&mut dice)?;
    story.mesh.set_now(END + 50);
    let now = story.mesh.now();
    let set: Vec<Durable> = story
        .made
        .iter()
        .map(|made| story.durable(made))
        .collect::<Outcome<_>>()?;
    let whole = standing(&set, now);
    let plainly = plain(&set, now);
    let reader = story.mesh.start("reader")?;
    let mut order: Vec<Entry> = story.made.iter().map(|made| made.entry.clone()).collect();
    for pass in 0..2 {
        dice.shuffle(&mut order);
        order.sort_by_key(|entry| pass > 0 && entry.header().opening().is_none());
        for entry in &order {
            if pass == 0 && dice.chance(30) {
                story.mesh.deliver_header(reader, entry)?;
            } else {
                story.mesh.deliver(reader, entry)?;
            }
            if dice.chance(5) {
                story.mesh.restart(reader)?;
            }
        }
    }
    for (id, stands) in &whole {
        let node = story.mesh.node(reader)?.standing_of(id);
        if node.as_ref() != Some(stands) || plainly.get(id) != Some(&Plain::of(stands)) {
            return Err(format!(
                "{id}: {stands:?}, plainly {:?}, a node {node:?}",
                plainly.get(id)
            )
            .into());
        }
    }
    // The entries that come first in their chains come first, and so does what
    // the writes rest on.
    let mut order: Vec<&Made> = story.made.iter().collect();
    dice.shuffle(&mut order);
    order.sort_by_key(|made| made.entry.header().number());
    order.sort_by_key(|made| !matches!(made.by, 0 | GUEST));
    let shown = |held: &[&Made]| -> Outcome<BTreeMap<EntryId, Standing>> {
        let set: Vec<Durable> = held
            .iter()
            .map(|made| story.durable(made))
            .collect::<Outcome<_>>()?;
        Ok(standing(&set, now))
    };
    let mut before = BTreeMap::new();
    for count in 1..=order.len() {
        let held = order.get(..count).ok_or("a part")?;
        let after = shown(held)?;
        let (arrival, earlier) = held.split_last().ok_or("an arrival")?;
        for write in story.made.iter().filter(|made| made.by == GUEST) {
            let id = write.entry.header().id();
            let was = before.get(&id).map(|stood: &Standing| &stood.verdict);
            if was != Some(&Verdict::Accepted)
                || !SIGNERS.contains(&arrival.by)
                || !Story::forked(held, arrival.by)
                || Story::forked(earlier, arrival.by)
            {
                continue;
            }
            let held_by_a_voter = story.a_voter_holds(earlier, arrival.by, &id);
            let expired = matches!(
                after.get(&id).map(|stands| &stands.verdict),
                Some(Verdict::NotInForce(Lapse::Expired { .. }))
            );
            if expired && held_by_a_voter {
                return Err(format!("{} expires {id}", arrival.entry.header().id()).into());
            }
            if expired {
                let rest = story.made.iter().filter(|made| {
                    made.by == arrival.by
                        && !held
                            .iter()
                            .any(|it| it.entry.header().id() == made.entry.header().id())
                });
                let more: Vec<&Made> = held.iter().copied().chain(rest).collect();
                let back = shown(&more)?
                    .get(&id)
                    .is_some_and(|stands| stands.verdict == Verdict::Accepted);
                tally.expired_for_now = tally.expired_for_now.saturating_add(u64::from(back));
            }
            tally.expired_by_a_fork = tally.expired_by_a_fork.saturating_add(u64::from(expired));
            tally.kept_by_a_voter = tally
                .kept_by_a_voter
                .saturating_add(u64::from(held_by_a_voter));
        }
        before = after;
    }
    for write in story.made.iter().filter(|made| made.by == GUEST) {
        let accepted = whole
            .get(&write.entry.header().id())
            .is_some_and(|stands| stands.verdict == Verdict::Accepted);
        tally.dated = tally.dated.saturating_add(u64::from(accepted));
        tally.expired = tally.expired.saturating_add(u64::from(!accepted));
    }
    tally.histories = tally.histories.saturating_add(1);
    Ok(())
}

#[test]
fn a_signer_with_no_vote_expires_no_write_that_a_voter_saw_dated() -> Outcome {
    let setting = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let histories = setting("MYKO_DATED", DEFAULT_HISTORIES);
    let first = setting("MYKO_HISTORY_FROM", 1);
    let mut tally = Tally::default();
    for seed in first..first.saturating_add(histories) {
        run(seed, &mut tally).map_err(|error| format!("history {seed}: {error}"))?;
    }
    println!("{tally:?}");
    if histories >= DEFAULT_HISTORIES {
        assert!(tally.dated > 0 && tally.expired > 0);
        assert!(tally.expired_by_a_fork > 0 && tally.kept_by_a_voter > 0);
    }
    Ok(())
}
