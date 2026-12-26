//! Random histories of walks from a source that no list describes. It draws
//! every field of every reply by itself, from what is valid, stale, of
//! another root, far away or given before. It holds the keys of a node that
//! may only read, of a writer whose grant was removed, of a node that acted
//! for the owner and does no more, and of strangers. It signs with them
//! whatever it likes, wherever it likes in their chains.
//!
//! Whatever it draws, a walk takes no more replies than its rule allows, and
//! the disk and the memory that it leaves behind stay within what was gained
//! and the room for the rest. An honest walk afterwards brings everything,
//! and the asker then answers as one that never met the source. In some
//! histories the node that may only read gets the right to write in the end.
//!
//! The asker also holds entries of another root, and a twin of it holds the same
//! but for those. Both are given the same replies, and the source draws some of
//! what it gives and names from the other root. It also names a person that the
//! asker knows by the person's own root, in changes, grants, offers and
//! foundings. Every ask of the two is the same
//! to the byte, and each walk ends the same, so neither tells anything of what
//! the asker holds there. A grant under the other root waits for a person's
//! founding, which the source has. The one thing that is open is left out. No
//! entry that counts under this root names a person whose founding the asker
//! holds by another one.
//!
//! After each walk others ask the two for what they hold, and draw what they ask
//! in the same way. Every answer of the two is the same to the byte.
//!
//! In some histories the source answers as a node of the owner. Such a one can
//! say what is false, so no more is checked of it than what the asks tell and
//! how many replies there are.
//!
//! `MYKO_HISTORIES`, `MYKO_HISTORY_THREADS` and `MYKO_HISTORY_FROM` are as in
//! the histories of standing. With `MYKO_WALK_WAY=asks` the source gives each
//! reply when it is asked, and with `runs` it goes on without that, and says of
//! nearly each reply that the next one is what the asker would ask for.

#![allow(clippy::panic_in_result_fn, clippy::arithmetic_side_effects)]

mod writers;

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{
    Access, ActsBy, Ask, ChainHead, ChainId, Content, Delivery, EntityRef, Entry, EntryId,
    FoundThing, Grant, Holder, Keypair, Lending, Link, ListVersion, NodeId, NodeKey, Opens, Part,
    Place, Placing, PrincipalId, Receipt, Removal, Removed, Reply, Root, Scope, Sequence,
    Signer as _, Statement, Subject, WallTime,
};
use myko_journal::Journal;
use myko_node::{End, Fault, Gap, Limits, Node, Verdict, Walk};
use myko_proof_slice::{EVERY_ROLE, Outcome, Way, Who, World, head_of, note, relaxed};
use writers::{Writer, guest};

const DEFAULT_HISTORIES: u64 = 400;
/// The bytes of memory for each byte that a walk may leave on the disk.
const MEMORY: usize = 16;

struct Counting;

thread_local! {
    static HOLDS: Cell<isize> = const { Cell::new(0) };
}

fn holds(bytes: usize, is_more: bool) {
    let bytes = isize::try_from(bytes).unwrap_or(isize::MAX);
    HOLDS.set(HOLDS.get() + if is_more { bytes } else { -bytes });
}

// SAFETY: every call is handed to `System` unchanged. The counter is a cell of
// the thread that needs no allocation and no destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        holds(layout.size(), true);
        // SAFETY: with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        holds(layout.size(), false);
        // SAFETY: with the caller's pointer and layout.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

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

/// How the walks from such sources ended.
#[derive(Debug, Default, Clone)]
struct Tally {
    histories: u64,
    replies: u64,
    /// Those of them that nobody asked for, and that the asker took.
    went_on: u64,
    most: u64,
    ends: BTreeMap<&'static str, u64>,
    /// The answers of the asker, and of its twin, that said something.
    answers: u64,
    /// The entries of the source's own that were kept.
    kept: u64,
    /// The chains that were left out at the end of a history.
    left_out: u64,
    /// The most of the disk and of the memory that was left, in percent of
    /// what may be.
    disk: usize,
    memory: usize,
}

impl Tally {
    fn add(&mut self, other: Self) {
        self.histories += other.histories;
        self.replies += other.replies;
        self.went_on += other.went_on;
        self.most = self.most.max(other.most);
        self.answers += other.answers;
        self.kept += other.kept;
        self.left_out += other.left_out;
        self.disk = self.disk.max(other.disk);
        self.memory = self.memory.max(other.memory);
        for (end, count) in other.ends {
            *self.ends.entry(end).or_default() += count;
        }
    }

    fn end(&mut self, end: Option<End>) {
        let name = match end {
            None => "cut",
            Some(End::Through) => "through",
            Some(End::Refused) => "refused",
            Some(End::BrokenOff) => "broken off",
            Some(End::RoomTooSmall { .. }) => "room too small",
            Some(End::Slow { .. }) => "slow",
            Some(End::ReadingTooSmall { .. }) => "reading too small",
            Some(End::Fault(Fault::NothingBelieved)) => "nothing believed",
            Some(End::Fault(Fault::NoAnswer)) => "no answer",
        };
        *self.ends.entry(name).or_default() += 1;
    }
}

/// A key that the source holds, and the entries that it signed with it.
struct Signer {
    /// `None` is a stranger.
    who: Option<Who>,
    /// One line from the first entry on.
    line: Vec<Entry>,
    /// The entries that it signed while it had the right to write.
    before: usize,
    /// The number of each entry that the source made with the key.
    all: BTreeMap<EntryId, usize>,
}

struct Case {
    w: World,
    dice: Dice,
    honest: Who,
    hostile: Who,
    /// The node that it answers as.
    source: Who,
    reader: Who,
    asker: Who,
    /// Holds what the asker does, but for the other root.
    twin: Who,
    limits: Limits,
    /// The entries of an honest history of the root.
    truth: Vec<Entry>,
    known: BTreeSet<EntryId>,
    /// The entries of the other root that the asker holds.
    foreign: Vec<Entry>,
    /// The founding of a person that only the other root waits for.
    person: Entry,
    /// A person whom this root says nothing of and the asker knows by their own
    /// root, and their node, which may read here.
    friend: (Who, PrincipalId),
    /// Whether the asker knew of both removals before it met the source.
    has_removals: bool,
    /// The chain of the reader, once it may write.
    promoted: Option<ChainId>,
    signers: Vec<Signer>,
    /// The deliveries that it gave, to give again.
    given: Vec<Vec<u8>>,
    replies: Vec<Reply>,
}

fn records(w: &World, who: Who) -> Outcome<BTreeMap<EntryId, (bool, usize)>> {
    let journal = w.mesh.node(who)?.journal();
    Ok(journal
        .records()
        .map(|record| {
            let is_whole = matches!(record.delivery(), Delivery::Full(_));
            let size = record.durable().stored_bytes().len();
            (record.header().id(), (is_whole, size))
        })
        .collect())
}

fn stored(w: &World, who: Who) -> Outcome<usize> {
    let notes = w.mesh.node(who)?.journal().notes()?;
    let notes = notes.iter().map(|note| note.name.len() + note.value.len());
    let entries = records(w, who)?;
    Ok(notes.sum::<usize>() + entries.values().map(|(_, size)| size).sum::<usize>())
}

impl Case {
    #[allow(clippy::too_many_lines)]
    fn new(seed: u64) -> Outcome<Self> {
        let mut dice = Dice(seed);
        let (mut w, [honest, spare]) = World::pair()?;
        w.mesh.unaudited = true;
        let root = w.project;
        w.mesh.node_mut(spare)?.want(root, [Part::All])?;
        let mut writer = Writer::new(&mut w, honest, 1)?;
        let hostile = guest(&mut w, honest, "hostile")?;
        let friend = guest(&mut w, honest, "friend")?;
        let reader = guest(&mut w, honest, "reader")?;
        // Two that had the right to write and lost it.
        let (former, helper) = (w.mesh.start("former")?, w.mesh.start("helper")?);
        w.join(former)?;
        w.join(helper)?;
        let grant = w.mesh.grant(honest, root, former, "a")?;
        let acts = w
            .mesh
            .acts_for(honest, root, helper, WallTime(u64::MAX - 1))?;
        let mut lines: [Vec<Entry>; 2] = [Vec::new(), Vec::new()];
        for _ in 0..dice.below(14) {
            let id = dice.pick(&["a", "b", "c"])?;
            match dice.below(4) {
                0 => writer.write(&mut w, &[honest], id)?,
                1 => drop(w.mesh.write(honest, root, id, "title", b"one")?),
                which => {
                    let [ours, theirs] = &mut lines;
                    let (who, statement, line) = if which == 2 {
                        (former, &grant, ours)
                    } else {
                        (helper, &acts, theirs)
                    };
                    let draft = relaxed("a", "title", b"two")?;
                    let entry = w.mesh.write_under(who, statement, root, &draft)?;
                    w.mesh.deliver(honest, &entry)?;
                    line.push(entry);
                }
            }
            if dice.chance(20) {
                w.mesh.receipt(honest, root)?;
            }
        }
        let asker = if dice.chance(40) {
            spare
        } else {
            let asker = guest(&mut w, honest, "asker")?;
            let part = Part::subject(&note(), &Subject::Entity("a".into()));
            let one = EntityRef {
                ty: note().plain(),
                id: "a".into(),
            };
            let part = dice.pick(&[part, Part::Under(one), Part::Of(Scope::Root), Part::All])?;
            w.mesh.node_mut(asker)?.want(root, [part])?;
            asker
        };
        let walk_some = |w: &mut World, dice: &mut Dice| -> Outcome {
            let source = w.mesh.node(honest)?.key();
            let mut walk = w.mesh.node(asker)?.walk(root, source)?;
            for _ in 0..dice.pick(&[0, 1, 2, 5, 200])? {
                if w.mesh
                    .step(&mut walk, honest, asker, 600, |_| ())?
                    .is_none()
                {
                    break;
                }
            }
            Ok(())
        };
        if dice.chance(50) {
            walk_some(&mut w, &mut dice)?;
        }
        let mut removals = Vec::new();
        for (line, statement) in lines.iter().zip([&grant, &acts]) {
            // Some removals name the last entry that they leave.
            let last = if line.is_empty() || dice.chance(40) {
                Vec::new()
            } else {
                vec![head_of(&dice.pick(line)?)?]
            };
            let removal = Removal::new(Removed::Statement(statement.header().id()), last)
                .ok_or("one head")?;
            let node = w.mesh.node_mut(honest)?;
            let removal = node.state(root, Statement::Removal(removal))?;
            removals.push(removal.header().id());
        }
        if dice.chance(60) {
            walk_some(&mut w, &mut dice)?;
        }
        let owner = w.owner;
        let (other, founding) = w.mesh.found_thing(honest, owner, &note())?;
        let other = Root::Thing(other);
        let mut foreign = vec![founding];
        for _ in 0..3 {
            foreign.push(w.mesh.write(honest, other, "a", "title", b"one")?);
        }
        if dice.chance(40) {
            let far = ChainHead {
                chain: ChainId::of(&Keypair::from_seed(&[5; 32]).public(), &root),
                number: Sequence::new(1 << 60).ok_or("a number")?,
                entry: EntryId::LEAST,
            };
            let signer = w.mesh.node(honest)?.id();
            let mut heads = vec![far];
            let mut removals = Vec::new();
            if dice.chance(60) {
                let last = head_of(&dice.pick(&foreign)?)?;
                let number = Sequence::new(last.number.get() + dice.pick(&[0, 3])?);
                let number = number.ok_or("a number")?;
                heads.push(ChainHead { number, ..last });
                removals.push(last.entry);
            }
            let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, heads, WallTime(1))
                .ok_or("each chain once")?
                .naming(removals);
            let receipt = w
                .mesh
                .forge_content(honest, root, &Content::Receipt(receipt))?;
            w.mesh.deliver(honest, &receipt)?;
            let chain = receipt.header().chain();
            w.mesh.relay(honest, asker, &chain, None)?;
        }
        let of_person = w.mesh.start("person")?;
        let (person, person_founding) = w
            .mesh
            .found_principal(of_person, &[(of_person, EVERY_ROLE)])?;
        foreign.push(w.mesh.grant_type(honest, other, person, &note())?);
        let (known, known_founding) = w.mesh.found_principal(friend, &[(friend, EVERY_ROLE)])?;
        foreign.push(known_founding);
        let disk = w.mesh.snapshot(asker)?;
        let twin = w.mesh.blank_twin(asker)?;
        w.mesh.roll_back(twin, disk)?;
        w.mesh
            .node_mut(asker)?
            .want(Root::Principal(known), [Part::All])?;
        w.mesh.node_mut(asker)?.want(other, [Part::All])?;
        for entry in &foreign {
            // Of some it holds the header alone.
            if entry.header().founds().is_none() && dice.chance(50) {
                w.mesh.deliver_header(asker, entry)?;
            } else {
                w.mesh.deliver(asker, entry)?;
            }
        }
        let before = records(&w, asker)?;
        let has_removals = removals.iter().all(|id| before.contains_key(id));
        let truth: Vec<Entry> = w
            .mesh
            .node(honest)?
            .journal()
            .records()
            .filter_map(|record| match record.delivery() {
                Delivery::Full(entry) => Some(entry.clone()),
                Delivery::Withheld(_) => None,
            })
            .filter(|entry| !foreign.contains(entry))
            .collect();
        let [former_line, helper_line] = lines;
        let signers = [
            (hostile, Vec::new()),
            (reader, Vec::new()),
            (former, former_line),
            (helper, helper_line),
        ];
        let signers = signers.map(|(who, line)| Signer {
            who: Some(who),
            before: line.len(),
            line,
            all: BTreeMap::new(),
        });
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
        let source = if asker != spare && dice.chance(30) {
            spare
        } else {
            hostile
        };
        Ok(Self {
            source,
            person: person_founding,
            friend: (friend, known),
            known: truth
                .iter()
                .map(|entry| entry.header().id())
                .chain(before.into_keys())
                .collect(),
            w,
            dice,
            honest,
            hostile,
            reader,
            asker,
            twin,
            limits,
            truth,
            foreign,
            has_removals,
            promoted: None,
            signers: signers.into(),
            given: Vec::new(),
            replies: Vec::new(),
        })
    }

    /// Any content, for the entry of a signer that may say none of it.
    fn content(&mut self, key: &Keypair) -> Outcome<Content> {
        let some = if self.dice.chance(25) {
            self.dice.pick(&self.foreign)?.header().id()
        } else {
            self.dice.pick(&self.truth)?.header().id()
        };
        let node = NodeId::of_first_key(&key.public());
        let someone = if self.dice.chance(70) {
            self.friend.1
        } else {
            self.w.owner
        };
        Ok(match self.dice.below(9) {
            6 => Content::Statement(Box::new(Statement::Lending(Lending {
                lender: someone,
                node: if self.dice.chance(70) {
                    node
                } else {
                    self.w.mesh.node(self.friend.0)?.id()
                },
                borrower: self.w.owner,
                not_before: None,
                not_after: None,
            }))),
            7 => Content::Statement(Box::new(Statement::Grant(Grant {
                holder: Holder::Principal(someone),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: None,
            }))),
            8 => Content::FoundThing(FoundThing {
                owner: someone,
                ty: note(),
            }),
            0 => {
                let endpoint = Some(format!("{}", self.dice.below(9)).into());
                Content::Statement(Box::new(Statement::NodeKey(NodeKey {
                    node,
                    key: key.public(),
                    endpoint,
                })))
            }
            1 => Content::Statement(Box::new(Statement::Grant(Grant {
                holder: Holder::Node(node),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: None,
            }))),
            2 => {
                let last = if self.dice.chance(50) {
                    vec![self.head()?]
                } else {
                    Vec::new()
                };
                let removal = Removal::new(Removed::Statement(some), last);
                let removal = removal.ok_or("a removal")?;
                Content::Statement(Box::new(Statement::Removal(removal)))
            }
            3 => {
                let head = self.head()?;
                let list = ListVersion::FIRST;
                let receipt = Receipt::new(self.w.owner, list, node, vec![head], WallTime(1));
                Content::Receipt(receipt.ok_or("one head")?)
            }
            _ => {
                let id = self.dice.pick(&["a", "b", "d"])?;
                let draft = relaxed(id, "title", b"mine")?;
                let mut change = self.w.mesh.change(self.hostile, self.w.owner, draft)?;
                change.writer = node;
                if self.dice.chance(40) {
                    change.made_for = someone;
                }
                change.by = if self.dice.chance(60) {
                    ActsBy::Statement(some)
                } else {
                    let list = ListVersion::FIRST;
                    ActsBy::Grant { grant: some, list }
                };
                Content::Change(Box::new(change))
            }
        })
    }

    /// One more entry, signed with a key that the source holds.
    fn sign(&mut self) -> Outcome<Entry> {
        if self.signers.len() < 5 || self.dice.chance(20) {
            self.signers.push(Signer {
                who: None,
                before: 0,
                line: Vec::new(),
                all: BTreeMap::new(),
            });
        }
        let which = self.dice.below(self.signers.len());
        let signer = self.signers.get(which).ok_or("a signer")?;
        let key = if let Some(who) = signer.who {
            self.w.mesh.key(who)?
        } else {
            let mut seed = [9; 32];
            for (to, from) in seed.iter_mut().zip(which.to_be_bytes()) {
                *to = from;
            }
            Keypair::from_seed(&seed)
        };
        let first = Place::First {
            key: key.public(),
            opens: Opens::Under(self.w.project),
        };
        let line: Vec<ChainHead> = signer.line.iter().map(head_of).collect::<Outcome<_>>()?;
        let content = self.content(&key)?;
        let mut is_line = false;
        let place = match self.dice.below(10) {
            // After any entry, so mostly beside another one.
            0 | 1 if !line.is_empty() => {
                let before = self.dice.pick(&line)?;
                Place::Next(Link::after(&before).ok_or("the chain is full")?)
            }
            // After an entry of another root.
            4 => {
                let before = ChainHead {
                    chain: ChainId::of(&key.public(), &self.w.project),
                    ..head_of(&self.dice.pick(&self.foreign)?)?
                };
                Place::Next(Link::after(&before).ok_or("the chain is full")?)
            }
            // Far from all there is.
            2 => {
                let number = Sequence::new(self.dice.roll() >> self.dice.below(62));
                let before = ChainHead {
                    chain: ChainId::of(&key.public(), &self.w.project),
                    number: number.unwrap_or(Sequence::FIRST),
                    entry: EntryId::LEAST,
                };
                Link::after(&before).map_or(first, Place::Next)
            }
            3 if !line.is_empty() => first,
            _ => {
                is_line = true;
                match line.last() {
                    None => first,
                    Some(last) => Place::Next(Link::after(last).ok_or("the chain is full")?),
                }
            }
        };
        let entry = self
            .w
            .mesh
            .forge_with_key(&key, self.hostile, place, &content)?;
        let signer = self.signers.get_mut(which).ok_or("a signer")?;
        let number = head_of(&entry)?.number.get();
        let number = usize::try_from(number).unwrap_or(usize::MAX);
        signer.all.insert(entry.header().id(), number);
        if is_line {
            signer.line.push(entry.clone());
        }
        Ok(entry)
    }

    fn delivery(&mut self) -> Outcome<Vec<u8>> {
        let entry = match self.dice.below(20) {
            0 => return Ok(vec![1, 2, 3]),
            1 if self.dice.chance(30) => self.person.clone(),
            1 => self.dice.pick(&self.foreign)?,
            2..=5 if !self.given.is_empty() => return self.dice.pick(&self.given),
            6..=11 => self.dice.pick(&self.truth)?,
            _ => self.sign()?,
        };
        let mut bytes = if self.dice.chance(50) {
            Delivery::Full(entry).encode()
        } else {
            Delivery::Withheld(entry.header().clone()).encode()
        };
        if self.dice.chance(3) {
            let at = self.dice.below(bytes.len());
            if let Some(byte) = bytes.get_mut(at) {
                *byte ^= 1;
            }
        }
        self.given.push(bytes.clone());
        Ok(bytes)
    }

    fn head(&mut self) -> Outcome<ChainHead> {
        let entry = if self.dice.chance(70) {
            self.dice.pick(&self.truth)?
        } else {
            self.sign()?
        };
        let head = head_of(&entry)?;
        let foreign = head_of(&self.dice.pick(&self.foreign)?)?;
        Ok(match self.dice.below(6) {
            0 => ChainHead {
                entry: EntryId::LEAST,
                ..head
            },
            1 => ChainHead {
                number: Sequence::new(self.dice.roll()).unwrap_or(Sequence::LAST),
                entry: EntryId::LEAST,
                ..head
            },
            2 => foreign,
            3 => ChainHead {
                entry: foreign.entry,
                ..head
            },
            _ => head,
        })
    }

    fn many<T>(&mut self, most: usize, one: impl Fn(&mut Self) -> Outcome<T>) -> Outcome<Vec<T>> {
        (0..self.dice.below(most)).map(|_| one(self)).collect()
    }

    fn counts(&mut self) -> Vec<(u64, u64)> {
        (0..self.dice.below(4))
            .map(|_| {
                let from = u64::try_from(self.dice.below(12)).unwrap_or(0);
                let to = match self.dice.below(3) {
                    0 => u64::MAX,
                    1 => self.dice.roll(),
                    _ => from,
                };
                (from, to)
            })
            .collect()
    }

    fn placing(&mut self) -> Outcome<Option<Placing>> {
        let place = |dice: &mut Dice| -> Outcome<EntityRef> {
            let any = format!("place {}", dice.below(1_000));
            Ok(EntityRef {
                ty: note().plain(),
                id: dice.pick(&["a", "b", "c", &any])?.into(),
            })
        };
        if self.dice.chance(20) {
            return Ok(None);
        }
        Ok(Some(Placing {
            entity: place(&mut self.dice)?,
            into: if self.dice.chance(50) {
                Some(place(&mut self.dice)?)
            } else {
                None
            },
            is_known: self.dice.chance(80),
        }))
    }

    /// A reply with every field drawn by itself. Most fit the ask in kind,
    /// since the others end the walk at once.
    fn reply(&mut self, ask: &Ask) -> Outcome<Vec<u8>> {
        if self.dice.below(400) == 0 {
            return Ok(vec![0; self.dice.below(40)]);
        }
        if self.dice.chance(10)
            && let Some(before) = self.replies.last()
        {
            return Ok(before.encode());
        }
        let is_page = matches!(ask, Ask::Entries { .. }) != (self.dice.below(400) == 0);
        let entries = self.many(5, Self::delivery)?;
        let reply = if self.dice.below(400) == 0 {
            Reply::Nothing
        } else if is_page {
            Reply::Entries {
                entries,
                walked: (0..4).filter(|_| self.dice.chance(50)).collect(),
                heads: self.many(4, Self::head)?,
                more: self.dice.chance(85),
            }
        } else {
            let done = match self.dice.below(10) {
                0 => u64::MAX,
                1 => self.dice.roll() >> self.dice.below(62),
                more => u64::try_from(more)?,
            };
            Reply::Named {
                entries,
                by: self.many(4, Self::head)?,
                outside: self.many(4, |case| {
                    Ok((u64::try_from(case.dice.below(5))?, case.counts()))
                })?,
                labels: self.many(4, |case| Ok((case.placing()?, case.counts())))?,
                done: done.max(1),
            }
        };
        self.replies.push(reply.clone());
        Ok(reply.encode())
    }

    fn is_believed(&self) -> bool {
        self.source != self.hostile
    }

    /// The most replies that a walk may take which began with `was` and came
    /// to `now`.
    fn most(
        &self,
        was: &BTreeMap<EntryId, (bool, usize)>,
        now: &BTreeMap<EntryId, (bool, usize)>,
    ) -> Outcome<u64> {
        let gained = now
            .iter()
            .filter(|(id, (is_whole, _))| was.get(*id).map(|(whole, _)| whole) != Some(is_whole))
            .count();
        // In a pass it goes past each of its chains, looks back in each twice,
        // and asks about each entry in at most two stages. A held entry that
        // the source is found to have too is listed once.
        let chains = self.signers.len() + 8;
        let mut own = 3 * (3 * chains + 3 * now.len() + 4);
        if self.is_believed() {
            // What it says explains each header once for a part, and once by
            // what it changes.
            own += 6 * now.len();
        }
        Ok(self.limits.idle + u64::try_from(2 * gained + own)?)
    }

    /// One walk from the source, cut after `cut` replies.
    fn walk(&mut self, cut: u64, tally: &mut Tally) -> Outcome<Walk> {
        let (root, asker) = (self.w.project, self.asker);
        let source = self.w.mesh.node(self.source)?.key();
        let was = records(&self.w, asker)?;
        let space = self.dice.pick(&[1, 300, 3_000, 100_000])?;
        let before = HOLDS.get();
        let mut walk = self
            .w
            .mesh
            .node(asker)?
            .walk_within(root, source, self.limits)?;
        let mut left = HOLDS.get() - before;
        let twin = self.w.mesh.node(self.twin)?;
        let mut other = twin.walk_within(root, source, self.limits)?;
        let mut replies = 0_u64;
        let way = Way::set();
        loop {
            // The source can work out what the asker would ask next. When it
            // names something else the asker looked in vain, and asks.
            let is_run = replies > 0 && way.goes_on(replies);
            let is_named = is_run && !self.dice.chance(10);
            let same = next_ask(
                self.w.mesh.node(self.twin)?,
                &mut other,
                space,
                is_run,
                is_named,
            )?;
            let before = HOLDS.get();
            let node = self.w.mesh.node(asker)?;
            let next = next_ask(node, &mut walk, space, is_run, is_named)?;
            tally.went_on += u64::from(next.went_on);
            if next != same {
                return Err(differ(&next, &same).into());
            }
            let ask = next.ask;
            let Some(ask) = ask.filter(|_| replies < cut) else {
                break;
            };
            left += HOLDS.get() - before;
            replies += 1;
            if replies.is_multiple_of(64) || replies < 4 {
                let most = self.most(&was, &records(&self.w, asker)?)?;
                if replies > most {
                    return Err(format!("no end after {most} replies").into());
                }
            }
            let reply = self.reply(&Ask::decode(&ask)?)?;
            let before = HOLDS.get();
            drop(self.w.mesh.node_mut(asker)?.take_reply(&mut walk, &reply)?);
            left += HOLDS.get() - before;
            let twin = self.w.mesh.node_mut(self.twin)?;
            twin.take_reply(&mut other, &reply)?;
        }
        if walk.end() != other.end() {
            return Err(format!("it ends with {:?} and not {:?}", walk.end(), other.end()).into());
        }
        let now = records(&self.w, asker)?;
        let most = self.most(&was, &now)?;
        if replies > most {
            return Err(format!("{replies} replies of {most}").into());
        }
        let left = usize::try_from(left).unwrap_or(0);
        let more: usize = now
            .iter()
            .filter(|(id, _)| self.known.contains(*id))
            .map(|(_, (_, size))| size)
            .sum();
        let most = MEMORY * (more + 2 * self.limits.unproved) + 64 * 1024;
        if left > most && !self.is_believed() {
            return Err(format!("{left} bytes of memory of {most}").into());
        }
        if !self.is_believed() {
            tally.memory = tally.memory.max(100 * left / most);
        }
        tally.replies += replies;
        tally.most = tally.most.max(replies);
        tally.end(walk.end());
        Ok(walk)
    }

    /// Whether an entry is by a signer that lost its right, and the asker did
    /// not know that yet. It may not know where the right ended either.
    fn is_let(&self, id: &EntryId) -> bool {
        let mut former = self.signers.iter().skip(2).take(2);
        former.any(|signer| {
            let number = signer.all.get(id);
            number.is_some_and(|number| !self.has_removals || *number <= signer.before)
        })
    }

    /// Any ask of the root, of what is held, of the other root, or far away.
    fn ask(&mut self) -> Outcome<Ask> {
        let one = EntityRef {
            ty: note().plain(),
            id: "a".into(),
        };
        let all = [
            Part::Evidence,
            Part::Mine,
            Part::All,
            Part::Of(Scope::Root),
            Part::subject(&note(), &Subject::Entity("a".into())),
            Part::Under(one),
        ];
        let parts = self.many(5, |case| case.dice.pick(&all))?;
        let root = self.w.project;
        if self.dice.chance(40) {
            let after = self.head()?.chain;
            let until = self.head()?.chain;
            return Ok(Ask::Entries {
                root,
                bare: self.dice.chance(20),
                after: self.dice.chance(30).then_some(after),
                until: self.dice.chance(30).then_some(until),
                tips: self.many(5, |case| {
                    let head = case.head()?;
                    Ok((head.chain, head.entry))
                })?,
                parts,
            });
        }
        let runs = self.many(4, |case| {
            let head = case.head()?;
            let from = Sequence::new(u64::try_from(1 + case.dice.below(4))?);
            let from = from.ok_or("a number")?;
            Ok((head.chain, vec![(from, from.max(head.number))]))
        })?;
        let runs: BTreeMap<_, _> = runs.into_iter().collect();
        let id = |case: &mut Self| Ok(case.head()?.entry);
        Ok(Ask::Named {
            root,
            parts,
            places: self.dice.chance(50),
            runs: runs.into_iter().collect(),
            lacks: self.many(5, id)?,
            rests: self.many(5, id)?,
        })
    }

    /// The asker and its twin give the same answer to whoever asks.
    fn check_answers(&mut self, tally: &mut Tally) -> Outcome {
        for _ in 0..6 {
            let who = self
                .dice
                .pick(&[self.honest, self.reader, self.hostile, self.friend.0])?;
            let key = self.w.mesh.node(who)?.key();
            let ask = self.ask()?.encode();
            let space = self.dice.pick(&[1, 900, 100_000])?;
            let here = self.w.mesh.node_mut(self.asker)?.serve(&key, &ask, space)?;
            let there = self.w.mesh.node_mut(self.twin)?.serve(&key, &ask, space)?;
            if here != there {
                let [ask, here, there] = [
                    format!("{:?}", Ask::decode(&ask)),
                    format!("{:?}", Reply::decode(&here)),
                    format!("{:?}", Reply::decode(&there)),
                ];
                return Err(format!("to {ask} it answers {here}, and its twin {there}").into());
            }
            tally.answers += u64::from(Reply::decode(&here)? != Reply::Nothing);
        }
        Ok(())
    }

    fn check_disk(&self, before: usize, tally: &mut Tally) -> Outcome {
        let held = records(&self.w, self.asker)?;
        if held.contains_key(&self.person.header().id()) {
            return Err("it took what only the other root waits for".into());
        }
        let own = |id: &EntryId| !self.known.contains(id);
        let twin = records(&self.w, self.twin)?;
        let is_kept = |entry: &Entry| twin.contains_key(&entry.header().id());
        if self.foreign.iter().any(is_kept) {
            return Err("an entry of another root is kept".into());
        }
        if self.is_believed() {
            return Ok(());
        }
        let unproved: usize = held
            .iter()
            .filter(|(id, _)| own(id) && !self.is_let(id))
            .map(|(_, (_, size))| size)
            .sum();
        if unproved > self.limits.unproved {
            let most = self.limits.unproved;
            return Err(format!("{unproved} bytes are kept of the source, of {most}").into());
        }
        // What is true, the room for the rest with a note for each entry, one
        // note for each key that something names, and one place.
        let truth: usize = self
            .truth
            .iter()
            .map(|entry| Delivery::Full(entry.clone()).encode().len() + 300)
            .sum();
        let most = before + truth + 2 * self.limits.unproved + 4 * 400 + 4_000;
        let now = stored(&self.w, self.asker)?;
        if now > most {
            return Err(format!("{now} bytes on the disk, of {most}").into());
        }
        tally.disk = tally.disk.max(100 * now / most);
        tally.kept += u64::try_from(held.keys().filter(|id| own(id)).count())?;
        Ok(())
    }

    fn run(&mut self, tally: &mut Tally) -> Outcome {
        tally.histories += 1;
        let before = stored(&self.w, self.asker)?;
        for _ in 0..=self.dice.below(3) {
            let cut = if self.dice.chance(30) {
                u64::try_from(self.dice.below(6))?
            } else {
                u64::MAX
            };
            self.walk(cut, tally)?;
            self.check_disk(before, tally)?;
            self.check_answers(tally)?;
            if self.dice.chance(30) {
                self.w.mesh.restart(self.asker)?;
                self.w.mesh.restart(self.twin)?;
            }
        }
        if self.dice.chance(30) {
            self.promote()?;
        }
        self.recover(tally)
    }

    /// The node that may only read gets the right to write, and what it signed
    /// comes to the honest source.
    fn promote(&mut self) -> Outcome {
        let root = self.w.project;
        let grant = Statement::Grant(Grant {
            holder: Holder::Node(self.w.mesh.node(self.reader)?.id()),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        });
        let grant = self.w.mesh.node_mut(self.honest)?.state(root, grant)?;
        self.known.insert(grant.header().id());
        let reader = self.signers.get(1).ok_or("the reader")?;
        for entry in &reader.line {
            self.w.mesh.deliver(self.honest, entry)?;
        }
        // From now on each of its entries may hide something.
        self.known.extend(reader.all.keys());
        self.promoted = Some(ChainId::of(&self.w.mesh.key(self.reader)?.public(), &root));
        Ok(())
    }

    /// An honest walk after all of that brings everything, and the asker
    /// answers as one that never met the source.
    fn recover(&mut self, tally: &mut Tally) -> Outcome {
        let root = self.w.project;
        let found = self.w.mesh.audit(self.asker)?;
        if !found.is_empty() {
            return Err(format!("it disagrees with the standing function: {found:?}").into());
        }
        let wants: Vec<_> = self
            .w
            .mesh
            .node(self.asker)?
            .wants(&root)?
            .cloned()
            .collect();
        let clean = self.w.mesh.blank_twin(self.asker)?;
        self.w.mesh.node_mut(clean)?.want(root, wants.clone())?;
        let source = self.w.mesh.node(self.honest)?.key();
        let mut asked = Vec::new();
        for who in [self.asker, self.twin, clean] {
            self.w.mesh.restart_turns();
            let mut asks = Vec::new();
            loop {
                let mut walk = self.w.mesh.node(who)?.walk(root, source)?;
                let mut step = || {
                    let mesh = &mut self.w.mesh;
                    let mut keep = |ask: &mut Ask| asks.push(ask.encode());
                    mesh.step(&mut walk, self.honest, who, 20_000, &mut keep)
                };
                while step()?.is_some() {}
                if walk.end() != Some(End::Through) {
                    return Err(format!("the honest walk ended with {:?}", walk.end()).into());
                }
                if !walk.is_resumed() {
                    break;
                }
            }
            asked.push(asks);
        }
        if let [one, other, _] = &asked[..]
            && one != other
        {
            return Err("it asks an honest source for something else than its twin".into());
        }
        if self.is_believed() {
            return Ok(());
        }
        let (one, other) = (self.w.mesh.node(self.asker)?, self.w.mesh.node(clean)?);
        let mut has_forks = false;
        for id in records(&self.w, clean)?.keys() {
            let (here, there) = (one.verdict_of(id)?, other.verdict_of(id)?);
            // Who holds the key of a chain can fork it, also below its removal.
            let is_forked = matches!(here, Some(Verdict::Forked(_) | Verdict::Held));
            has_forks |= is_forked;
            if here != there && there == Some(Verdict::Accepted) && !is_forked {
                return Err(format!("{id} is {here:?} and not {there:?}").into());
            }
        }
        // NOTE(ts): it can hold a header or an entry of the honest history that
        // an honest source would not have told it of. That is a gap, since it
        // may hide something. Nothing that the source made is one.
        let there: BTreeSet<Gap> = other
            .missing(&root)?
            .into_iter()
            .flat_map(|(_, gaps)| gaps)
            .collect();
        for (part, gaps) in one.missing(&root)? {
            // That there was no room for what it gave is said beside another gap,
            // and is none by itself.
            let is_room = |gap: &Gap| matches!(gap, Gap::NoRoom { .. });
            if !gaps.is_empty() && gaps.iter().all(is_room) {
                return Err(format!("only room is lacking of {part:?}").into());
            }
            for gap in gaps.into_iter().filter(|gap| !is_room(gap)) {
                let ids = match &gap {
                    Gap::Withheld { chain, number } => one
                        .journal()
                        .at(chain, *number)?
                        .iter()
                        .map(|record| record.header().id())
                        .collect(),
                    Gap::Unjudged(id) => vec![*id],
                    Gap::Behind(head) if Some(head.chain) == self.promoted => continue,
                    _ => Vec::new(),
                };
                // A header below the last entry that a removal leaves may be of
                // the work that was finished, as long as that one is not here.
                let may_hide = |id: &EntryId| self.known.contains(id) || self.is_let(id);
                if !there.contains(&gap) && !ids.iter().any(may_hide) {
                    let whose = self
                        .signers
                        .iter()
                        .position(|signer| ids.iter().any(|id| signer.all.contains_key(id)));
                    let what = format!("{gap:?} {ids:?} of {part:?} by {whose:?}");
                    return Err(format!("it lacks {what}, and not without the source").into());
                }
            }
        }
        for part in &wants {
            let (here, there) = (one.list(root, part)?, other.list(root, part)?);
            if !has_forks && here.is_complete() && there.is_complete() && here.value != there.value
            {
                return Err(format!("it lists {:?}, not {:?}", here.value, there.value).into());
            }
            tally.left_out += u64::try_from(here.left_out.len())?;
        }
        Ok(())
    }
}

/// How two asks that should be the same are not.
/// What an asker asks, and whether its source went on to that by itself.
#[derive(PartialEq, Eq)]
struct Asking {
    ask: Option<Vec<u8>>,
    went_on: bool,
}

fn next_ask<J: Journal>(
    node: &Node<J, Keypair>,
    walk: &mut Walk,
    space: usize,
    is_run: bool,
    is_named: bool,
) -> Outcome<Asking> {
    let on = if is_run {
        node.ask_on(walk)?.filter(|_| is_named)
    } else {
        None
    };
    let went_on = on.is_some();
    let ask = match on {
        Some(_) => Some(walk.asked_entries().encode()),
        None => node.ask(walk, space)?,
    };
    Ok(Asking { ask, went_on })
}

fn differ(one: &Asking, other: &Asking) -> String {
    let [mine, twin] = [one, other].map(|one| one.ask.as_deref().map(Ask::decode));
    format!("it asks {mine:?}, and its twin {twin:?}")
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn whatever_is_drawn_a_walk_costs_what_its_rule_says() -> Outcome {
    let histories = setting("MYKO_HISTORIES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 0);
    let mut workers = Vec::new();
    for thread in 0..threads {
        workers.push(std::thread::spawn(move || {
            let mut tally = Tally::default();
            let mut failures = Vec::new();
            for number in (first..first + histories).filter(|number| number % threads == thread) {
                let seed = number.wrapping_mul(6_151).wrapping_add(17);
                let ran = Case::new(seed).and_then(|mut case| case.run(&mut tally));
                if let Err(failure) = ran {
                    failures.push(format!("{number}: {failure}"));
                }
            }
            (tally, failures)
        }));
    }
    let mut all = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (tally, failed) = worker.join().map_err(|_| "a worker stopped")?;
        all.add(tally);
        failures.extend(failed);
    }
    println!("{all:?}, failures {}", failures.len());
    for failure in failures.iter().take(12) {
        println!("  {failure}");
    }
    assert!(failures.is_empty(), "{} histories fail", failures.len());
    if first == 0 && histories >= DEFAULT_HISTORIES {
        assert_eq!(all.ends.len(), 9, "every end is reached: {:?}", all.ends);
        assert!(all.answers > 0 && all.kept > 0 && all.left_out > 0);
    }
    Ok(())
}
