//! Random histories of walks from a source that lies, in every way that has a
//! name in [`Lie`].
//!
//! The walk of a source that lies ends. What is kept of it and not believed
//! stays within the option of the caller, over all walks from that source. A
//! walk that says that it is through left out nothing that the source gave.
//! Afterwards an honest walk still brings everything.
//!
//! `MYKO_HISTORIES`, `MYKO_HISTORY_THREADS` and `MYKO_HISTORY_FROM` are as in
//! the histories of standing. With `MYKO_WALK_WAY=asks` the source gives each
//! reply when it is asked, and with `runs` it goes on without that, and says of
//! nearly each reply that the next one is what the asker would ask for.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, Ask, ChainHead, ChainId, Content, Delivery, EntityRef, Entry, EntryId, Keypair, Link,
    ListVersion, Opens, Part, Place, Placing, Receipt, Reply, Root, Scope, Sequence, Signer as _,
    Subject, Unverified, WallTime,
};
use myko_journal::{Journal as _, Note};
use myko_node::{End, Fault, Gap, Limits, Node, Verdict, Walk};
use myko_proof_slice::{Outcome, Way, Who, World, head_of, note, relaxed};
use writers::{Writer, guest};

const DEFAULT_HISTORIES: u64 = 400;
/// Histories that found a fault once. They run each time.
///
/// In these, entries came out of their place before anything named their
/// signer, and the honest walk that then named it did not ask for the rest.
/// That was the first. In the others a node of the owner said the same of one
/// header with each reply, and each time that counted as new.
const ONCE_FAILED: [u64; 3] = [131_561, 1_495, 16_657];

/// What a source does instead of an honest answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Lie {
    /// One more first entry of a stranger, and a head past it.
    Strangers,
    /// The same, and there is always more.
    MoreStrangers,
    /// One stranger whose chain has no end.
    Endless,
    /// The first page for ever.
    Replay,
    /// Nothing, and there is more.
    Empty,
    /// Entries that the asker holds, in another order each time.
    Shuffle,
    /// Bytes that are no entry.
    Garbage,
    /// Entries with one bit changed.
    Damage,
    /// Entries of another root.
    Foreign,
    /// Other branches of the chains that the asker listed.
    Heads,
    /// Some of what it holds and not the rest.
    Omit,
    /// Entries without what comes before them.
    Gaps,
    /// It looks at one entry for each reply, and says nothing of it.
    Slow,
    /// It places the headers in one more entity each time.
    Labels,
    /// The same counts, over and over in one reply.
    Counts,
    /// Every part, known from the founding on.
    Walked,
    /// An answer to another ask.
    Mixed,
    /// Bytes that are no reply.
    Noise,
    /// Any of these, another one for each reply.
    Any,
}

const LIES: [Lie; 19] = [
    Lie::Strangers,
    Lie::MoreStrangers,
    Lie::Endless,
    Lie::Replay,
    Lie::Empty,
    Lie::Shuffle,
    Lie::Garbage,
    Lie::Damage,
    Lie::Foreign,
    Lie::Heads,
    Lie::Omit,
    Lie::Gaps,
    Lie::Slow,
    Lie::Labels,
    Lie::Counts,
    Lie::Walked,
    Lie::Mixed,
    Lie::Noise,
    Lie::Any,
];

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
}

/// How the walks of one kind of source ended.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Tally {
    histories: u64,
    replies: u64,
    /// Those of them that nobody asked for, and that the asker took.
    went_on: u64,
    most: u64,
    through: u64,
    broken_off: u64,
    full: u64,
    slow: u64,
    refused: u64,
    nothing_believed: u64,
    no_answer: u64,
    cut: u64,
    strangers_kept: u64,
}

impl Tally {
    fn add(&mut self, other: &Self) {
        self.most = self.most.max(other.most);
        for (mine, theirs) in [
            (&mut self.histories, other.histories),
            (&mut self.replies, other.replies),
            (&mut self.went_on, other.went_on),
            (&mut self.through, other.through),
            (&mut self.broken_off, other.broken_off),
            (&mut self.full, other.full),
            (&mut self.slow, other.slow),
            (&mut self.refused, other.refused),
            (&mut self.nothing_believed, other.nothing_believed),
            (&mut self.no_answer, other.no_answer),
            (&mut self.cut, other.cut),
            (&mut self.strangers_kept, other.strangers_kept),
        ] {
            *mine = mine.saturating_add(theirs);
        }
    }

    const fn end(&mut self, end: End) {
        let count = match end {
            End::Through => &mut self.through,
            End::BrokenOff => &mut self.broken_off,
            End::RoomTooSmall { .. } => &mut self.full,
            End::Slow { .. } | End::ReadingTooSmall { .. } => &mut self.slow,
            End::Refused => &mut self.refused,
            End::Fault(Fault::NothingBelieved) => &mut self.nothing_believed,
            End::Fault(Fault::NoAnswer) => &mut self.no_answer,
        };
        *count = count.saturating_add(1);
    }
}

/// One source that lies, and who asks it.
struct Case {
    w: World,
    dice: Dice,
    honest: Who,
    liar: Who,
    asker: Who,
    /// Whether the source is a node of the owner.
    is_believed: bool,
    limits: Limits,
    /// The entries of an honest history of the root.
    truth: Vec<Entry>,
    /// Those and the ones of strangers, as they were signed.
    sound: BTreeMap<EntryId, Entry>,
    foreign: Entry,
    /// The strangers so far.
    strangers: u32,
    endless: Option<(Keypair, Entry)>,
    first: Option<Reply>,
    /// Every sound entry of the root that the source gave in a walk.
    given: BTreeSet<EntryId>,
    /// What was said, for a history that fails.
    trace: Vec<String>,
    /// The chains of those that nobody wrote but the liar.
    invented: BTreeSet<ChainId>,
}

fn entity(id: &str) -> EntityRef {
    EntityRef {
        ty: note().plain(),
        id: id.into(),
    }
}

/// The entries that `who` holds under the root, with their chains and the
/// bytes they came in.
fn held(w: &World, who: Who) -> Outcome<BTreeMap<EntryId, (ChainId, usize)>> {
    let journal = w.mesh.node(who)?.journal();
    Ok(journal
        .records()
        .map(|record| {
            let header = record.header();
            let size = record.durable().stored_bytes().len();
            (header.id(), (header.chain(), size))
        })
        .collect())
}

impl Case {
    #[allow(clippy::too_many_lines)]
    fn new(seed: u64, lie: Lie) -> Outcome<Self> {
        let mut dice = Dice(seed);
        let (mut w, [honest, spare]) = World::pair()?;
        w.mesh.unaudited = true;
        let root = w.project;
        w.mesh.node_mut(spare)?.want(root, [Part::All])?;
        let mut writers = Vec::new();
        for number in 0..dice.below(4) {
            writers.push(Writer::new(&mut w, honest, u16::try_from(number)?)?);
        }
        let mut write = |w: &mut World, dice: &mut Dice, most: usize| -> Outcome {
            for _ in 0..dice.below(most) {
                let id = dice.pick(&["a", "b", "c"])?;
                match dice.below(writers.len().saturating_add(1)) {
                    0 if dice.chance(30) => {
                        let into = dice.pick(&["a", "b"])?;
                        w.mesh
                            .write(honest, root, "c", "in", into.as_bytes())
                            .map(drop)?;
                    }
                    0 => w.mesh.write(honest, root, id, "title", b"one").map(drop)?,
                    which => {
                        let which = which.saturating_sub(1);
                        let writer = writers.get_mut(which).ok_or("a writer")?;
                        writer.write(w, &[honest], id)?;
                    }
                }
            }
            Ok(())
        };
        write(&mut w, &mut dice, 12)?;
        let asker = guest(&mut w, honest, "asker")?;
        // One that is believed may hand on as many signers as it likes.
        let signs = matches!(
            lie,
            Lie::Strangers | Lie::MoreStrangers | Lie::Endless | Lie::Any
        );
        let is_believed = !signs && dice.chance(20);
        let liar = if is_believed {
            spare
        } else {
            guest(&mut w, honest, "liar")?
        };
        w.mesh.node_mut(liar)?.want(root, [Part::All])?;
        let wants = match dice.below(4) {
            0 => vec![Part::subject(&note(), &Subject::Entity("a".into()))],
            1 => vec![Part::Under(entity("a"))],
            2 => vec![Part::Of(Scope::Root)],
            _ => vec![Part::All],
        };
        w.mesh.node_mut(asker)?.want(root, wants)?;
        if dice.chance(70) {
            // It holds what there was so far, or a part of that.
            let source = w.mesh.node(honest)?.key();
            let mut walk = w.mesh.node(asker)?.walk(root, source)?;
            let most = dice.pick(&[1, 2, 3, 200])?;
            for _ in 0..most {
                if w.mesh
                    .step(&mut walk, honest, asker, 400, |_| ())?
                    .is_none()
                {
                    break;
                }
            }
        }
        write(&mut w, &mut dice, 12)?;
        if dice.chance(40) {
            // A receipt names a number that nobody can go to one by one.
            let far = ChainHead {
                chain: ChainId::of(&Keypair::from_seed(&[5; 32]).public(), &root),
                number: Sequence::new(1 << 60).ok_or("a number")?,
                entry: EntryId::LEAST,
            };
            let receipt = Receipt::new(
                w.owner,
                ListVersion::FIRST,
                w.mesh.node(honest)?.id(),
                vec![far],
                WallTime(1),
            )
            .ok_or("one head")?;
            let content = Content::Receipt(receipt);
            let receipt = w.mesh.forge_content(honest, root, &content)?;
            for who in [honest, asker] {
                w.mesh.deliver(who, &receipt)?;
            }
        }
        w.mesh.walk(honest, liar, root)?;
        // It is given no grant of another one, and could not serve without.
        let signer = ChainId::of(&w.mesh.node(honest)?.key(), &root);
        w.mesh.relay(honest, liar, &signer, None)?;
        let owner = w.owner;
        let (other, _) = w.mesh.node_mut(spare)?.found_thing(owner, note())?;
        let foreign = w
            .mesh
            .write(spare, Root::Thing(other), "a", "title", b"one")?;
        let journal = w.mesh.node(honest)?.journal();
        let truth: Vec<Entry> = journal
            .records()
            .filter_map(|record| match record.delivery() {
                Delivery::Full(entry) => Some(entry.clone()),
                Delivery::Withheld(_) => None,
            })
            .collect();
        let idle = dice.pick(&[0, 3, 20, 60])?;
        let limits = Limits {
            idle,
            unproved: dice.pick(&[0, 900, 3_000, 12_000])?,
            // One entry at a time, some, and all.
            reading: match idle {
                3 => 1,
                20 => 30_000,
                _ => 8 << 20,
            },
        };
        Ok(Self {
            w,
            dice,
            honest,
            liar,
            asker,
            is_believed,
            limits,
            sound: truth
                .iter()
                .map(|entry| (entry.header().id(), entry.clone()))
                .collect(),
            truth,
            foreign,
            strangers: 0,
            endless: None,
            first: None,
            given: BTreeSet::new(),
            trace: Vec::new(),
            invented: BTreeSet::new(),
        })
    }

    /// The first entry of one more stranger, or the next one of `before`.
    fn stray(&mut self, before: Option<(Keypair, Entry)>) -> Outcome<(Keypair, Entry)> {
        let (key, place) = if let Some((key, last)) = before {
            let link = Link::after(&head_of(&last)?).ok_or("the chain is full")?;
            (key, Place::Next(link))
        } else {
            self.strangers = self.strangers.saturating_add(1);
            let mut seed = [9; 32];
            for (to, from) in seed.iter_mut().zip(self.strangers.to_be_bytes()) {
                *to = from;
            }
            let key = Keypair::from_seed(&seed);
            let place = Place::First {
                key: key.public(),
                opens: Opens::Under(self.w.project),
            };
            (key, place)
        };
        let draft = relaxed("a", "title", b"mine")?;
        let mut change = self.w.mesh.change(self.honest, self.w.owner, draft)?;
        change.by = ActsBy::Statement(EntryId::LEAST);
        let content = Content::Change(Box::new(change));
        let entry = self
            .w
            .mesh
            .forge_with_key(&key, self.honest, place, &content)?;
        self.invented.insert(entry.header().chain());
        self.sound.insert(entry.header().id(), entry.clone());
        Ok((key, entry))
    }

    /// What the source says in place of `reply`, as bytes.
    #[allow(clippy::too_many_lines)]
    fn lie(&mut self, lie: Lie, ask: &Ask, reply: Reply) -> Outcome<Vec<u8>> {
        let lie = if lie == Lie::Any {
            self.dice.pick(LIES.split_last().ok_or("no lies")?.1)?
        } else {
            lie
        };
        if self.first.is_none() && matches!(reply, Reply::Entries { .. }) {
            self.first = Some(reply.clone());
        }
        let page = |entries: Vec<Vec<u8>>, heads, more| Reply::Entries {
            entries,
            walked: Vec::new(),
            heads,
            more,
        };
        let is_page = matches!(reply, Reply::Entries { .. });
        let mut reply = reply;
        match lie {
            Lie::Strangers | Lie::MoreStrangers if is_page => {
                let (_, entry) = self.stray(None)?;
                let head = ChainHead {
                    number: Sequence::LAST,
                    entry: EntryId::LEAST,
                    ..head_of(&entry)?
                };
                let entries = vec![Delivery::Full(entry).encode()];
                reply = page(entries, vec![head], lie == Lie::MoreStrangers);
            }
            Lie::Endless => {
                let mut new = Vec::new();
                for _ in 0..=self.dice.below(3) {
                    let before = self.endless.take();
                    let (key, entry) = self.stray(before)?;
                    new.push(Delivery::Full(entry.clone()).encode());
                    self.endless = Some((key, entry));
                }
                match &mut reply {
                    Reply::Named { entries, .. } => entries.extend(new),
                    _ => reply = page(new, Vec::new(), true),
                }
            }
            Lie::Replay if is_page => {
                if let Some(first) = &self.first {
                    reply = first.clone();
                }
                if let Reply::Entries { more, .. } = &mut reply {
                    *more = true;
                }
            }
            Lie::Empty if is_page => reply = page(Vec::new(), Vec::new(), true),
            Lie::Shuffle => {
                let mut some = Vec::new();
                for _ in 0..=self.dice.below(4) {
                    some.push(Delivery::Full(self.dice.pick(&self.truth)?).encode());
                }
                match &mut reply {
                    Reply::Named { entries, .. } => entries.extend(some),
                    _ => reply = page(some, Vec::new(), self.dice.chance(90)),
                }
            }
            Lie::Garbage | Lie::Damage | Lie::Foreign => {
                if let Reply::Entries { entries, .. } | Reply::Named { entries, .. } = &mut reply {
                    match lie {
                        Lie::Garbage => entries.push(vec![1, 2, 3]),
                        Lie::Foreign => {
                            entries.clear();
                            entries.push(Delivery::Full(self.foreign.clone()).encode());
                        }
                        _ => {
                            for bytes in entries {
                                let at = self.dice.below(bytes.len());
                                if let Some(byte) = bytes.get_mut(at) {
                                    *byte ^= 1;
                                }
                            }
                        }
                    }
                }
            }
            Lie::Heads if is_page => {
                let Ask::Entries { tips, .. } = ask else {
                    return Err("a page for another ask".into());
                };
                let number = Sequence::new(self.dice.roll()).unwrap_or(Sequence::LAST);
                let heads = tips.iter().map(|(chain, _)| ChainHead {
                    chain: *chain,
                    number,
                    entry: EntryId::LEAST,
                });
                reply = page(Vec::new(), heads.collect(), self.dice.chance(50));
            }
            Lie::Omit => {
                if let Reply::Entries { entries, .. } | Reply::Named { entries, .. } = &mut reply {
                    entries.retain(|_| self.dice.chance(50));
                }
            }
            Lie::Gaps => {
                if let Reply::Entries { entries, .. } = &mut reply {
                    entries.reverse();
                    entries.pop();
                }
            }
            Lie::Slow | Lie::Labels | Lie::Counts => {
                if let Reply::Named {
                    entries,
                    by,
                    outside,
                    labels,
                    done,
                } = &mut reply
                {
                    entries.clear();
                    *done = 1;
                    let tips = self.w.mesh.node(self.honest)?;
                    let Ask::Named { runs, .. } = ask else {
                        return Err("names for another ask".into());
                    };
                    for (chain, _) in runs {
                        if let Ok(myko_node::HeadReading::Current(head)) = tips.head(chain) {
                            by.push(head);
                        }
                    }
                    let times = if lie == Lie::Counts { 50 } else { 1 };
                    if lie != Lie::Slow {
                        for _ in 0..times {
                            let id = format!("place {}", self.dice.roll());
                            let placing = Placing {
                                entity: entity(&id),
                                into: Some(entity("a")),
                                is_known: true,
                            };
                            let counts = vec![(0, u64::MAX); times];
                            labels.push((Some(placing), counts.clone()));
                            outside.push((self.dice.roll() % 3, counts));
                        }
                    }
                }
            }
            Lie::Walked => {
                if let Reply::Entries {
                    entries,
                    walked,
                    more,
                    ..
                } = &mut reply
                {
                    entries.truncate(1);
                    *walked = (0..9).collect();
                    *more = false;
                }
            }
            Lie::Mixed => {
                reply = match reply {
                    Reply::Entries { entries, .. } => Reply::Named {
                        entries,
                        by: Vec::new(),
                        outside: Vec::new(),
                        labels: Vec::new(),
                        done: 1,
                    },
                    Reply::Named { entries, .. } => page(entries, Vec::new(), true),
                    Reply::Nothing => Reply::Nothing,
                }
            }
            Lie::Noise => {
                let mut bytes = reply.encode();
                let to = self.dice.below(bytes.len());
                bytes.truncate(to);
                return Ok(bytes);
            }
            _ => {}
        }
        Ok(reply.encode())
    }

    /// Takes note of what `reply` gives that is sound and of the root.
    fn listen(&mut self, reply: &[u8]) {
        self.trace.push(format!("{:?}", Reply::decode(reply)));
        let Ok(Reply::Entries { entries, .. } | Reply::Named { entries, .. }) =
            Reply::decode(reply)
        else {
            return;
        };
        // NOTE(ts): what a node has no memory to read is as good as not given. It
        // asks for that again, and a liar need not give it then.
        let read = match self.limits.reading {
            1 => 1,
            _ => entries.len(),
        };
        for bytes in entries.into_iter().take(read) {
            let Ok(unverified) = Unverified::decode(&bytes) else {
                continue;
            };
            let id = unverified.header().id();
            let is_sound = self.sound.get(&id).is_some_and(|entry| {
                bytes == Delivery::Full(entry.clone()).encode()
                    || bytes == Delivery::Withheld(entry.header().clone()).encode()
            });
            if is_sound {
                self.given.insert(id);
            }
        }
    }

    /// What must hold after each reply, whatever the source did.
    fn check(&self) -> Outcome {
        let held = held(&self.w, self.asker)?;
        let strange: usize = held
            .values()
            .filter(|(chain, _)| self.invented.contains(chain))
            .map(|(_, size)| size)
            .sum();
        if strange > self.limits.unproved {
            let most = self.limits.unproved;
            return Err(format!("{strange} bytes of strangers are kept, of {most}").into());
        }
        let foreign = self.foreign.header().id();
        if held.contains_key(&foreign) {
            return Err("an entry of another root is kept".into());
        }
        // Nothing that the source invented is where a later walk starts.
        let notes: Vec<Note> = self.w.mesh.node(self.asker)?.journal().notes()?;
        let is_place = |note: &&Note| {
            note.name
                .split(|byte| *byte == 0)
                .nth(1)
                .and_then(<[u8]>::first)
                == Some(&b'b')
        };
        for place in notes.iter().filter(is_place) {
            if place.value.len() > 4_000 {
                return Err(format!("a place of {} bytes", place.value.len()).into());
            }
        }
        Ok(())
    }

    /// One walk from the liar, cut after `most` replies.
    fn walk(&mut self, lie: Lie, most: u64, room: usize, tally: &mut Tally) -> Outcome<Walk> {
        let (project, asker, liar) = (self.w.project, self.asker, self.liar);
        let source = self.w.mesh.node(liar)?.key();
        let key = self.w.mesh.node(asker)?.key();
        let node = self.w.mesh.node(asker)?;
        let mut walk = node.walk_within(project, source, self.limits)?;
        let mut replies = 0_u64;
        // Every entry that is believed gives one reply back, and what the
        // asker named by itself is passed once in each pass.
        let own = u64::try_from(self.truth.len())?;
        let bound = self
            .limits
            .idle
            .saturating_add(own)
            .saturating_add(1)
            .saturating_mul(own.saturating_add(4))
            .saturating_add(u64::try_from(self.limits.unproved / 100)?);
        let way = Way::set();
        while replies < most {
            let node = self.w.mesh.node(asker)?;
            let on = if replies > 0 && way.goes_on(replies) {
                node.ask_on(&mut walk)?
            } else {
                None
            };
            tally.went_on = tally.went_on.saturating_add(u64::from(on.is_some()));
            let ask = match on {
                Some(_) => Some(walk.asked_entries().encode()),
                None => node.ask(&mut walk, room)?,
            };
            let Some(ask) = ask else { break };
            replies = replies.saturating_add(1);
            if replies > bound {
                return Err(format!("no end after {bound} replies").into());
            }
            let reply = self.w.mesh.node_mut(liar)?.serve(&key, &ask, room)?;
            let ask = Ask::decode(&ask)?;
            let reply = self.lie(lie, &ask, Reply::decode(&reply)?)?;
            self.listen(&reply);
            self.w.mesh.node_mut(asker)?.take_reply(&mut walk, &reply)?;
            self.check()?;
        }
        tally.replies = tally.replies.saturating_add(replies);
        tally.most = tally.most.max(replies);
        Ok(walk)
    }

    fn run(&mut self, lie: Lie, tally: &mut Tally) -> Outcome {
        tally.histories = tally.histories.saturating_add(1);
        for _ in 0..=self.dice.below(3) {
            let room = self.dice.pick(&[1, 300, 3_000, 100_000])?;
            let most = if self.dice.chance(30) {
                u64::try_from(self.dice.below(4))?
            } else {
                u64::MAX
            };
            self.given.clear();
            let walk = self.walk(lie, most, room, tally)?;
            let Some(end) = walk.end() else {
                tally.cut = tally.cut.saturating_add(1);
                if self.dice.chance(50) {
                    self.w.mesh.restart(self.asker)?;
                }
                continue;
            };
            tally.end(end);
            if end == End::Through {
                let held = held(&self.w, self.asker)?;
                if let Some(lost) = self.given.iter().find(|id| !held.contains_key(*id)) {
                    let of = self.sound.get(lost).map(|entry| entry.header().founds());
                    return Err(format!("through without {lost}, given, of {of:?}").into());
                }
            }
        }
        let held = held(&self.w, self.asker)?;
        let kept = held
            .values()
            .filter(|(chain, _)| self.invented.contains(chain))
            .count();
        tally.strangers_kept = tally.strangers_kept.saturating_add(u64::try_from(kept)?);
        self.recover()
    }

    /// An honest walk after all of that brings everything, and the asker
    /// answers as one that was never lied to.
    fn recover(&mut self) -> Outcome {
        let root = self.w.project;
        let found = self.w.mesh.audit(self.asker)?;
        if !found.is_empty() {
            return Err(format!("it disagrees with the standing function: {found:?}").into());
        }
        let source = self.w.mesh.node(self.honest)?.key();
        loop {
            let mut walk = self.w.mesh.node(self.asker)?.walk(root, source)?;
            while self
                .w
                .mesh
                .step(&mut walk, self.honest, self.asker, 20_000, |_| ())?
                .is_some()
            {}
            if walk.end() != Some(End::Through) {
                return Err(format!("the honest walk ended with {:?}", walk.end()).into());
            }
            if !walk.is_resumed() {
                break;
            }
        }
        let clean = guest_like(&mut self.w, self.asker)?;
        let source = self.w.mesh.node(self.honest)?.key();
        let mut walk = self.w.mesh.node(clean)?.walk(root, source)?;
        while self
            .w
            .mesh
            .step(&mut walk, self.honest, clean, 20_000, |_| ())?
            .is_some()
        {}
        let (one, other) = (self.w.mesh.node(self.asker)?, self.w.mesh.node(clean)?);
        for id in held(&self.w, clean)?.keys() {
            let (here, there) = (one.verdict_of(id)?, other.verdict_of(id)?);
            if here != there && there == Some(Verdict::Accepted) {
                return Err(format!("{id} is {here:?} and not {there:?}").into());
            }
        }
        // NOTE(ts): the source can give what an honest one only shows the header
        // of, so there may be fewer of those.
        let lacks = |node: &Node<_, _>| -> Outcome<Vec<(Part, Gap)>> {
            let all = node.missing(&root)?;
            // That there was no room for what it gave is said beside another gap,
            // and is none by itself.
            let is_room = |gap: &Gap| matches!(gap, Gap::NoRoom { .. });
            if all.iter().any(|(_, gaps)| gaps.iter().all(is_room)) {
                return Err("only room is lacking".into());
            }
            Ok(all
                .into_iter()
                .flat_map(|(part, gaps)| gaps.into_iter().map(move |gap| (part.clone(), gap)))
                .filter(|(_, gap)| !matches!(gap, Gap::Withheld { .. }) && !is_room(gap))
                .collect())
        };
        // One that is believed can say of a header what it likes.
        let (here, there) = (lacks(one)?, lacks(other)?);
        if !self.is_believed && here != there {
            return Err(format!("it lacks {here:?} and not {there:?}").into());
        }
        Ok(())
    }
}

/// A node that wants what `who` wants, and holds nothing. It may read the
/// same, since it runs with the same key on an empty disk.
fn guest_like(w: &mut World, who: Who) -> Outcome<Who> {
    let wants: Vec<_> = w.mesh.node(who)?.wants(&w.project)?.cloned().collect();
    let clean = w.mesh.start("asker")?;
    w.mesh.node_mut(clean)?.want(w.project, wants)?;
    Ok(clean)
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn whatever_a_source_says_a_walk_ends_and_keeps_a_bounded_amount() -> Outcome {
    let histories = setting("MYKO_HISTORIES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 0);
    let mut workers = Vec::new();
    for thread in 0..threads {
        workers.push(std::thread::spawn(move || {
            let mut tallies: BTreeMap<Lie, Tally> = BTreeMap::new();
            let mut failures = Vec::new();
            let all = (0..histories).map(|number| first.saturating_add(number));
            for number in all
                .chain(ONCE_FAILED)
                .filter(|number| number % threads == thread)
            {
                let kind = usize::try_from(number % 19).unwrap_or(0);
                let Some(lie) = LIES.get(kind).copied() else {
                    continue;
                };
                let tally = tallies.entry(lie).or_default();
                let seed = number.wrapping_mul(7_919).wrapping_add(31);
                let ran = Case::new(seed, lie).and_then(|mut case| case.run(lie, tally));
                if let Err(failure) = ran {
                    failures.push(format!("{lie:?} {number}: {failure}"));
                }
            }
            (tallies, failures)
        }));
    }
    let mut tallies: BTreeMap<Lie, Tally> = BTreeMap::new();
    let mut failures = Vec::new();
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker stopped")?;
        for (lie, tally) in counted {
            tallies.entry(lie).or_default().add(&tally);
        }
        failures.extend(failed);
    }
    let mut all = Tally::default();
    for (lie, tally) in &tallies {
        println!("{lie:?}: {tally:?}");
        all.add(tally);
    }
    println!("all: {all:?}, failures {}", failures.len());
    for failure in failures.iter().take(12) {
        println!("  {failure}");
    }
    assert!(failures.is_empty(), "{} histories fail", failures.len());
    // The histories reach every end.
    for (name, count) in [
        ("through", all.through),
        ("broken off", all.broken_off),
        ("full", all.full),
        ("slow", all.slow),
        ("nothing believed", all.nothing_believed),
        ("no answer", all.no_answer),
        ("cut", all.cut),
        ("strangers", all.strangers_kept),
    ] {
        assert!(count > 0, "no walk was {name}");
    }
    Ok(())
}
