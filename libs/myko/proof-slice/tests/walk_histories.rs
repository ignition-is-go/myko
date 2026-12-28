//! Random histories of nodes that copy parts of a root from each other.
//!
//! In each, the owner's nodes, two nodes with statements of their own, two
//! nodes of a person with a grant and a phone of the owner write, move
//! things, remove, grant, withdraw, sign receipts, raise a level and fork.
//! Every node walks any other in pieces, is stopped in the middle, loses a
//! commit, changes what it wants and stops copying. One node of the owner
//! never walks and is handed single entries, some as headers alone. Sources
//! lie: a node of the owner about how much there is, and any other about
//! everything. In every third history the root is the owner's own, and a
//! node is lent to it.
//!
//! After each reply two things are checked with what the harness knows and
//! no node does. A node that says an answer is complete holds no header that
//! hides a change of it. A node was given no content that the statements at
//! the source did not let it read.
//!
//! Every node also holds entries of another root of the same owner. Each ask
//! and each honest answer is read as well. An ask names what the asker holds
//! under the root of the walk, or what a receipt there names, and nothing of
//! the other root. An answer gives and names nothing that the statements at the
//! source do not let the asker know.
//!
//! The owner's nodes are its voters too. While all of that goes on they decide
//! versions of the notes and the links. A message between them is lost,
//! repeated or late, a voter loses a commit or is stopped in the middle, and
//! what it learns of a decision comes to it by a message, by a walk or by
//! both. No version is ever decided two ways, no voter signs for a version
//! that it knows to be finished, and none writes again what an entry it holds
//! carries. A node that is no voter keeps no note of votes.
//!
//! At the end every node walks the owner's nodes. What it then holds and
//! answers is compared with a plain reading of its scope: the changes of the
//! whole set that its parts cover, and nothing else for a node that started
//! with nothing. What an entity contains is read twice. What is shown there
//! is what is in it now, and what is held is that and all that was ever
//! placed in it.
//!
//! `MYKO_HISTORIES`, `MYKO_HISTORY_THREADS` and `MYKO_HISTORY_FROM` are as
//! in the histories of standing. With `MYKO_WALK_WAY=asks` a source gives each
//! reply when it is asked, and with `runs` it goes on by itself as far as it
//! can, ahead of what the asker took. Without it both happen.

#![allow(clippy::panic_in_result_fn)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use myko_entry::{
    Access, ActsBy, ActsFor, Ask, Authority, ChainHead, ChainId, Change, Content, Delivery,
    Durable, Edit, Entry, EntryId, FieldEdit, FieldEdits, Finished, Grant, Holder, Lending,
    LendingAccepted, Message, Motion, NodeId, Opened, Part, Payload, Place, Placing, PrincipalId,
    RecordId, RecordVersion, Removal, Removed, Reply, Roles, Root, Scope, Seen, Sequence,
    Statement, Subject, Through, TypeName, Unverified, WallTime,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{
    Awaiting, Draft, End, Gap, Lapse, Limits, Onward, Outcome as Learned, Serving, Shown, Slice,
    Step, Verdict, Walk, WriteError, standing,
};
use myko_proof_slice::{EVERY_ROLE, Outcome, Session, Way, Who, World, note};

const DEFAULT_HISTORIES: u64 = 300;
const NOTES: [&str; 7] = ["x", "x/a", "x/a/b", "y", "y/a", "y/b", "z"];
const FIELDS: [&str; 2] = ["title", "body"];
const ROOMS: [usize; 6] = [1, 90, 400, 1500, 5000, 200_000];

/// The replies that a walk to its end may take.
const WHOLE: usize = 3_000;
/// What a source that answers as a node does never uses up here.
const HONEST: Limits = Limits {
    idle: 12,
    unproved: 1 << 20,
    reading: 8 << 20,
};

fn no_fault(walk: &Walk, from: Who, to: Who) -> Outcome {
    match walk.end() {
        Some(End::Fault(fault)) => {
            Err(format!("{to:?} takes {from:?} for a liar: {fault:?}").into())
        }
        _ => Ok(()),
    }
}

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

/// One walk that a history makes.
struct Trip {
    from: Who,
    to: Who,
    /// The replies after which it is cut.
    most: usize,
    room: usize,
    lies: bool,
}

/// A walk that goes on while others do. Its replies are on their way for as
/// long as the history likes.
struct Flight {
    from: Who,
    to: Who,
    room: usize,
    walk: Walk,
    /// The replies on their way, the oldest first.
    replies: VecDeque<Coming>,
    /// What the source answers next if it goes on by itself.
    next: Option<Onward>,
    /// What it answers now, and the ask when it was asked for that.
    serving: Option<(Serving, Option<Ask>)>,
}

struct Coming {
    reply: Vec<u8>,
    /// What the asker could read when it was made.
    may: Vec<Part>,
    /// What names the ask that the source answers after it.
    next: Option<[u8; 32]>,
}

/// Drops, turns around and adds deliveries.
fn change_entries<'a>(
    entries: &mut Vec<Vec<u8>>,
    others: impl Iterator<Item = &'a Entry>,
    dice: &mut Dice,
) {
    if dice.chance(30) {
        entries.truncate(dice.below(entries.len().saturating_add(1)));
    }
    if dice.chance(20) {
        entries.reverse();
    }
    for entry in others {
        if dice.chance(20) {
            entries.push(Delivery::Withheld(entry.header().clone()).encode());
        }
    }
    if dice.chance(10) {
        entries.push(vec![1, 2, 3]);
    }
}

/// The chains and the removals that receipts name.
#[derive(Default)]
struct Reported(BTreeSet<ChainId>, BTreeSet<EntryId>);

#[derive(Debug, Default)]
struct Tally {
    /// Asks that were read, each with its answer.
    read: u64,
    histories: u64,
    walks: u64,
    cut_walks: u64,
    /// Walks that said they were through of a pass that another one began.
    resumed: u64,
    /// Walks that went on where another one was and were broken off.
    broken_off: u64,
    replies: u64,
    restarts: u64,
    rescoped: u64,
    forks: u64,
    complete: u64,
    incomplete: u64,
    compared: u64,
    withheld: u64,
    moved: u64,
    swept: u64,
    lies: u64,
    failed: u64,
    stopped: u64,
    handed: u64,
    lent: u64,
    crossed: u64,
    /// Walks that were broken off when nothing was lacking any more.
    healed: u64,
    /// Parts that stay unsure for an entry that was handed on without the one
    /// before it, in a chain that no receipt names.
    loose: u64,
    /// The removals that a receipt named and that were not held.
    unheld: u64,
    /// The replies that a source gave without being asked and that were taken.
    went_on: u64,
    /// Replies that something else came in between of, once for each time.
    sliced: u64,
    /// Walks that ended `Through`, after which one more brought nothing.
    through: u64,
    unknown: u64,
    messages: u64,
    decided: u64,
    /// Versions that a node which cannot write had another one carry.
    carried: u64,
    /// Tries that a walk ended, since it brought what they were for.
    overtaken: u64,
    /// Versions finished by late votes after an entry brought them.
    late: u64,
    /// Versions that no entry carries, since every voter's chain forked.
    stranded: u64,
    failed_votes: u64,
    /// Sign-ins with a browser, what was written in them, and their ends by the
    /// browser.
    signed_in: u64,
    in_browser: u64,
    signed_out: u64,
    /// Second entries by the key of a browser.
    twins: u64,
}

impl Tally {
    fn add(&mut self, other: &Self) {
        for (mine, theirs) in [
            (&mut self.read, other.read),
            (&mut self.histories, other.histories),
            (&mut self.walks, other.walks),
            (&mut self.cut_walks, other.cut_walks),
            (&mut self.resumed, other.resumed),
            (&mut self.broken_off, other.broken_off),
            (&mut self.replies, other.replies),
            (&mut self.restarts, other.restarts),
            (&mut self.rescoped, other.rescoped),
            (&mut self.forks, other.forks),
            (&mut self.complete, other.complete),
            (&mut self.incomplete, other.incomplete),
            (&mut self.compared, other.compared),
            (&mut self.withheld, other.withheld),
            (&mut self.moved, other.moved),
            (&mut self.swept, other.swept),
            (&mut self.lies, other.lies),
            (&mut self.failed, other.failed),
            (&mut self.stopped, other.stopped),
            (&mut self.handed, other.handed),
            (&mut self.lent, other.lent),
            (&mut self.crossed, other.crossed),
            (&mut self.went_on, other.went_on),
            (&mut self.sliced, other.sliced),
            (&mut self.through, other.through),
            (&mut self.unheld, other.unheld),
            (&mut self.healed, other.healed),
            (&mut self.loose, other.loose),
            (&mut self.unknown, other.unknown),
            (&mut self.messages, other.messages),
            (&mut self.decided, other.decided),
            (&mut self.carried, other.carried),
            (&mut self.overtaken, other.overtaken),
            (&mut self.late, other.late),
            (&mut self.stranded, other.stranded),
            (&mut self.failed_votes, other.failed_votes),
            (&mut self.signed_in, other.signed_in),
            (&mut self.in_browser, other.in_browser),
            (&mut self.signed_out, other.signed_out),
            (&mut self.twins, other.twins),
        ] {
            *mine = mine.saturating_add(theirs);
        }
    }
}

struct History {
    w: World,
    dice: Dice,
    servers: [Who; 3],
    /// A designated node that copies only some parts.
    phone: Who,
    guests: [Who; 2],
    /// Both nodes of one person.
    persons: [Who; 2],
    person: PrincipalId,
    /// A principal that the owner grants to, whose only node is the second
    /// guest. No node of the owner knows that at first, or perhaps ever.
    newcomer: PrincipalId,
    newcomer_founding: Entry,
    flights: Vec<Flight>,
    /// A node of the owner that never walks. It is handed entries.
    relay: Who,
    /// A node of somebody else, lent to the owner in some histories.
    lent: Who,
    /// The root of whom it is of, when it can be lent.
    lender: Option<Root>,
    /// Nobody names it, and it signs all the same.
    stranger: Who,
    /// What the stranger signed. It counts for nothing.
    strays: BTreeSet<EntryId>,
    /// What a source gave a node since its last walk from there came to an end,
    /// with the chain of each.
    given: BTreeMap<(Who, Who), BTreeMap<EntryId, ChainId>>,
    /// The browsers that a person signed in with at the first server, where the
    /// root is the owner's own. Everything that proves it lies under that root.
    browsers: Vec<Session>,
    /// What a node on the owner's list gave each node in a walk, whole or as a
    /// header.
    vouched: BTreeSet<(Who, EntryId)>,
    /// Every entry any node made, whole, with the root it sits under.
    made: BTreeMap<EntryId, Entry>,
    /// The messages between voters that are on their way.
    mail: Vec<(Who, Who, Message)>,
    /// Every version that some node knew to be finished.
    finished: BTreeMap<(RecordId, RecordVersion), Finished>,
    /// Those of them that no entry carries, since the chain of every voter
    /// forked and a node with a fork writes nothing.
    stranded: BTreeSet<(RecordId, RecordVersion)>,
    trace: Vec<String>,
    /// The root of every chain that any node here has.
    roots: BTreeMap<ChainId, Root>,
    /// The other root.
    elsewhere: Option<Root>,
    /// Who lied to whom. It can have given what it does not hold.
    lied: Vec<(Who, Who)>,
    /// The asks and the answers that were read.
    read: u64,
}

fn link() -> TypeName {
    TypeName::new(&note().package, "Link", 1)
}

fn note_ref(id: &str) -> myko_entry::EntityRef {
    myko_entry::EntityRef {
        ty: note(),
        id: id.into(),
    }
}

fn entity(id: &str) -> Subject {
    Subject::Entity(id.into())
}

fn content_of(entry: &Entry) -> Option<Content> {
    match entry.open() {
        Ok(Opened::Content(content)) => Some(content),
        _ => None,
    }
}

fn change_of(entry: &Entry) -> Option<Change> {
    match content_of(entry)? {
        Content::Change(change) => Some(*change),
        _ => None,
    }
}

/// Whether two names are of one type, whatever their majors.
fn same_type(one: &TypeName, other: &TypeName) -> bool {
    (&one.package, &one.name) == (&other.package, &other.name)
}

fn scope_has(scope: &Scope, change: &Change) -> bool {
    match scope {
        Scope::Root => matches!(change.subject, Subject::Entity(_)),
        Scope::Type(ty) => same_type(ty, &change.ty),
        Scope::Subject { ty, subject } => {
            same_type(ty, &change.ty)
                && match (subject, &change.subject) {
                    (Subject::Entity(one), Subject::Entity(other)) => one == other,
                    (
                        Subject::Edge { from, to },
                        Subject::Edge {
                            from: other_from,
                            to: other_to,
                        },
                    ) => {
                        same_type(&from.ty, &other_from.ty)
                            && from.id == other_from.id
                            && same_type(&to.ty, &other_to.ty)
                            && to.id == other_to.id
                    }
                    _ => false,
                }
        }
    }
}

/// The changes a part covers. `under` gives what a note contains.
fn part_has(part: &Part, change: &Change, under: &dyn Fn(&str) -> BTreeSet<String>) -> bool {
    match part {
        Part::All => true,
        Part::Of(scope) => scope_has(scope, change),
        Part::Under(start) => {
            same_type(&change.ty, &note())
                && matches!(&change.subject, Subject::Entity(id) if under(&start.id).contains(&**id))
        }
        Part::Evidence | Part::Mine | Part::These(_) => false,
    }
}

impl History {
    fn new(seed: u64) -> Outcome<Self> {
        let (mut w, [a, b, c, phone, relay]) = World::with([
            ("a", EVERY_ROLE),
            ("b", EVERY_ROLE),
            ("c", EVERY_ROLE),
            ("phone", Roles::default()),
            ("relay", Roles::default()),
        ])?;
        let guests = [w.mesh.start("guest")?, w.mesh.start("other")?];
        let persons = [w.mesh.start("person")?, w.mesh.start("tablet")?];
        let (person, founding) = w.mesh.found_principal(
            persons[0],
            &[(persons[0], EVERY_ROLE), (persons[1], EVERY_ROLE)],
        )?;
        for who in [a, b, c, persons[1]] {
            w.mesh.deliver(who, &founding)?;
        }
        let (newcomer, newcomer_founding) = w
            .mesh
            .found_principal(guests[1], &[(guests[1], EVERY_ROLE)])?;
        let lent = w.mesh.start("lent")?;
        let (lender, lender_founding) = w.mesh.found_principal(lent, &[(lent, EVERY_ROLE)])?;
        let stranger = w.mesh.start("stranger")?;
        w.join(stranger)?;
        let mut dice = Dice(seed);
        let is_lending = dice.chance(33);
        let mut level = None;
        if is_lending {
            w.join(lent)?;
            w.project = Root::Principal(w.owner);
            let package = note().package;
            level = Some(w.mesh.raise(a, w.project, &[(&*package, 1)])?);
            // One of the owner's nodes was told of the lender.
            w.mesh.node_mut(a)?.want(Root::Principal(lender), [])?;
            w.mesh.deliver(a, &lender_founding)?;
        }
        let mut history = Self {
            made: BTreeMap::new(),
            relay,
            lent,
            lender: is_lending.then_some(Root::Principal(lender)),
            stranger,
            strays: BTreeSet::new(),
            given: BTreeMap::new(),
            browsers: Vec::new(),
            vouched: BTreeSet::new(),
            dice,
            servers: [a, b, c],
            phone,
            guests,
            persons,
            person,
            newcomer,
            newcomer_founding: newcomer_founding.clone(),
            flights: Vec::new(),
            mail: Vec::new(),
            finished: BTreeMap::new(),
            stranded: BTreeSet::new(),
            trace: Vec::new(),
            roots: BTreeMap::new(),
            elsewhere: None,
            lied: Vec::new(),
            read: 0,
            w,
        };
        for entry in history
            .w
            .foundings
            .clone()
            .into_iter()
            .chain([founding, lender_founding, newcomer_founding])
            .chain(level)
        {
            history.made.insert(entry.header().id(), entry);
        }
        let project = history.w.project;
        for server in history.servers {
            history
                .w
                .mesh
                .node_mut(server)?
                .want(project, [Part::All])?;
        }
        for who in history.partial().into_iter().chain([relay]) {
            history.rescope(who)?;
        }
        history.w.mesh.state_quietly();
        history.write_elsewhere(seed.is_multiple_of(2))?;
        Ok(history)
    }

    /// Has the owner's nodes write under another root, and the nodes that know
    /// the owner hold all of it. With `all_know` the others hold it too, and a guest
    /// writes there. They know the owner from the start then.
    fn write_elsewhere(&mut self, all_know: bool) -> Outcome {
        let [a, b, c] = self.servers;
        let owner = self.w.owner;
        let mesh = &mut self.w.mesh;
        let (thing, founding) = mesh.found_thing(a, owner, &note())?;
        let root = Root::Thing(thing);
        self.elsewhere = Some(root);
        let guest = self.guests[0];
        let knows = self.w.foundings[0].clone();
        for who in [b, c, self.phone]
            .into_iter()
            .chain(all_know.then_some(guest))
        {
            mesh.node_mut(who)?.want(root, [Part::All])?;
            mesh.deliver(who, &founding)?;
            mesh.deliver(who, &knows)?;
        }
        let grant = mesh.grant(a, root, guest, "x")?;
        let mut all = vec![founding, grant.clone()];
        for who in [a, b, c, self.phone, a, b] {
            all.push(mesh.write(who, root, "x", "title", b"elsewhere")?);
        }
        if all_know {
            mesh.deliver(guest, &grant)?;
            let draft = myko_proof_slice::relaxed("x", "title", b"elsewhere")?;
            all.push(mesh.write_under(guest, &grant, root, &draft)?);
        }
        all.insert(1, knows);
        let everyone: Vec<_> = self
            .everyone()
            .into_iter()
            .chain([self.relay, self.lent, self.stranger])
            .collect();
        let holders: Vec<_> = if all_know {
            everyone.clone()
        } else {
            vec![a, b, c, self.phone, self.relay]
        };
        for who in holders {
            let mesh = &mut self.w.mesh;
            mesh.node_mut(who)?.want(root, [Part::All])?;
            for entry in &all {
                mesh.deliver(who, entry)?;
            }
        }
        let principals = self
            .made
            .values()
            .filter_map(|entry| entry.header().founds());
        let roots: BTreeSet<_> = principals.chain([root, self.w.project]).collect();
        for who in everyone {
            let key = self.w.mesh.node(who)?.key();
            for root in &roots {
                self.roots.insert(ChainId::of(&key, root), *root);
            }
        }
        Ok(())
    }

    /// Fails when an ask or an honest answer names something that the one who
    /// gets it may not know. `may` is what `to` may read at `from`.
    fn check_said(
        &mut self,
        from: Who,
        to: Who,
        ask: &Ask,
        reply: &Reply,
        may: &[Part],
    ) -> Outcome {
        self.read = self.read.saturating_add(1);
        self.check_ask(from, to, ask)
            .and_then(|()| self.check_reply(from, to, ask, reply, may))
            .map_err(|failure| {
                format!("{failure}, in what {to:?} asked {from:?}: {ask:?} {reply:?}").into()
            })
    }

    /// The chain of each entry of the project that `who` holds, and what the
    /// receipts there name.
    fn known_at(&self, who: Who) -> Outcome<(BTreeMap<EntryId, ChainId>, Reported)> {
        let (mut held, mut reported) = (BTreeMap::new(), Reported::default());
        for record in self.w.mesh.node(who)?.journal().records() {
            let header = record.header();
            if self.roots.get(&header.chain()) != Some(&self.w.project) {
                continue;
            }
            held.insert(header.id(), header.chain());
            if let Delivery::Full(entry) = record.delivery()
                && let Some(Content::Receipt(receipt)) = content_of(entry)
            {
                reported
                    .0
                    .extend(receipt.heads().iter().map(|head| head.chain));
                reported.1.extend(receipt.removals());
                reported.1.extend(receipt.ends());
            }
        }
        Ok((held, reported))
    }

    fn check_ask(&self, from: Who, to: Who, ask: &Ask) -> Outcome {
        let (held, reported) = self.known_at(to)?;
        let chains: BTreeSet<_> = held.values().copied().collect();
        match ask {
            Ask::Entries {
                after, until, tips, ..
            } => {
                if let Some((chain, id)) =
                    tips.iter().find(|(chain, id)| held.get(id) != Some(chain))
                {
                    return Err(format!("it lists {id} of {chain}").into());
                }
                if until.is_some_and(|until| !chains.contains(&until)) {
                    return Err("it goes up to a chain that it holds nothing of".into());
                }
                let theirs: BTreeSet<_> = self.known_at(from)?.0.into_values().collect();
                if !self.lied.contains(&(from, to))
                    && after
                        .is_some_and(|after| !chains.contains(&after) && !theirs.contains(&after))
                {
                    return Err("it goes on after a chain that neither of the two holds".into());
                }
            }
            Ask::Named {
                runs, lacks, rests, ..
            } => {
                let is_known =
                    |chain: &ChainId| chains.contains(chain) || reported.0.contains(chain);
                if let Some((chain, _)) = runs.iter().find(|(chain, _)| !is_known(chain)) {
                    return Err(format!("it names {chain}").into());
                }
                let is_named = |id: &&EntryId| held.contains_key(*id) || reported.1.contains(*id);
                if let Some(id) = lacks.iter().find(|id| !is_named(id)) {
                    return Err(format!("it lacks {id}").into());
                }
                if let Some(id) = rests.iter().find(|id| !held.contains_key(*id)) {
                    return Err(format!("it asks what {id} rests on").into());
                }
            }
        }
        Ok(())
    }

    fn check_reply(&self, from: Who, to: Who, ask: &Ask, reply: &Reply, may: &[Part]) -> Outcome {
        if may.is_empty() {
            return match reply {
                Reply::Nothing => Ok(()),
                _ => Err("it answers who may read nothing".into()),
            };
        }
        let held = self.known_at(from)?.0;
        let (entries, heads) = match reply {
            Reply::Nothing => return Ok(()),
            Reply::Entries { entries, heads, .. } => (entries, heads),
            Reply::Named {
                entries,
                by,
                labels,
                ..
            } => {
                let reads_every = |part: &Part| matches!(part, Part::All | Part::Of(Scope::Root));
                if !labels.is_empty() && !may.iter().any(reads_every) {
                    return Err("it says what a header changes".into());
                }
                (entries, by)
            }
        };
        if let Some(head) = heads
            .iter()
            .find(|head| held.get(&head.entry) != Some(&head.chain))
        {
            return Err(format!("it names {head:?}").into());
        }
        let mut whole = BTreeSet::new();
        let mut shown = BTreeSet::new();
        for bytes in entries {
            let given = Unverified::decode(bytes)?;
            let header = given.header();
            if header.founds().is_some() {
                continue;
            }
            if held.get(&header.id()) != Some(&header.chain()) {
                return Err(format!("it gives {} of another root", header.id()).into());
            }
            shown.insert(header.chain());
            if given.is_full() {
                whole.insert(header.id());
            }
        }
        let mut bases = full(&self.w, to)?;
        bases.extend(&whole);
        self.check_content(from, to, &whole, &bases, may)?;
        if let Ask::Entries { tips, .. } = ask {
            for chain in shown {
                if !tips.iter().any(|(of, _)| *of == chain) && !self.is_for(from, &chain, may)? {
                    return Err(format!("it tells of {chain}, which has nothing for it").into());
                }
            }
        }
        Ok(())
    }

    /// Whether `chain` has something, by what `from` holds, for one that may
    /// read `may`, or something that `from` cannot rule out.
    fn is_for(&self, from: Who, chain: &ChainId, may: &[Part]) -> Outcome<bool> {
        let mut numbers = BTreeSet::new();
        for record in self.w.mesh.node(from)?.journal().records() {
            if record.header().chain() != *chain {
                continue;
            }
            // A fork: no number tells the branches apart.
            if !numbers.insert(record.header().number()) {
                return Ok(true);
            }
            let Delivery::Full(entry) = record.delivery() else {
                return Ok(true);
            };
            let Some(change) = change_of(entry) else {
                return Ok(true);
            };
            if &*change.ty.package == myko_entry::CONTROL
                || may
                    .iter()
                    .any(|part| part_has(part, &change, &|_| BTreeSet::new()))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Those that copy some parts.
    fn partial(&self) -> Vec<Who> {
        let ([one, other], [person, tablet]) = (self.guests, self.persons);
        [self.phone, one, other, person, tablet]
            .into_iter()
            .chain(self.lender.map(|_| self.lent))
            .collect()
    }

    /// Those that write and walk.
    fn everyone(&self) -> Vec<Who> {
        self.servers.into_iter().chain(self.partial()).collect()
    }

    fn is_listed(&self, who: Who) -> bool {
        self.servers.contains(&who) || who == self.phone || who == self.relay
    }

    fn note(&mut self, what: String) {
        self.trace.push(what);
    }

    fn part(&mut self) -> Outcome<Part> {
        let id = self.dice.pick(&NOTES)?;
        Ok(match self.dice.below(10) {
            0 => Part::All,
            1 => Part::Of(Scope::Root),
            2 => Part::Of(Scope::Type(note())),
            3 => Part::Of(Scope::Type(link())),
            4..=6 => Part::Under(note_ref(self.dice.pick(&["x", "x", "y", "x/a"])?)),
            _ => Part::Of(Scope::Subject {
                ty: note(),
                subject: entity(id),
            }),
        })
    }

    fn rescope(&mut self, who: Who) -> Outcome {
        let mut parts = vec![self.part()?];
        if self.dice.chance(40) {
            parts.push(self.part()?);
        }
        self.note(format!("{who:?} wants {parts:?}"));
        let project = self.w.project;
        self.w.mesh.node_mut(who)?.want(project, parts)?;
        self.w.mesh.audited(who)?;
        self.check_claims(who)
    }

    /// As [`History::rescope`], and now and then the journal fails.
    fn rescope_failing(&mut self, who: Who, tally: &mut Tally) -> Outcome {
        self.arm(who)?;
        let outcome = self.rescope(who);
        self.reopened(who, outcome, tally).map(|_| ())
    }

    /// Now and then has the journal of `who` fail in one of its next commits.
    fn arm(&mut self, who: Who) -> Outcome {
        if self.dice.chance(8) {
            let works = u32::try_from(self.dice.below(5))?;
            let stored = self.dice.chance(50);
            self.note(format!(
                "{who:?} loses its commit {works}, stored: {stored}"
            ));
            self.w.mesh.fail_after(who, Some(works), stored)?;
        }
        Ok(())
    }

    /// Opens a node again whose journal failed. Answers whether it had. Any
    /// other failure is one of the history.
    fn reopened(&mut self, who: Who, outcome: Outcome, tally: &mut Tally) -> Outcome<bool> {
        self.w.mesh.fail_after(who, None, false)?;
        if self.w.mesh.node(who)?.failure().is_none() {
            return outcome.map(|()| false);
        }
        if outcome.is_ok() {
            return Err(format!("{who:?} went on though its journal failed").into());
        }
        let project = self.w.project;
        let node = self.w.mesh.node_mut(who)?;
        if node.gaps(&project, &Part::All).is_ok() || node.want(project, []).is_ok() {
            return Err(format!("{who:?} answers though its journal failed").into());
        }
        self.w.mesh.restart(who)?;
        tally.failed = tally.failed.saturating_add(1);
        self.check_claims(who)?;
        Ok(true)
    }

    fn stop(&mut self, who: Who, tally: &mut Tally) -> Outcome {
        self.note(format!("{who:?} stops copying"));
        let project = self.w.project;
        let had = full(&self.w, who)?;
        self.arm(who)?;
        let outcome = match self.w.mesh.node_mut(who)?.stop_copying(project) {
            Ok(()) => self.w.mesh.audited(who),
            Err(error) => Err(error.into()),
        };
        self.reopened(who, outcome, tally)?;
        if full(&self.w, who)? != had {
            return Err(format!("{who:?} lost content when it stopped copying").into());
        }
        tally.stopped = tally.stopped.saturating_add(1);
        self.vouched.retain(|(to, _)| *to != who);
        self.check_claims(who)
    }

    /// The entries that a node still holds whole. One that its writer forgot
    /// can be gone, and nothing could ever explain a header of it.
    fn whole_somewhere(&self) -> Outcome<BTreeSet<EntryId>> {
        let mut found = BTreeSet::new();
        for who in self.everyone() {
            found.extend(full(&self.w, who)?);
        }
        Ok(found)
    }

    /// Hands the relay the next few entries it lacks of one chain, each whole
    /// or as a header alone.
    fn hand(&mut self, tally: &mut Tally) -> Outcome {
        let whole = self.whole_somewhere()?;
        let ids: Vec<_> = whole.iter().copied().collect();
        let picked = self.dice.pick(&ids)?;
        let chain = self.made_as(&picked)?.header().chain();
        let node = self.w.mesh.node(self.relay)?;
        let mut line: Vec<_> = self
            .made
            .values()
            .filter(|entry| entry.header().chain() == chain)
            .filter(|entry| whole.contains(&entry.header().id()))
            .cloned()
            .collect();
        line.retain(|entry| matches!(node.journal().entry(&entry.header().id()), Ok(None)));
        line.sort_by_key(|entry| entry.header().number());
        let skip = usize::from(self.dice.chance(10));
        let most = self.dice.pick(&[1, 2, 5])?;
        for entry in line.iter().skip(skip).take(most) {
            let relay = self.relay;
            if self.dice.chance(60) {
                self.w.mesh.deliver(relay, entry)?;
            } else {
                self.w.mesh.deliver_header(relay, entry)?;
            }
            self.note(format!("the relay is handed {}", entry.header().id()));
            tally.handed = tally.handed.saturating_add(1);
        }
        self.check_claims(self.relay)
    }

    /// Offers the lent node to the owner, or has the owner accept an offer.
    fn lend(&mut self, lender: Root, tally: &mut Tally) -> Outcome {
        let project = self.w.project;
        let (Root::Principal(lender), owner) = (lender, self.w.owner) else {
            return Err("a lender is a principal".into());
        };
        let lent = self.lent;
        // NOTE(ts): an offer whose acceptance was removed is spent. Accepting
        // it again brings nothing back.
        let mut offers = self.offers();
        let removed: BTreeSet<_> = self
            .made
            .values()
            .filter_map(|entry| match content_of(entry) {
                Some(Content::Statement(statement)) => match *statement {
                    Statement::Removal(removal) => {
                        let Removed::Statement(id) = removal.removes;
                        Some(id)
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        for id in &removed {
            if let Some(Content::Statement(statement)) = self.made.get(id).and_then(content_of)
                && let Statement::LendingAccepted(accepted) = *statement
            {
                offers.retain(|offer| *offer != accepted.lending);
            }
        }
        if offers.is_empty() || self.dice.chance(20) {
            let now = self.w.mesh.now().0;
            let ends = self.dice.pick(&[None, None, Some(600_u64)])?;
            let lending = Statement::Lending(Lending {
                lender,
                node: self.w.mesh.node(lent)?.id(),
                borrower: owner,
                not_before: None,
                not_after: ends.map(|after| WallTime(now.saturating_add(after))),
            });
            let made = self.w.mesh.node_mut(lent)?.state(project, lending);
            self.keep(lent, made)?;
            return self.walk(lent, self.servers[0], 9, 1500, tally);
        }
        let accepted = Statement::LendingAccepted(LendingAccepted {
            lending: self.dice.pick(&offers)?,
        });
        let by = if self.dice.chance(70) {
            self.servers[0]
        } else {
            self.dice.pick(&self.servers.clone())?
        };
        let made = self.w.mesh.node_mut(by)?.state(project, accepted);
        if self.keep(by, made)?.is_some() {
            tally.lent = tally.lent.saturating_add(1);
        }
        Ok(())
    }

    fn offers(&self) -> Vec<EntryId> {
        self.made
            .iter()
            .filter(|(_, entry)| {
                matches!(content_of(entry), Some(Content::Statement(statement))
                    if matches!(*statement, Statement::Lending(_)))
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// A change signed by one that nothing names.
    fn stray(&mut self) -> Outcome<Entry> {
        let draft = self.draft()?;
        let mut change = self.w.mesh.change(self.stranger, self.w.owner, draft)?;
        change.by = ActsBy::Statement(EntryId::LEAST);
        let content = Content::Change(Box::new(change));
        let entry = self
            .w
            .mesh
            .forge_content(self.stranger, self.w.project, &content)?;
        self.strays.insert(entry.header().id());
        self.made.insert(entry.header().id(), entry.clone());
        Ok(entry)
    }

    fn made_as(&self, id: &EntryId) -> Outcome<&Entry> {
        let made = self.made.get(id);
        Ok(made.ok_or_else(|| format!("nobody made {id}"))?)
    }

    /// One reply to `to`, changed on its way. A node of the owner is believed
    /// about what a header hides, so it lies about the rest alone.
    fn lie(&mut self, walk: &mut Walk, from: Who, to: Who, room: usize) -> Outcome<Option<usize>> {
        let is_believed = self.is_listed(from);
        self.lied.push((from, to));
        let stray = self.stray()?;
        // A node of the owner says by giving an entry that its chain counts,
        // and nobody can explain one of the stranger, or of a lender whose
        // offer nothing took up.
        let offers = self.offers();
        let ids: Vec<_> = self
            .whole_somewhere()?
            .iter()
            .filter(|id| !is_believed || !self.strays.contains(*id) && !offers.contains(id))
            .copied()
            .collect();
        let mut others = Vec::new();
        for _ in 0..3 {
            others.push({
                let id = self.dice.pick(&ids)?;
                self.made_as(&id)?.clone()
            });
        }
        let parts = [self.part()?, self.part()?];
        let dice = &mut self.dice;
        let mut said = None;
        let lie = |ask: &Ask, reply: &mut Reply| {
            said = Some((ask.clone(), reply.clone()));
            let heads: Vec<_> = others
                .iter()
                .chain([&stray])
                .filter_map(|entry| entry.header().head())
                .collect();
            let invented = |dice: &mut Dice| ChainHead {
                number: Sequence::new(dice.roll()).unwrap_or(Sequence::LAST),
                chain: heads.first().map_or(ChainId::LEAST, |head| head.chain),
                entry: EntryId::LEAST,
            };
            let stray = (!is_believed).then_some(&stray);
            match reply {
                Reply::Nothing => {}
                Reply::Entries {
                    entries,
                    walked,
                    heads: named,
                    more,
                } => {
                    change_entries(entries, others.iter().chain(stray), dice);
                    if is_believed {
                        // It cannot say that it told everything and leave out
                        // some of it, so it says nothing of that.
                        walked.clear();
                    } else if dice.chance(50) {
                        *walked = (0..5).collect();
                    }
                    if dice.chance(40) {
                        *more = dice.chance(50);
                    }
                    if dice.chance(40) {
                        named.extend(heads.iter().copied().chain([invented(dice)]));
                    }
                }
                Reply::Named {
                    entries,
                    by,
                    outside,
                    labels,
                    done,
                } => {
                    change_entries(entries, others.iter().chain(stray), dice);
                    if !is_believed && dice.chance(60) {
                        by.extend(heads.iter().copied().chain([invented(dice)]));
                        outside.extend((0..4).map(|part| (part, vec![(0, dice.roll() % 9)])));
                    }
                    if !is_believed && dice.chance(60) {
                        labels.push((None, vec![(0, dice.roll() % 4)]));
                        for part in &parts {
                            if let Part::Under(start) = part {
                                let placing = Placing {
                                    entity: start.plain(),
                                    into: Some(note_ref("z").plain()),
                                    is_known: dice.chance(80),
                                };
                                labels.push((Some(placing), vec![(dice.roll() % 3, 5)]));
                            }
                        }
                    }
                    if dice.chance(30) {
                        *done = dice.pick(&[1, 2, u64::MAX]).unwrap_or(1);
                    }
                    if is_believed && dice.chance(20) {
                        by.clear();
                    }
                }
            }
        };
        let taken = self
            .w
            .mesh
            .step_changed(walk, from, to, room, |_| (), lie)?;
        if let Some((ask, reply)) = said {
            let may = self.may_read(from, to)?;
            self.check_said(from, to, &ask, &reply, &may)?;
        }
        Ok(taken.map(|taken| taken.len()))
    }

    fn draft(&mut self) -> Outcome<Draft> {
        let id = self.dice.pick(&NOTES)?;
        if self.dice.chance(12) {
            let ends = (self.dice.pick(&NOTES)?, self.dice.pick(&NOTES)?);
            return Ok(Draft {
                ty: link(),
                subject: Subject::Edge {
                    from: note_ref(ends.0),
                    to: note_ref(ends.1),
                },
                edit: Self::set("title", Some(b"linked"))?,
                authority: Authority::Relaxed,
            });
        }
        let edit = match self.dice.below(10) {
            0 => Edit::Remove(Seen::default()),
            1..=3 => {
                let above = self.dice.pick(&["x", "y", "x/a", "z"])?;
                Self::set("in", Some(above.as_bytes()))?
            }
            4 => Self::set("in", None)?,
            _ => {
                let value = self.dice.below(1000).to_string();
                let field = self.dice.pick(&FIELDS)?;
                Self::set(field, Some(value.as_bytes()))?
            }
        };
        Ok(Draft {
            ty: note(),
            subject: entity(id),
            edit,
            authority: Authority::Relaxed,
        })
    }

    fn set(field: &str, value: Option<&[u8]>) -> Outcome<Edit> {
        Ok(Edit::Fields(
            FieldEdits::new(vec![FieldEdit {
                field: field.into(),
                value: value.map(Payload::new),
                seen: Seen::default(),
            }])
            .ok_or("an edit names a field")?,
        ))
    }

    /// Keeps what a node made. A node that may not write answers so, and
    /// that is no failure of a history.
    fn keep(&mut self, by: Who, made: Result<Entry, WriteError>) -> Outcome<Option<Entry>> {
        match made {
            Ok(entry) => {
                self.note(format!(
                    "{by:?} made {} at {:?}: {:?}",
                    entry.header().id(),
                    entry.header().number(),
                    content_of(&entry)
                ));
                self.made.insert(entry.header().id(), entry.clone());
                self.w.mesh.audited(by)?;
                Ok(Some(entry))
            }
            Err(WriteError::NotAccepted(_) | WriteError::Level(_)) => Ok(None),
            Err(other) => Err(other.into()),
        }
    }

    /// The statements `who` holds that name it, whole.
    fn statements_of(&self, who: Who) -> Outcome<Vec<EntryId>> {
        let id = self.w.mesh.node(who)?.id();
        Ok(self
            .made
            .iter()
            .filter(|(_, entry)| {
                matches!(content_of(entry), Some(Content::Statement(statement))
                    if names(&statement, id))
            })
            .map(|(id, _)| *id)
            .collect())
    }

    fn write(&mut self, by: Who) -> Outcome<Option<Entry>> {
        let project = self.w.project;
        let mut draft = self.draft()?;
        if let myko_node::LevelReading::At(level) = self.w.mesh.level(by, project, &draft.ty)? {
            draft.ty.major = level;
        }
        let person = self.person;
        let made = if by == self.lent {
            let offers = self.offers();
            if offers.is_empty() {
                return Ok(None);
            }
            let under = self.dice.pick(&offers)?;
            self.w.mesh.node_mut(by)?.write_under(project, under, draft)
        } else if self.persons.contains(&by) {
            self.w.mesh.node_mut(by)?.write_for(project, person, draft)
        } else if self.guests.contains(&by) {
            let statements = self.statements_of(by)?;
            if statements.is_empty() {
                return Ok(None);
            }
            let under = self.dice.pick(&statements)?;
            self.w.mesh.node_mut(by)?.write_under(project, under, draft)
        } else if self.dice.chance(70) {
            self.w.mesh.node_mut(by)?.write_seen(project, draft)
        } else {
            self.w.mesh.node_mut(by)?.write(project, draft)
        };
        self.keep(by, made)
    }

    fn state(&mut self) -> Outcome {
        let project = self.w.project;
        let by = self.dice.pick(&self.servers.clone())?;
        let id = self.dice.pick(&NOTES)?;
        let ends = self.dice.pick(&[None, None, None, Some(400), Some(3000)])?;
        let now = self.w.mesh.now().0;
        let not_after = ends.map(|after: u64| WallTime(now.saturating_add(after)));
        let statement = match self.dice.below(10) {
            0 | 1 => {
                let statements: Vec<_> = self
                    .made
                    .values()
                    .filter(|entry| {
                        matches!(content_of(entry), Some(Content::Statement(statement))
                            if !matches!(*statement, Statement::Removal(_)))
                    })
                    .cloned()
                    .collect();
                if statements.is_empty() {
                    return Ok(());
                }
                let gone = self.dice.pick(&statements)?;
                let mut heads = Vec::new();
                for who in self.partial() {
                    let key = self.w.mesh.node(who)?.key();
                    let chain = myko_entry::ChainId::of(&key, &project);
                    if let myko_node::HeadReading::Current(head) =
                        self.w.mesh.node(by)?.head(&chain)?
                        && self.dice.chance(80)
                    {
                        heads.push(head);
                    }
                }
                Statement::Removal(
                    Removal::new(Removed::Statement(gone.header().id()), heads)
                        .ok_or("a removal names each chain once")?,
                )
            }
            2 => Statement::ActsFor(ActsFor {
                node: self.w.mesh.node(self.guests[1])?.id(),
                principal: self.w.owner,
                not_before: None,
                not_after,
            }),
            kind => Statement::Grant(Grant {
                holder: match kind {
                    3 | 4 => Holder::Principal(self.person),
                    5 => Holder::Principal(self.newcomer),
                    _ => {
                        let guest = self.dice.pick(&self.guests.clone())?;
                        Holder::Node(self.w.mesh.node(guest)?.id())
                    }
                },
                access: self
                    .dice
                    .pick(&[Access::Write, Access::Write, Access::Read])?,
                scope: match self.dice.below(5) {
                    0 => Scope::Root,
                    1 => Scope::Type(note()),
                    2 => Scope::Type(link()),
                    _ => Scope::Subject {
                        ty: note(),
                        subject: entity(id),
                    },
                },
                not_before: None,
                not_after,
            }),
        };
        let made = self.w.mesh.node_mut(by)?.state(project, statement);
        self.keep(by, made)?;
        Ok(())
    }

    /// One node's disk is set back by one write, so it signs two entries
    /// with one number. The lost one is held elsewhere.
    fn fork(&mut self, tally: &mut Tally) -> Outcome {
        let everyone = self.everyone();
        let by = self.dice.pick(&everyone)?;
        let disk = self.w.mesh.snapshot(by)?;
        let Some(lost) = self.write(by)? else {
            return Ok(());
        };
        let to = self.dice.pick(&self.servers.clone())?;
        self.w.mesh.roll_back(by, disk)?;
        if to == by {
            return self.w.mesh.deliver(by, &lost).map(|_| ());
        }
        self.w.mesh.deliver(to, &lost)?;
        self.note(format!("{by:?} forgot it, and {to:?} was handed it"));
        self.write(by)?;
        tally.forks = tally.forks.saturating_add(1);
        Ok(())
    }

    /// Whether a grant to `holder` is one to `who`, as far as `at` can tell.
    fn is_held_by(&self, holder: &Holder, who: Who, at: Who) -> Outcome<bool> {
        Ok(match holder {
            Holder::Node(node) => *node == self.w.mesh.node(who)?.id(),
            Holder::Principal(principal) if *principal == self.newcomer => {
                self.guests[1] == who && self.knows_newcomer(at)?
            }
            Holder::Principal(principal) => {
                *principal == self.person && self.persons.contains(&who)
            }
        })
    }

    fn knows_newcomer(&self, who: Who) -> Outcome<bool> {
        let id = self.newcomer_founding.header().id();
        Ok(self.w.mesh.node(who)?.journal().entry(&id)?.is_some())
    }

    /// Tells a node of the owner whose node the newcomer is.
    fn introduce(&mut self, to: Who) -> Outcome {
        self.note(format!("{to:?} is told of the newcomer"));
        let node = self.w.mesh.node_mut(to)?;
        node.want(Root::Principal(self.newcomer), [])?;
        self.w.mesh.deliver(to, &self.newcomer_founding)?;
        Ok(())
    }

    /// The parts `who` may read at `source`, read plainly: from the entries
    /// the source shows as accepted, the statements that name `who`, less
    /// those that a removal it holds names and those out of their time. A
    /// removal is final, so one past a fork counts as well. An offer ends with
    /// the removal of any one acceptance of it.
    fn may_read(&self, source: Who, who: Who) -> Outcome<Vec<Part>> {
        if self.is_listed(who) {
            return Ok(vec![Part::All]);
        }
        let id = self.w.mesh.node(who)?.id();
        let node = self.w.mesh.node(source)?;
        let mut parts = Vec::new();
        let mut gone = BTreeSet::new();
        // Each acceptance, with the offer it takes up and whether it is past
        // a fork.
        let mut taken_up = Vec::new();
        let now = self.w.mesh.now();
        for record in node.journal().records() {
            let Delivery::Full(entry) = record.delivery() else {
                continue;
            };
            let is_accepted = record.shelf == Shelf::Accepted;
            if !is_accepted && record.shelf != Shelf::Held {
                continue;
            }
            if self.roots.get(&entry.header().chain()) == self.elsewhere.as_ref() {
                continue;
            }
            let Some(Content::Statement(statement)) = content_of(entry) else {
                continue;
            };
            let part = match &*statement {
                Statement::Removal(removal) => {
                    let Removed::Statement(statement) = removal.removes;
                    gone.insert(statement);
                    continue;
                }
                Statement::LendingAccepted(accepted) => {
                    taken_up.push((entry.header().id(), accepted.lending, is_accepted));
                    continue;
                }
                _ if !is_accepted => continue,
                Statement::Grant(grant)
                    if self.is_held_by(&grant.holder, who, source)?
                        && grant.not_after.is_none_or(|end| now <= end) =>
                {
                    Part::Of(grant.scope.clone())
                }
                Statement::ActsFor(acts)
                    if acts.node == id && acts.not_after.is_none_or(|end| now <= end) =>
                {
                    Part::All
                }
                Statement::Lending(lending)
                    if lending.node == id && lending.not_after.is_none_or(|end| now <= end) =>
                {
                    Part::All
                }
                _ => continue,
            };
            parts.push((entry.header().id(), part));
        }
        let is_offer = self.offers();
        let speaks = |id: &EntryId| {
            let mut halves = taken_up.iter().filter(|(_, offer, _)| offer == id);
            !is_offer.contains(id)
                || (halves.clone().all(|(half, ..)| !gone.contains(half))
                    && halves.any(|(.., is_accepted)| *is_accepted))
        };
        Ok(parts
            .into_iter()
            .filter(|(id, _)| !gone.contains(id) && speaks(id))
            .map(|(_, part)| part.plain())
            .collect())
    }

    /// What `at` shows to be contained in each note, itself included, worked
    /// out by trying every note until nothing is added.
    fn under(&self, at: Who, start: &str) -> Outcome<BTreeSet<String>> {
        let node = self.w.mesh.node(at)?;
        let mut above = BTreeMap::new();
        for id in NOTES {
            let shown = node.shown(self.w.project, &note(), &entity(id), "in").value;
            let named = match shown {
                Shown::Value(value) | Shown::Older { value, .. } => Some(value),
                Shown::Collision(alternates) => {
                    alternates.into_iter().filter_map(|one| one.value).min()
                }
                _ => None,
            };
            let touched = !matches!(
                node.shown(self.w.project, &note(), &entity(id), "title")
                    .value,
                Shown::Unknown
            );
            let container = match named {
                Some(named) => Some(String::from_utf8(named)?),
                None => id.rsplit_once('/').map(|(above, _)| above.to_owned()),
            };
            if let Some(container) = container.filter(|_| touched) {
                above.insert(id.to_owned(), container);
            }
        }
        let mut found = BTreeSet::from([start.to_owned()]);
        loop {
            let more: Vec<_> = above
                .iter()
                .filter(|(id, container)| found.contains(*container) && !found.contains(*id))
                .map(|(id, _)| id.clone())
                .collect();
            if more.is_empty() {
                return Ok(found);
            }
            found.extend(more);
        }
    }

    /// All that the changes among `ids` ever placed in `start`, whether or not
    /// they stand and whoever holds what they say.
    fn ever_under(&self, ids: &BTreeSet<EntryId>, start: &str) -> BTreeSet<String> {
        let mut placed: BTreeSet<(String, String)> = BTreeSet::new();
        for id in ids.difference(&self.strays) {
            let Some(change) = self.made.get(id).and_then(change_of) else {
                continue;
            };
            let Subject::Entity(entity) = &change.subject else {
                continue;
            };
            if let Some((above, _)) = entity.rsplit_once('/') {
                placed.insert((entity.to_string(), above.to_owned()));
            }
            if let Edit::Fields(edits) = &change.edit {
                for edit in edits.edits().iter().filter(|edit| &*edit.field == "in") {
                    if let Some(value) = &edit.value {
                        let above = String::from_utf8_lossy(value.as_bytes()).into_owned();
                        placed.insert((entity.to_string(), above));
                    }
                }
            }
        }
        let mut found = BTreeSet::from([start.to_owned()]);
        loop {
            let before = found.len();
            for (id, above) in &placed {
                if found.contains(above) {
                    found.insert(id.clone());
                }
            }
            if found.len() == before {
                return found;
            }
        }
    }

    /// What a write in the session `id` rests on: the entry that began it, and
    /// the page, the account and the keys that this names.
    fn sign_in_of(&self, id: &EntryId) -> Vec<EntryId> {
        let mut on = vec![*id];
        if let Some(Content::Statement(statement)) = self.made.get(id).and_then(content_of)
            && let Statement::Session(session) = *statement
        {
            on.extend([session.terms.page, session.terms.login, session.keys]);
        }
        on
    }

    /// Signs the owner or the person in with a new browser at the first server.
    /// Only that server holds what proves it. The rest have to walk it.
    fn sign_in(&mut self, tally: &mut Tally) -> Outcome {
        let (at, project) = (self.servers[0], self.w.project);
        let person = self.dice.pick(&[self.w.owner, self.person])?;
        let had = full(&self.w, at)?;
        let rights = [(project, note()), (project, link())];
        // A page, an account or keys that were withdrawn sign nobody in, and a
        // server whose chain forked states nothing.
        let begun = self.w.mesh.session(at, person, &rights);
        for id in full(&self.w, at)?.difference(&had) {
            let record = self.w.mesh.node(at)?.journal().entry(id)?;
            let Some(Delivery::Full(entry)) = record.map(|record| record.delivery().clone()) else {
                return Err("a statement of the server is not held".into());
            };
            self.keep(at, Ok(entry))?;
        }
        if let Ok(session) = begun {
            self.roots
                .insert(ChainId::of(&session.key, &project), project);
            self.browsers.push(session);
            tally.signed_in = tally.signed_in.saturating_add(1);
        }
        Ok(())
    }

    /// A browser writes, or signs out. Now and then it says so to another server
    /// than the first. Now and then somebody who has its key signs a second
    /// entry with the same number.
    fn use_browser(&mut self, tally: &mut Tally) -> Outcome {
        if self.browsers.is_empty() {
            return self.sign_in(tally);
        }
        let project = self.w.project;
        let at = self.dice.below(self.browsers.len());
        let signs_out = self.dice.chance(12);
        let mut draft = self.draft()?;
        if let myko_node::LevelReading::At(level) =
            self.w.mesh.level(self.servers[0], project, &draft.ty)?
        {
            draft.ty.major = level;
        }
        let other = self.draft()?.edit;
        let session = self.browsers.get(at).ok_or("a browser")?;
        let server = self.servers[0];
        let Ok(place) = self.w.mesh.next_place(server, &session.key, project) else {
            // Its chain forked. It is over.
            self.browsers.swap_remove(at);
            return Ok(());
        };
        let entry = if signs_out {
            let id = session.statement.header().id();
            let end = Removal::new(Removed::Statement(id), Vec::new()).ok_or("an end")?;
            let through = Through {
                session: id,
                proof: None,
                statement: Statement::Removal(end),
            };
            // The person who signed in may end it. Said as somebody who could
            // withdraw anything, it would need a proof, and is refused.
            let content = if self.dice.chance(80) {
                Content::Statement(Box::new(through.statement))
            } else {
                Content::Through(Box::new(through))
            };
            tally.signed_out = tally.signed_out.saturating_add(1);
            self.w.mesh.forge_in_session(session, project, &content)?
        } else {
            tally.in_browser = tally.in_browser.saturating_add(1);
            self.w.mesh.session_write(session, project, &draft)?
        };
        let twin = match content_of(&entry) {
            Some(Content::Change(mut change)) if self.dice.chance(8) => {
                change.edit = other;
                let key = self.w.mesh.session_key(session)?;
                let content = Content::Change(change);
                let forge = |place| self.w.mesh.forge_with_key(&key, server, place, &content);
                Some(forge(place)?)
            }
            _ => None,
        };
        let to = if self.dice.chance(85) {
            self.servers[0]
        } else {
            self.dice.pick(&self.servers.clone())?
        };
        self.hear_browser(to, entry)?;
        if let Some(twin) = twin {
            let to = self.dice.pick(&self.servers.clone())?;
            self.hear_browser(to, twin)?;
            tally.twins = tally.twins.saturating_add(1);
        }
        Ok(())
    }

    /// Hands `to` what a browser said, or the first server when `to` never
    /// heard of the sign-in and so keeps nothing of it.
    fn hear_browser(&mut self, to: Who, entry: Entry) -> Outcome {
        let mut at = to;
        if let Verdict::Refused(_) = self.w.mesh.deliver(to, &entry)?
            && let id = entry.header().id()
            && self.w.mesh.node(to)?.journal().entry(&id)?.is_none()
        {
            at = self.servers[0];
            self.w.mesh.deliver(at, &entry)?;
        }
        self.keep(at, Ok(entry))?;
        Ok(())
    }

    /// Whether an entry of a browser can stand at `who`. Once two entries share
    /// a number the key is a copied one, and once something that the sign-in
    /// rests on was withdrawn it is over. Then only what a receipt of an owner's
    /// node reaches can stand, or what the end itself leaves.
    fn may_stand_in_a_browser(&self, who: Who, by: &Session, entry: &Entry) -> Outcome<bool> {
        let chain = entry.header().chain();
        let on = self.sign_in_of(&by.statement.header().id());
        let node = self.w.mesh.node(who)?;
        let mut is_over = false;
        let mut numbers = BTreeSet::new();
        let mut is_forked = false;
        let mut is_named = false;
        for record in node.journal().records() {
            let header = record.header();
            if let Some(Content::Statement(statement)) =
                self.made.get(&header.id()).and_then(content_of)
                && let Statement::Removal(removal) = *statement
                && let Removed::Statement(removed) = removal.removes
                && on.contains(&removed)
                && removal.last_in(&chain).map(|head| head.number) < entry.header().number()
            {
                let end = node.standing_of(&header.id())?;
                is_over |= end.is_some_and(|end| end.verdict == Verdict::Accepted);
            }
            is_forked |= header.chain() == chain && !numbers.insert(header.number());
            if let Delivery::Full(held) = record.delivery()
                && let Some(Content::Receipt(receipt)) = content_of(held)
                && let Some(head) = receipt.head_in(&chain)
            {
                is_named |= self.is_up_to(&head.entry, &entry.header().id());
            }
        }
        Ok(!is_forked && !is_over || is_named)
    }

    /// Whether `who` can know that the chain of `entry` counts: its signer is
    /// on the owner's list, or a statement that `who` holds names it.
    fn counts(&self, who: Who, entry: &Entry) -> Outcome<bool> {
        self.is_named_by(who, entry, |_| true)
    }

    /// Whether `entry` is `head` or one before it on the same branch.
    fn is_up_to(&self, head: &EntryId, entry: &EntryId) -> bool {
        let mut next = Some(*head);
        while let Some(at) = next {
            if at == *entry {
                return true;
            }
            next = match self.made.get(&at).map(|made| &made.header().fields().place) {
                Some(Place::Next(link)) => Some(link.previous()),
                _ => None,
            };
        }
        false
    }

    /// The same, of the statements that `is_meant` says yes to.
    fn is_named_by(
        &self,
        who: Who,
        entry: &Entry,
        is_meant: impl Fn(&Statement) -> bool,
    ) -> Outcome<bool> {
        let chain = entry.header().chain();
        let browser = self
            .browsers
            .iter()
            .find(|browser| ChainId::of(&browser.key, &self.w.project) == chain);
        if let Some(browser) = browser {
            let node = self.w.mesh.node(who)?;
            let began = node.standing_of(&browser.statement.header().id())?;
            let holds = began.is_some_and(|began| began.verdict == Verdict::Accepted);
            return Ok(holds && self.may_stand_in_a_browser(who, browser, entry)?);
        }
        for writer in self.everyone().into_iter().chain([self.relay, self.lent]) {
            let node = self.w.mesh.node(writer)?;
            if ChainId::of(&node.key(), &self.w.project) != chain {
                continue;
            }
            let id = node.id();
            return Ok(self.is_listed(writer)
                || full(&self.w, who)?
                    .iter()
                    .filter_map(|held| self.made.get(held).and_then(content_of))
                    .any(|content| match content {
                        Content::Statement(statement) if is_meant(&statement) => {
                            names(&statement, id)
                                || match *statement {
                                    Statement::Lending(lending) => lending.node == id,
                                    Statement::Grant(grant) => {
                                        self.is_held_by(&grant.holder, writer, who).unwrap_or(false)
                                    }
                                    _ => false,
                                }
                        }
                        _ => false,
                    }));
        }
        Ok(false)
    }

    /// Whether `entry` would not be in force at `who` if it were held whole, since
    /// the right of its signer was removed or ended, whether or not its chain
    /// forked, or since what names its signer is not in force yet, or does not let
    /// it write. The rules of standing say so, of all that `who` holds.
    ///
    /// The second is a gap once a node of the owner gave the entry. The third is
    /// none, whoever gave it.
    fn is_lost(&self, who: Who, entry: &Entry) -> Outcome<bool> {
        let id = entry.header().id();
        let mut set = BTreeMap::new();
        for held in self.everyone().into_iter().chain([self.relay, self.lent]) {
            for record in self.w.mesh.snapshot(held)?.records() {
                let is_whole = matches!(record.delivery(), Delivery::Full(_));
                if record.header().id() == id && is_whole {
                    set.insert(id, record.durable().clone());
                }
            }
        }
        for record in self.w.mesh.snapshot(who)?.records() {
            set.entry(record.header().id())
                .or_insert_with(|| record.durable().clone());
        }
        let now = self.w.mesh.now();
        let verdict = |set: &BTreeMap<EntryId, Durable>| {
            let mut stands = standing(set.values(), now);
            stands.remove(&id).map(|stands| stands.verdict)
        };
        let mut said = verdict(&set);
        if let Some(Verdict::Forked(fork)) = said {
            // NOTE(ts): an answer gives one reason, and a fork comes before a
            // right that is lost. So the other branches are taken away.
            let mut branch = BTreeSet::new();
            let mut next = Some(id);
            while let Some(at) = next.filter(|at| branch.insert(*at)) {
                next = match set.get(&at).map(|held| &held.header().fields().place) {
                    Some(Place::Next(link)) => Some(link.previous()),
                    _ => None,
                };
            }
            set.retain(|at, held| {
                let header = held.header();
                header.chain() != fork.chain
                    || header.number() < Some(fork.number)
                    || branch.contains(at)
            });
            said = verdict(&set);
        }
        Ok(match said {
            Some(Verdict::NotInForce(Lapse::Removed { .. } | Lapse::Expired { .. })) => true,
            // NOTE(ts): an accepted lending waits for the founding of its lender,
            // which can come some replies later.
            // NOTE(ts): a grant to read names a signer too, and the grant to write
            // may not have come, or as a header alone.
            Some(Verdict::Pending(Awaiting::Statement(by)))
                if !full(&self.w, who)?.contains(&by) =>
            {
                let lets_write = |statement: &Statement| match statement {
                    Statement::Grant(grant) => grant.access.allows(Access::Write),
                    _ => true,
                };
                !self.is_named_by(who, entry, lets_write)?
            }
            Some(Verdict::Pending(Awaiting::Statement(by)))
                if !self.vouched.contains(&(who, id)) =>
            {
                let mut stands = standing(set.values(), now);
                let by = stands.remove(&by).map(|stands| stands.verdict);
                matches!(by, Some(Verdict::Pending(_)))
            }
            _ => false,
        })
    }

    /// Fails when a receipt that counts at `who` names a removal, and `who`
    /// neither holds the removal nor names it as a gap.
    fn check_removals(&self, who: Who, tally: &mut Tally) -> Outcome {
        let node = self.w.mesh.node(who)?;
        let gaps = node.gaps(&self.w.project, &Part::All)?;
        if gaps.contains(&Gap::Stopped) {
            return Ok(());
        }
        for record in node.journal().records() {
            let header = record.header();
            if self.roots.get(&header.chain()) != Some(&self.w.project) {
                continue;
            }
            let Delivery::Full(entry) = record.delivery() else {
                continue;
            };
            let Some(Content::Receipt(receipt)) = content_of(entry) else {
                continue;
            };
            let standing = node.standing_of(&header.id())?;
            if standing.is_none_or(|it| it.verdict != Verdict::Accepted) {
                continue;
            }
            for removal in receipt.removals() {
                // NOTE(ts): a signer names each header that it cannot read, since
                // it may be a removal. When it is none, a source may say so.
                let is_removal = match self.made.get(removal).and_then(content_of) {
                    Some(Content::Statement(statement)) => {
                        matches!(*statement, Statement::Removal(_))
                    }
                    Some(Content::Through(through)) => {
                        matches!(through.statement, Statement::Removal(_))
                    }
                    _ => false,
                };
                if !is_removal || node.journal().entry(removal)?.is_some() {
                    continue;
                }
                if !gaps.contains(&Gap::Removal(*removal)) {
                    let receipt = header.id();
                    return Err(format!(
                        "{who:?} lacks {removal}, which {receipt} names, and says {gaps:?}"
                    )
                    .into());
                }
                tally.unheld = tally.unheld.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Fails when `who` says an answer is complete and holds a header that
    /// hides a change of it.
    fn check_claims(&self, who: Who) -> Outcome {
        let node = self.w.mesh.node(who)?;
        let project = self.w.project;
        let mut hidden = Vec::new();
        let mut seen = BTreeSet::new();
        let left = node.list(project, &Part::All)?.left_out;
        for record in node.journal().records() {
            // NOTE(ts): a write whose right is lost places nothing, and the node
            // lists its chain.
            let is_nothing = matches!(record.delivery(), Delivery::Withheld(_))
                && left.contains(&record.header().chain())
                && match self.made.get(&record.header().id()) {
                    Some(entry) => self.is_lost(who, entry)?,
                    None => false,
                };
            if !is_nothing {
                seen.insert(record.header().id());
            }
            if self.strays.contains(&record.header().id()) {
                continue;
            }
            if let Delivery::Withheld(header) = record.delivery()
                && let Some(entry) = self.made.get(&header.id())
                && let Some(change) = change_of(entry)
            {
                hidden.push((header.id(), change));
            }
        }
        let mut parts: Vec<_> = NOTES
            .iter()
            .map(|id| Scope::Subject {
                ty: note(),
                subject: entity(id),
            })
            .chain([Scope::Root, Scope::Type(note()), Scope::Type(link())])
            .map(Part::Of)
            .collect();
        parts.push(Part::All);
        parts.extend(["x", "y", "x/a"].map(|id| Part::Under(note_ref(id))));
        for part in parts {
            if !node.gaps(&project, &part)?.is_empty() {
                continue;
            }
            for (id, change) in &hidden {
                let entry = self.made_as(id)?;
                if part_has(&part, change, &|start| self.ever_under(&seen, start))
                    && self.counts(who, entry)?
                {
                    let left = node.list(project, &part)?.left_out;
                    if self.is_lost(who, entry)? && left.contains(&entry.header().chain()) {
                        continue;
                    }
                    return Err(format!("{who:?} calls {part:?} complete and lacks {id}").into());
                }
            }
        }
        Ok(())
    }

    /// Fails when `to` was given content that the statements at `from` did
    /// not let it read.
    fn check_given(&self, from: Who, to: Who, had: &BTreeSet<EntryId>, may: &[Part]) -> Outcome {
        let full = full(&self.w, to)?;
        let new: BTreeSet<_> = full.difference(had).copied().collect();
        self.check_content(from, to, &new, &full, may)
    }

    /// The same for the entries `given`, when `to` holds `whole` with them.
    fn check_content(
        &self,
        from: Who,
        to: Who,
        given: &BTreeSet<EntryId>,
        whole: &BTreeSet<EntryId>,
        may: &[Part],
    ) -> Outcome {
        let id = self.w.mesh.node(to)?.id();
        let bases: BTreeSet<_> = whole
            .iter()
            .filter_map(|id| change_of(self.made.get(id)?))
            .flat_map(|change| match change.by {
                ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => vec![id],
                ActsBy::Session { session, grant, .. } => {
                    let mut on = self.sign_in_of(&session);
                    on.extend(grant);
                    on
                }
                ActsBy::Designation(_) => Vec::new(),
            })
            .chain(
                whole
                    .iter()
                    .flat_map(|id| match self.made.get(id).and_then(content_of) {
                        Some(Content::Through(through)) => self.sign_in_of(&through.session),
                        _ => Vec::new(),
                    }),
            )
            .collect();
        for given in given {
            let entry = self.made_as(given)?;
            let allowed = match content_of(entry) {
                Some(Content::Change(change)) => {
                    if self.strays.contains(given) {
                        continue;
                    }
                    let evidence = &*change.ty.package == myko_entry::CONTROL
                        && !change.ty.name.contains("reads");
                    evidence
                        || may
                            .iter()
                            .any(|part| part_has(part, &change, &|_| BTreeSet::new()))
                }
                Some(Content::Statement(statement)) => match &*statement {
                    Statement::Removal(_) | Statement::LendingAccepted(_) => true,
                    statement => {
                        may.contains(&Part::All)
                            || names(statement, id)
                            || matches!(statement, Statement::Grant(grant)
                                if self.is_held_by(&grant.holder, to, from)?)
                            || matches!(statement, Statement::Lending(lending) if lending.node == id)
                            || bases.contains(given)
                    }
                },
                _ => true,
            };
            if !allowed {
                return Err(format!(
                    "{from:?} gave {to:?} {given}, which it may not read: {:?}, of {may:?}",
                    content_of(entry)
                )
                .into());
            }
        }
        Ok(())
    }

    /// Every record that a version was decided of.
    fn records(&self) -> BTreeSet<RecordId> {
        self.finished
            .keys()
            .map(|(record, _)| record.clone())
            .collect()
    }

    /// Notes a finished version. Fails when it was finished as another
    /// change before.
    fn is_finished(&mut self, finished: &Finished) -> Outcome {
        let record = finished.motion.record(self.w.project);
        let key = (record, finished.version());
        let known = self.finished.entry(key).or_insert_with(|| finished.clone());
        if known.motion.hash() != finished.motion.hash() {
            return Err(format!("decided two ways: {known:?} and {finished:?}").into());
        }
        Ok(())
    }

    /// The highest version of `record` that an entry which `who` holds whole
    /// and takes as accepted carries, read plainly.
    fn carried_at(&self, who: Who, record: &RecordId) -> Outcome<RecordVersion> {
        let node = self.w.mesh.node(who)?;
        Ok(full(&self.w, who)?
            .iter()
            .filter(|id| {
                node.standing_of(id)
                    .ok()
                    .flatten()
                    .is_some_and(|now| now.verdict == Verdict::Accepted)
            })
            .filter_map(|id| change_of(self.made.get(id)?))
            .filter(|change| Motion::of(change).record(self.w.project) == *record)
            .filter_map(|change| Some(change.authority.decision()?.record))
            .max()
            .unwrap_or(RecordVersion(0)))
    }

    /// Checks what `who` answers of the records that were decided. It knows
    /// every version that an entry it holds carries, waits for none of them,
    /// and keeps notes of votes only as a voter.
    fn check_decisions(&mut self, who: Who) -> Outcome {
        let is_voter = self.servers.contains(&who);
        for record in self.records() {
            let carried = self.carried_at(who, &record)?;
            let newest = self.w.mesh.node(who)?.newest(&record)?;
            let version = newest.as_ref().map_or(RecordVersion(0), Finished::version);
            if version < carried {
                return Err(format!("{who:?} holds {carried:?} and says {version:?}").into());
            }
            if let Some(finished) = &newest {
                self.is_finished(finished)?;
            }
            let waits = self.w.mesh.node(who)?.waiting()?;
            if waits
                .iter()
                .any(|one| one.record == record && one.version <= version)
            {
                return Err(format!("{who:?} waits for a version it knows: {waits:?}").into());
            }
        }
        // The name of a note of a walk starts with a root.
        let notes = self.w.mesh.node(who)?.journal().notes()?;
        if !is_voter && notes.iter().any(|note| note.name.first() == Some(&0)) {
            return Err(format!("{who:?} is no voter and keeps what one does").into());
        }
        Ok(())
    }

    /// Takes the entries into the history that `who` stored and did not
    /// answer with, as after a commit that said it failed.
    fn adopt(&mut self, who: Who) -> Outcome {
        for record in self.w.mesh.node(who)?.journal().records() {
            if let Delivery::Full(entry) = record.delivery()
                && self.roots.get(&entry.header().chain()) == Some(&self.w.project)
            {
                let id = entry.header().id();
                self.made.entry(id).or_insert_with(|| entry.clone());
            }
        }
        Ok(())
    }

    /// Checks one step of a voter and puts what it sends on its way. `knew`
    /// is what it knew before of the record, and `held` the version that an
    /// entry it held then carried.
    fn post(
        &mut self,
        by: Who,
        step: Step,
        knew: RecordVersion,
        held: RecordVersion,
        tally: &mut Tally,
    ) -> Outcome {
        for (to, message) in step.send {
            let signs_for = match &message {
                Message::Propose(proposal) => Some(proposal.record),
                Message::Voted { term, .. } => self
                    .w
                    .mesh
                    .node(by)?
                    .waiting()?
                    .iter()
                    .find(|one| one.record == term.record)
                    .map_or(Some(RecordVersion(0)), |one| Some(one.version)),
                _ => None,
            };
            if signs_for.is_some_and(|version| version <= knew) {
                return Err(format!("{by:?} signs for {signs_for:?} and knew {knew:?}").into());
            }
            let everyone = self.servers;
            for who in everyone {
                if self.w.mesh.node(who)?.id() == to {
                    self.mail.push((by, who, message.clone()));
                }
            }
        }
        match step.outcome {
            Some(Learned::Decided { finished, entry }) => {
                self.note(format!("{by:?} has {:?} decided", finished.version()));
                self.is_finished(&finished)?;
                let is_known = held >= finished.version();
                if is_known && entry.is_some() {
                    return Err(format!("{by:?} carries {finished:?} again").into());
                }
                tally.late = tally.late.saturating_add(u64::from(is_known));
                tally.decided = tally.decided.saturating_add(1);
                if let Some(entry) = entry {
                    self.keep(by, Ok(*entry))?;
                }
            }
            Some(Learned::NotNext(Some(finished))) => self.is_finished(&finished)?,
            Some(Learned::Forgotten(mark)) => {
                return Err(format!("{by:?} lost no vote and hears of {mark:?}").into());
            }
            Some(Learned::Refused(refused)) => {
                return Err(format!("an honest proposal is refused: {refused}").into());
            }
            _ => {}
        }
        self.check_decisions(by)
    }

    /// Has `by` do something as a voter, and now and then lose a commit.
    fn vote(
        &mut self,
        by: Who,
        record: &RecordId,
        tally: &mut Tally,
        act: impl FnOnce(&mut myko_proof_slice::TestNode) -> Result<Step, WriteError>,
    ) -> Outcome {
        let newest = self.w.mesh.node(by)?.newest(record)?;
        let knew = newest.map_or(RecordVersion(0), |one| one.version());
        let held = self.carried_at(by, record)?;
        self.arm(by)?;
        let failed = tally.failed;
        let (step, outcome) = match act(self.w.mesh.node_mut(by)?) {
            Ok(step) => (Some(step), Ok(())),
            Err(WriteError::NotAccepted(_) | WriteError::Level(_) | WriteError::NotAVoter) => {
                (None, Ok(()))
            }
            Err(error) => (None, Err(error.into())),
        };
        if self.w.mesh.node(by)?.failure().is_some() {
            self.reopened(by, outcome, tally)?;
            self.adopt(by)?;
            let more = tally.failed.saturating_sub(failed);
            tally.failed_votes = tally.failed_votes.saturating_add(more);
            return self.check_decisions(by);
        }
        self.reopened(by, outcome, tally)?;
        self.w.mesh.audited(by)?;
        step.map_or(Ok(()), |step| self.post(by, step, knew, held, tally))
    }

    /// Has one of the owner's nodes ask for the next version of a record.
    fn decide(&mut self, by: Who, tally: &mut Tally) -> Outcome {
        let project = self.w.project;
        let mut draft = self.draft()?;
        let known: Vec<_> = self.finished.values().cloned().collect();
        if !known.is_empty() && self.dice.chance(60) {
            let motion = self.dice.pick(&known)?.motion;
            (draft.ty, draft.subject) = (motion.ty, motion.subject);
        }
        if let myko_node::LevelReading::At(level) = self.w.mesh.level(by, project, &draft.ty)? {
            draft.ty.major = level;
            // The voters sign for no change that names a package at two majors.
            if let Subject::Edge { from, to } = &mut draft.subject {
                from.ty.major = level;
                to.ty.major = level;
            }
        }
        let motion = Motion::from(&draft);
        let record = motion.record(project);
        let newest = self.w.mesh.node(by)?.newest(&record)?;
        let next = newest
            .map_or(RecordVersion(0), |one| one.version())
            .next()
            .ok_or("no version is left")?;
        self.note(format!("{by:?} asks for {next:?} of {record:?}"));
        let finishes = self.dice.chance(15);
        let id = record.clone();
        self.vote(by, &record, tally, |node| {
            if finishes {
                node.finish(id)
            } else {
                node.decide(project, motion, next)
            }
        })
    }

    /// Hands one voter a message that is on its way.
    fn hear(&mut self, tally: &mut Tally) -> Outcome {
        if self.mail.is_empty() {
            return Ok(());
        }
        let length = self.mail.len();
        let next = if self.dice.chance(70) {
            length
                .saturating_sub(1)
                .saturating_sub(self.dice.below(length.min(4)))
        } else {
            self.dice.below(length)
        };
        let (from, to, message) = if self.dice.chance(10) {
            self.mail.get(next).ok_or("no message")?.clone()
        } else {
            self.mail.swap_remove(next)
        };
        if self.dice.chance(8) {
            return Ok(());
        }
        tally.messages = tally.messages.saturating_add(1);
        let record = message.term().record.clone();
        let sender = self.w.mesh.node(from)?.id();
        let message = Message::decode(&message.encode())?;
        self.note(format!("{to:?} hears {from:?}: {message:?}"));
        self.vote(to, &record, tally, |node| node.answer(sender, message))
    }

    /// Has the voters decide something, with walks and all else in between
    /// left out.
    fn decide_now(&mut self, tally: &mut Tally) -> Outcome {
        self.decide(self.servers[0], tally)?;
        for _ in 0..40 {
            self.hear(tally)?;
        }
        Ok(())
    }

    /// Has another node carry each finished version that no entry does.
    fn carry(&mut self, tally: &mut Tally) -> Outcome {
        let carried: BTreeSet<_> = self
            .whole_somewhere()?
            .iter()
            .filter_map(|id| change_of(self.made.get(id)?))
            .filter_map(|change| {
                let record = Motion::of(&change).record(self.w.project);
                Some((record, change.authority.decision()?.record))
            })
            .collect();
        let project = self.w.project;
        self.stranded.clear();
        for (key, finished) in self.finished.clone() {
            if carried.contains(&key) {
                continue;
            }
            let mut is_carried = false;
            let mut frozen = 0_usize;
            for by in self.servers {
                let made = self.w.mesh.node_mut(by)?.carry(project, &finished);
                if self.keep(by, made)?.is_some() {
                    tally.carried = tally.carried.saturating_add(1);
                    is_carried = true;
                    break;
                }
                let node = self.w.mesh.node(by)?;
                frozen = frozen.saturating_add(usize::from(node.is_frozen(&node.key())?));
            }
            if is_carried {
                continue;
            }
            if frozen < self.servers.len() {
                return Err(format!("nobody carries {key:?}, and {frozen} are frozen").into());
            }
            tally.stranded = tally.stranded.saturating_add(1);
            self.stranded.insert(key);
        }
        Ok(())
    }

    /// One walk, cut after `most` replies.
    fn walk(&mut self, from: Who, to: Who, most: usize, room: usize, tally: &mut Tally) -> Outcome {
        if self.walk_once(from, to, most, room, tally)? && most == WHOLE {
            // It went on behind the chain of what it was given and cannot
            // take. The next one begins at the start, so it brings all.
            tally.broken_off = tally.broken_off.saturating_add(1);
            let is_named = self.is_told_of_a_break(from, to)?;
            let had = full(&self.w, to)?;
            if self.walk_once(from, to, most, room, tally)? {
                return Err(format!("{to:?} is broken off twice by {from:?}").into());
            }
            // What it went past can have come from another source since. Then
            // it lacks nothing.
            if !is_named {
                tally.healed = tally.healed.saturating_add(1);
                if let Some(id) = full(&self.w, to)?.difference(&had).next() {
                    return Err(format!(
                        "{to:?} is broken off by {from:?}, lacks {id} and names no gap"
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    /// Whether `to` names a gap in what it wants. Fails unless its next walk from
    /// `from` begins at the start.
    fn is_told_of_a_break(&self, from: Who, to: Who) -> Outcome<bool> {
        let project = self.w.project;
        let source = self.w.mesh.node(from)?.key();
        let node = self.w.mesh.node(to)?;
        let mut is_named = false;
        for part in node.wants(&project)? {
            is_named |= !node.gaps(&project, part)?.is_empty();
        }
        let mut next = node.walk_within(project, source, HONEST)?;
        let ask = node.ask(&mut next, usize::MAX)?.ok_or("no ask")?;
        let is_at_the_start = matches!(Ask::decode(&ask)?, Ask::Entries { after: None, .. });
        if next.is_resumed() || !is_at_the_start {
            return Err(format!("{to:?} goes on behind what {from:?} broke off at").into());
        }
        Ok(is_named)
    }

    /// Notes what `from` gave `to`.
    fn note_given(&mut self, from: Who, to: Who, reply: &Reply) -> Outcome {
        let (Reply::Entries { entries, .. } | Reply::Named { entries, .. }) = reply else {
            return Ok(());
        };
        let given = self.given.entry((from, to)).or_default();
        for bytes in entries {
            let entry = Unverified::decode(bytes)?;
            given.insert(entry.header().id(), entry.header().chain());
        }
        Ok(())
    }

    /// Fails when `to` ended a walk `Through`, passed over something of `given`
    /// in it or in a walk that this one went on with, and does not say so. An
    /// answer names the chains that it leaves out.
    fn has_all_of(&self, from: Who, to: Who, given: &BTreeMap<EntryId, ChainId>) -> Outcome {
        let project = self.w.project;
        let node = self.w.mesh.node(to)?;
        let left = node.list(project, &Part::All)?.left_out;
        let gaps = node.gaps(&project, &Part::All)?;
        let is_behind = |chain: &ChainId| {
            let mut gaps = gaps.iter();
            gaps.any(|gap| matches!(gap, Gap::Behind(head) if head.chain == *chain))
        };
        for (id, chain) in given {
            // NOTE(ts): a founding of another root is taken once something here
            // waits for it, and asked for then.
            if self.roots.get(chain).is_some_and(|root| *root != project) {
                continue;
            }
            if node.journal().entry(id)?.is_none() && !left.contains(chain) && !is_behind(chain) {
                return Err(format!(
                    "{to:?} is through with {from:?} and passed over {id} of {chain}: {gaps:?}"
                )
                .into());
            }
        }
        Ok(())
    }

    /// The chain of each entry that `who` holds, and whether it is whole there.
    fn kept_at(&self, who: Who) -> Outcome<BTreeMap<EntryId, (ChainId, bool)>> {
        let records = self.w.mesh.node(who)?.journal().records();
        Ok(records
            .map(|record| {
                let is_whole = matches!(record.delivery(), Delivery::Full(_));
                let header = record.header();
                (header.id(), (header.chain(), is_whole))
            })
            .collect())
    }

    /// The chains that the receipts at `who` name.
    fn reported_at(&self, who: Who) -> Outcome<BTreeSet<ChainId>> {
        let mut chains = BTreeSet::new();
        for record in self.w.mesh.node(who)?.journal().records() {
            if let Delivery::Full(entry) = record.delivery()
                && let Some(Content::Receipt(receipt)) = content_of(entry)
            {
                chains.extend(receipt.heads().iter().map(|head| head.chain));
            }
        }
        Ok(chains)
    }

    /// Fails when one more walk brings anything. Nothing happened since the last
    /// one ended `Through`, so that one passed over what this one brings. `reported`
    /// are the chains that a receipt at `to` named when that one began.
    fn is_through(
        &mut self,
        from: Who,
        to: Who,
        reported: &BTreeSet<ChainId>,
        tally: &mut Tally,
    ) -> Outcome {
        let project = self.w.project;
        let node = self.w.mesh.node(to)?;
        let before = self.kept_at(to)?;
        // NOTE(ts): it leaves out what a signer without a right wrote. When the
        // right comes later in the same walk, the chain is a gap, and the next
        // walk asks for it.
        let gaps = node.gaps(&project, &Part::All)?;
        let is_behind = |chain: &ChainId| {
            let mut gaps = gaps.iter();
            gaps.any(|gap| matches!(gap, Gap::Behind(head) if head.chain == *chain))
        };
        // NOTE(ts): nothing names the signer of a chain that it was handed, so it
        // does not list it. When a receipt names the chain in the last pass, the
        // chain is a gap, and the next walk lists it.
        let is_new_here = |chain: &ChainId| {
            let mut gaps = gaps.iter();
            !reported.contains(chain)
                && gaps.any(|gap| matches!(gap, Gap::Withheld { chain: of, .. } if of == chain))
        };
        self.w.mesh.walk(from, to, project)?;
        tally.through = tally.through.saturating_add(1);
        let has = self.kept_at(to)?;
        let new = has.iter().filter(|(id, now)| before.get(id) != Some(now));
        let node = self.w.mesh.node(to)?;
        let mut more = Vec::new();
        for (id, (chain, is_whole)) in new.filter(|(_, (chain, _))| !is_behind(chain)) {
            let stands = node.standing_of(id)?.map(|now| now.verdict);
            let is_unnamed = matches!(stands, Some(Verdict::Pending(Awaiting::Naming(_))));
            if !is_unnamed || !is_new_here(chain) {
                more.push((id, chain, is_whole));
            }
        }
        if more.is_empty() {
            return Ok(());
        }
        Err(format!("{to:?} was through with {from:?}, which had {more:?} more: {gaps:?}").into())
    }

    /// Answers whether it went on where an earlier one was and was broken off.
    fn walk_once(
        &mut self,
        from: Who,
        to: Who,
        most: usize,
        room: usize,
        tally: &mut Tally,
    ) -> Outcome<bool> {
        let project = self.w.project;
        let source = self.w.mesh.node(from)?.key();
        // With none at all a walk may end without all of it, and not with a fault.
        let limits = Limits {
            // Some rooms make a source give more than is read at once.
            reading: if room > 1500 { 100_000 } else { HONEST.reading },
            unproved: if most < WHOLE && self.dice.chance(30) {
                0
            } else {
                HONEST.unproved
            },
            ..HONEST
        };
        let node = self.w.mesh.node(to)?;
        let mut walk: Walk = node.walk_within(project, source, limits)?;
        let is_empty = node.wants(&project)?.next().is_none();
        self.note(format!("{to:?} walks {from:?}, {most} replies of {room}"));
        if walk.end() == Some(End::Through) && !is_empty {
            return Err(format!("{to:?} is through with {from:?} without a reply").into());
        }
        tally.walks = tally.walks.saturating_add(1);
        self.arm(to)?;
        let trip = Trip {
            from,
            to,
            most,
            room,
            lies: false,
        };
        let reported = self.reported_at(to)?;
        let outcome = self.walk_on(&mut walk, &trip, tally);
        if self.reopened(to, outcome, tally)? {
            return Ok(false);
        }
        no_fault(&walk, from, to)?;
        if walk.is_done() {
            let given = self.given.remove(&(from, to)).unwrap_or_default();
            if walk.end() == Some(End::Through) {
                self.has_all_of(from, to, &given)?;
            }
        }
        if walk.end() == Some(End::Through) && walk.is_resumed() && most == WHOLE {
            // It says so of the time when an earlier walk began its pass.
            tally.resumed = tally.resumed.saturating_add(1);
            return self.walk_once(from, to, most, room, tally);
        }
        if walk.end() == Some(End::Through) && !walk.is_resumed() && most == WHOLE {
            self.is_through(from, to, &reported, tally)?;
        }
        if !walk.is_done() {
            tally.cut_walks = tally.cut_walks.saturating_add(1);
        }
        Ok(walk.is_resumed() && walk.end() == Some(End::BrokenOff))
    }

    /// One walk from a source that lies, to its end.
    fn walk_lied_to(&mut self, from: Who, to: Who, tally: &mut Tally) -> Outcome {
        let room = self.dice.pick(&ROOMS)?;
        let (project, source) = (self.w.project, self.w.mesh.node(from)?.key());
        let limits = Limits {
            idle: 20,
            unproved: 5_000,
            reading: 20_000,
        };
        let node = self.w.mesh.node(to)?;
        let mut walk: Walk = node.walk_within(project, source, limits)?;
        self.note(format!("{to:?} walks {from:?}, which lies, by {room}"));
        let trip = Trip {
            from,
            to,
            most: 2000,
            room,
            lies: true,
        };
        self.walk_on(&mut walk, &trip, tally)?;
        tally.lies = tally.lies.saturating_add(1);
        if !walk.is_done() {
            return Err(format!("the walk of {to:?} from the liar {from:?} did not end").into());
        }
        Ok(())
    }

    /// Asks the next thing of a walk or takes the reply to the last ask, of
    /// one of those that are open. Any of them can be between the two.
    fn fly(&mut self, from: Who, to: Who, tally: &mut Tally) -> Outcome {
        if self.flights.len() < 2 || self.flights.len() < 6 && self.dice.chance(30) {
            let source = self.w.mesh.node(from)?.key();
            let flight = Flight {
                from,
                to,
                room: self.dice.pick(&ROOMS)?,
                walk: {
                    let node = self.w.mesh.node(to)?;
                    node.walk_within(self.w.project, source, HONEST)?
                },
                replies: VecDeque::new(),
                next: None,
                serving: None,
            };
            self.flights.push(flight);
        }
        let at = self.dice.below(self.flights.len());
        let mut flight = self.flights.swap_remove(at);
        let Flight { from, to, room, .. } = flight;
        // NOTE(ts): the source goes on whatever the asker took, and what this
        // node may read is as it is then.
        let goes_on = (flight.next.is_some() || flight.serving.is_some())
            && (flight.replies.is_empty() || flight.replies.len() < 4 && self.dice.chance(50));
        if goes_on {
            let (serving, ask) = match (flight.serving.take(), flight.next.take()) {
                (Some(serving), _) => serving,
                (None, Some(next)) => {
                    let begin = || Serving::next(Box::new(next.clone()), room);
                    self.check_slices(from, to, begin)?;
                    (begin(), None)
                }
                (None, None) => return Err("nothing to go on with".into()),
            };
            self.note(format!("{from:?} goes on for {to:?}"));
            self.serve_slice(&mut flight, serving, ask, tally)?;
        } else if let Some(Coming { reply, may, next }) = flight.replies.pop_front() {
            self.note(format!("{to:?} gets a reply of {from:?}"));
            let had = full(&self.w, to)?;
            self.arm(to)?;
            let taken = self.w.mesh.node_mut(to)?;
            let outcome = match taken.take_reply(&mut flight.walk, &reply) {
                Ok(_) => self.w.mesh.audited(to),
                Err(error) => Err(error.into()),
            };
            let is_new = self.reopened(to, outcome, tally)?;
            if !is_new {
                self.vouch(from, to, &Reply::decode(&reply)?)?;
            }
            self.check_given(from, to, &had, &may)?;
            self.check_claims(to)?;
            self.check_removals(to, tally)?;
            self.check_decisions(to)?;
            tally.crossed = tally.crossed.saturating_add(1);
            // A run is left when the two do not find the same next ask.
            let own = match next {
                Some(_) if !is_new => self.w.mesh.node(to)?.ask_on(&mut flight.walk)?,
                _ => None,
            };
            if own.is_some() && own == next {
                tally.went_on = tally.went_on.saturating_add(1);
                if let Some(Coming { reply, may, .. }) = flight.replies.front() {
                    self.check_going_on(&flight, reply, may)?;
                }
            } else {
                flight.replies.clear();
                flight.next = None;
                flight.serving = None;
            }
        } else {
            let Some(ask) = self.w.mesh.node(to)?.ask(&mut flight.walk, room)? else {
                return no_fault(&flight.walk, from, to);
            };
            self.note(format!("{to:?} asks {from:?} for {room}"));
            let begin = || Serving::new(ask.clone(), room);
            self.check_slices(from, to, begin)?;
            self.serve_slice(&mut flight, begin(), Some(Ask::decode(&ask)?), tally)?;
        }
        self.flights.push(flight);
        Ok(())
    }

    /// Checks that a reply made in slices is the one that is made at once, while
    /// nothing changes, and that the same follows on it.
    fn check_slices(&mut self, from: Who, to: Who, begin: impl Fn() -> Serving) -> Outcome {
        let asker = self.w.mesh.node(to)?.key();
        let mut replies = Vec::new();
        for sizes in [&[usize::MAX][..], &[1, 2, 7, 30, 200]] {
            let mut serving = begin();
            loop {
                let work = self.dice.pick(sizes)?;
                let source = self.w.mesh.node_mut(from)?;
                match source.serve_some(&asker, serving, work)? {
                    Slice::More(more) => serving = more,
                    Slice::Done(reply, next) => {
                        replies.push((reply, next.map(|next| next.digest())));
                        break;
                    }
                }
            }
        }
        match replies.as_slice() {
            [once, sliced] if once == sliced => Ok(()),
            _ => {
                let replies: Vec<_> = replies.iter().map(|(of, _)| Reply::decode(of)).collect();
                Err(format!("{from:?} says another thing in slices: {replies:?}").into())
            }
        }
    }

    /// Has the source of a flight work on a reply for one slice. Anything can
    /// happen before the next one. `ask` is what it answers, unless it goes on
    /// by itself.
    fn serve_slice(
        &mut self,
        flight: &mut Flight,
        serving: Serving,
        ask: Option<Ask>,
        tally: &mut Tally,
    ) -> Outcome {
        let Flight { from, to, .. } = *flight;
        let asker = self.w.mesh.node(to)?.key();
        let may = self.may_read(from, to)?;
        let work = self.dice.pick(&[1, 5, 30, 200, usize::MAX, usize::MAX])?;
        let source = self.w.mesh.node_mut(from)?;
        let (reply, next) = match source.serve_some(&asker, serving, work)? {
            Slice::More(serving) => {
                tally.sliced = tally.sliced.saturating_add(1);
                flight.serving = Some((serving, ask));
                return Ok(());
            }
            Slice::Done(reply, next) => (reply, next.map(|next| *next)),
        };
        let is_run = ask.is_none() || Way::set() != Way::Asks;
        match ask {
            Some(ask) => self.check_said(from, to, &ask, &Reply::decode(&reply)?, &may)?,
            None if flight.replies.is_empty() => self.check_going_on(flight, &reply, &may)?,
            None => {}
        }
        let next = next.filter(|_| is_run);
        let digest = next.as_ref().map(Onward::digest);
        flight.next = next;
        flight.replies.push_back(Coming {
            reply,
            may,
            next: digest,
        });
        Ok(())
    }

    /// Checks a reply that the source gave by itself, against what the asker
    /// would have asked.
    fn check_going_on(&self, flight: &Flight, reply: &[u8], may: &[Part]) -> Outcome {
        let ask = flight.walk.asked_entries();
        self.check_reply(flight.from, flight.to, &ask, &Reply::decode(reply)?, may)
            .map_err(|failure| format!("{failure}, going on: {ask:?}").into())
    }

    /// Notes what `to` took of `from`, if that is on the owner's list.
    fn vouch(&mut self, from: Who, to: Who, reply: &Reply) -> Outcome {
        let (Reply::Entries { entries, .. } | Reply::Named { entries, .. }) = reply else {
            return Ok(());
        };
        if self.is_listed(from) {
            for bytes in entries {
                let id = Unverified::decode(bytes)?.header().id();
                self.vouched.insert((to, id));
            }
        }
        Ok(())
    }

    fn walk_on(&mut self, walk: &mut Walk, trip: &Trip, tally: &mut Tally) -> Outcome {
        let Trip {
            from,
            to,
            most,
            room,
            lies,
        } = *trip;
        for _ in 0..most {
            let had = full(&self.w, to)?;
            let waited = self.w.mesh.node(to)?.waiting()?.len();
            // Read first: a walk moves no statement at the source.
            let may = self.may_read(from, to)?;
            let taken = if lies {
                self.lie(walk, from, to, room)?
            } else {
                let mut said = None;
                let read = |ask: &Ask, reply: &mut Reply| {
                    said = Some((ask.clone(), reply.clone()));
                };
                let mesh = &mut self.w.mesh;
                let taken = mesh.step_changed(walk, from, to, room, |_| (), read)?;
                if let Some((ask, reply)) = said {
                    self.check_said(from, to, &ask, &reply, &may)?;
                    self.vouch(from, to, &reply)?;
                    self.note_given(from, to, &reply)?;
                }
                taken.map(|taken| taken.len())
            };
            let Some(taken) = taken else {
                return Ok(());
            };
            tally.replies = tally.replies.saturating_add(1);
            let waits = self.w.mesh.node(to)?.waiting()?.len();
            let ended = u64::try_from(waited.saturating_sub(waits))?;
            tally.overtaken = tally.overtaken.saturating_add(ended);
            if may.is_empty() && taken > 0 {
                return Err(format!("{from:?} answered {to:?}, which may read nothing").into());
            }
            self.check_given(from, to, &had, &may)?;
            self.check_claims(to)?;
            self.check_removals(to, tally)?;
            self.check_decisions(to)?;
        }
        Ok(())
    }

    /// A walk to its end. It fails when that takes more replies than any
    /// history here can need.
    fn walk_whole(&mut self, from: Who, to: Who, tally: &mut Tally) -> Outcome {
        let room = self.dice.pick(&[1, 300, 3000, 3000, 200_000, 200_000])?;
        let (cut, failed) = (tally.cut_walks, tally.failed);
        self.walk(from, to, WHOLE, room, tally)?;
        if tally.failed != failed {
            return self.walk_whole(from, to, tally);
        }
        if tally.cut_walks != cut {
            return Err(format!("the walk of {to:?} from {from:?} did not end").into());
        }
        Ok(())
    }

    fn act(&mut self, tally: &mut Tally) -> Outcome {
        self.w.mesh.advance(10);
        if self.dice.chance(12) {
            let by = self.dice.pick(&self.servers.clone())?;
            self.decide(by, tally)?;
        }
        for _ in 0..self.dice.below(7) {
            self.hear(tally)?;
        }
        let everyone = self.everyone();
        let (one, other) = (self.dice.pick(&everyone)?, self.dice.pick(&everyone)?);
        if self.lender.is_some() && self.dice.chance(20) {
            self.use_browser(tally)?;
        }
        match self.dice.below(100) {
            0..=29 => {
                self.write(one)?;
            }
            30..=41 => self.state()?,
            42..=47 => {
                let by = self.dice.pick(&self.servers.clone())?;
                let project = self.w.project;
                let made = self.w.mesh.node_mut(by)?.sign_receipt(project);
                self.keep(by, made)?;
            }
            48..=50 => self.fork(tally)?,
            51..=55 => {
                let who = self.dice.pick(&self.partial())?;
                self.rescope_failing(who, tally)?;
                tally.rescoped = tally.rescoped.saturating_add(1);
            }
            56..=59 => {
                self.note(format!("{one:?} restarts"));
                self.w.mesh.restart(one)?;
                self.check_claims(one)?;
                tally.restarts = tally.restarts.saturating_add(1);
            }
            60..=61 => {
                let project = self.w.project;
                let package = note().package;
                let server = self.dice.pick(&self.servers.clone())?;
                if let Ok(entry) = self.w.mesh.raise(server, project, &[(&*package, 2)]) {
                    self.keep(server, Ok(entry))?;
                }
                // It may have finished first what another one began.
                self.adopt(server)?;
            }
            62..=65 => self.sweep(tally)?,
            66..=69 => self.hand(tally)?,
            70 => {
                let who = self.dice.pick(&self.partial())?;
                self.stop(who, tally)?;
            }
            71..=73 if self.lender.is_some() => {
                let lender = self.lender.ok_or("no lender")?;
                self.lend(lender, tally)?;
            }
            74 | 75 if self.lender.is_some() && self.browsers.len() < 3 => self.sign_in(tally)?,
            76..=78 => {
                if self.dice.chance(50) {
                    self.walk(self.relay, one, 50, 1500, tally)?;
                } else {
                    let room = self.dice.pick(&ROOMS)?;
                    self.walk(self.relay, one, 5, room, tally)?;
                }
            }
            82..=91 if one != other => {
                for _ in 0..4 {
                    self.fly(one, other, tally)?;
                }
            }
            92 => {
                let to = self.dice.pick(&self.servers.clone())?;
                self.introduce(to)?;
            }
            79..=81 if one != other => self.walk_lied_to(one, other, tally)?,
            _ if one != other => {
                let most = self.dice.pick(&[1, 2, 3, 5, 50])?;
                let room = self.dice.pick(&ROOMS)?;
                self.walk(one, other, most, room, tally)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Has a node sweep, often after a removal it saw. Only a node of the
    /// owner may remove anything, and only what a removed note contained.
    fn sweep(&mut self, tally: &mut Tally) -> Outcome {
        let project = self.w.project;
        let everyone = self.everyone();
        let mut by = self.dice.pick(&everyone)?;
        if self.dice.chance(60) {
            by = self.dice.pick(&self.servers.clone())?;
            let mut draft = self.draft()?;
            draft.ty = note();
            draft.subject = entity(self.dice.pick(&["x", "x/a", "y"])?);
            draft.edit = Edit::Remove(Seen::default());
            if let myko_node::LevelReading::At(level) = self.w.mesh.level(by, project, &note())? {
                draft.ty.major = level;
            }
            let made = self.w.mesh.node_mut(by)?.write_seen(project, draft);
            self.keep(by, made)?;
        }
        let mut contents = BTreeMap::new();
        for id in NOTES {
            contents.insert(id, self.under(by, id)?);
        }
        let live: BTreeSet<_> = NOTES
            .into_iter()
            .filter(|id| self.is_live(by, id).unwrap_or(true))
            .collect();
        let swept = match self.w.mesh.node_mut(by)?.sweep(project) {
            // Its own chain is forked, so nothing it writes stands.
            Err(WriteError::NotAccepted(_)) => return Ok(()),
            swept => swept?,
        };
        if !swept.is_empty() && !self.servers.contains(&by) && by != self.phone {
            return Err(format!("{by:?} swept and is no node of the owner").into());
        }
        for entry in swept {
            tally.swept = tally.swept.saturating_add(1);
            let change = change_of(&entry).ok_or("a sweep writes changes")?;
            let Subject::Entity(id) = &change.subject else {
                return Err("a sweep removed an edge".into());
            };
            let orphan = contents.iter().any(|(above, under)| {
                *above != &**id && !live.contains(above) && under.contains(&**id)
            });
            if !orphan {
                return Err(format!("{by:?} swept {id}, which nothing removed contained").into());
            }
            self.keep(by, Ok(entry))?;
        }
        Ok(())
    }

    fn is_live(&self, at: Who, id: &str) -> Outcome<bool> {
        let node = self.w.mesh.node(at)?;
        Ok(FIELDS.iter().chain(&["in"]).any(|field| {
            !matches!(
                node.shown(self.w.project, &note(), &entity(id), field)
                    .value,
                Shown::Absent | Shown::Unknown
            )
        }))
    }

    /// Has the owner's nodes copy from every node until none has anything
    /// for another.
    fn settle(&mut self, tally: &mut Tally) -> Outcome {
        for _ in 0..8 {
            let before: Vec<_> = self
                .servers
                .iter()
                .map(|who| Ok(full(&self.w, *who)?.len()))
                .collect::<Outcome<_>>()?;
            for to in self.servers {
                for from in self.everyone().into_iter().chain([self.relay]) {
                    if from != to {
                        self.walk_whole(from, to, tally)?;
                    }
                }
            }
            let after: Vec<_> = self
                .servers
                .iter()
                .map(|who| Ok(full(&self.w, *who)?.len()))
                .collect::<Outcome<_>>()?;
            if before == after {
                return Ok(());
            }
        }
        Err("the owner's nodes did not settle".into())
    }

    /// Compares how one entry stands, and what its subject shows.
    fn compare_entry(&self, who: Who, whole: Who, id: &EntryId, tally: &mut Tally) -> Outcome {
        let project = self.w.project;
        let (node, reference) = (self.w.mesh.node(who)?, self.w.mesh.node(whole)?);
        let (one, other) = (node.standing_of(id)?, reference.standing_of(id)?);
        let verdict = |standing: Option<myko_node::Standing>| standing.map(|now| now.verdict);
        if verdict(one.clone()) != verdict(other.clone()) {
            return Err(format!("{who:?} has {id} as {one:?} and not as {other:?}").into());
        }
        let Some(change) = self.made.get(id).and_then(change_of) else {
            return Ok(());
        };
        for field in FIELDS.iter().chain(&["in"]) {
            let one = node
                .shown(project, &change.ty, &change.subject, field)
                .value;
            let other = reference
                .shown(project, &change.ty, &change.subject, field)
                .value;
            if one != other {
                return Err(format!(
                    "{who:?} shows {one:?} and not {other:?} for {:?} {field}",
                    change.subject
                )
                .into());
            }
            tally.compared = tally.compared.saturating_add(1);
        }
        Ok(())
    }

    /// Whether `gap` is an entry that `who` was handed without the one before it,
    /// in a chain that no receipt there names. It holds nothing that has a place
    /// in the chain, so it does not list it, and a source speaks unasked only of
    /// a chain with something of the parts that it is asked for.
    fn is_loose(&self, who: Who, gap: &Gap) -> Outcome<bool> {
        let Gap::Unjudged(id) = gap else {
            return Ok(false);
        };
        let node = self.w.mesh.node(who)?;
        let Some(Verdict::Pending(Awaiting::Predecessor { chain, .. })) =
            node.standing_of(id)?.map(|now| now.verdict)
        else {
            return Ok(false);
        };
        Ok(!self.reported_at(who)?.contains(&chain))
    }

    /// Compares what `who` holds and answers with the plain reading of its
    /// scope over what the owner's node `whole` holds.
    fn compare(&self, who: Who, whole: Who, fresh: bool, tally: &mut Tally) -> Outcome {
        let project = self.w.project;
        let may = self.may_read(whole, who)?;
        let (node, reference) = (self.w.mesh.node(who)?, self.w.mesh.node(whole)?);
        let (mine, theirs) = (full(&self.w, who)?, full(&self.w, whole)?);
        let wants: Vec<Part> = node.wants(&project)?.cloned().collect();
        let ever: BTreeMap<_, _> = NOTES
            .iter()
            .map(|id| (*id, self.ever_under(&theirs, id)))
            .collect();
        let under = |id: &str| ever.get(id).cloned().unwrap_or_default();
        let granted =
            |part: &Part| match part {
                Part::All => may.contains(&Part::All),
                Part::Under(_) => may.contains(&Part::All) || may.contains(&Part::Of(Scope::Root)),
                Part::Of(Scope::Subject { ty, .. }) => may.contains(part)
                    || may.contains(&Part::All)
                    || may.contains(&Part::Of(Scope::Root))
                    || may.iter().any(
                        |one| matches!(one, Part::Of(Scope::Type(other)) if same_type(ty, other)),
                    ),
                _ => may.contains(part) || may.contains(&Part::All),
            };
        let mut expected = BTreeSet::new();
        for part in wants.iter().filter(|part| granted(part)) {
            let gaps = node.gaps(&project, part)?;
            let mut is_loose = !gaps.is_empty();
            for gap in &gaps {
                is_loose &= self.is_loose(who, gap)?;
            }
            tally.loose = tally.loose.saturating_add(u64::from(is_loose));
            if !gaps.is_empty() && !is_loose {
                let unjudged: Vec<_> = gaps
                    .iter()
                    .filter_map(|gap| match gap {
                        Gap::Unjudged(id) => {
                            Some((node.standing_of(id), reference.standing_of(id)))
                        }
                        _ => None,
                    })
                    .collect();
                return Err(
                    format!("{who:?} is not sure of {part:?}: {gaps:?} {unjudged:?}").into(),
                );
            }
            tally.complete = tally.complete.saturating_add(1);
            for id in &theirs {
                if let Some(change) = self.made.get(id).and_then(change_of)
                    && part_has(part, &change, &under)
                {
                    expected.insert(*id);
                }
            }
            let (mut one, mut other) = (
                node.list(project, part)?.value,
                reference.list(project, part)?.value,
            );
            one.sort();
            other.sort();
            if let Part::Under(start) = part {
                let plain = self.under(whole, &start.id)?;
                let is_plain = one.iter().all(
                    |(_, subject)| matches!(subject, Subject::Entity(id) if plain.contains(&**id)),
                );
                if !is_plain {
                    return Err(format!("{who:?} lists {one:?} in {part:?}, of {plain:?}").into());
                }
            }
            if one != other {
                return Err(format!("{who:?} lists {one:?} in {part:?} and not {other:?}").into());
            }
        }
        for part in wants.iter().filter(|part| !granted(part)) {
            if fresh && node.gaps(&project, part)?.is_empty() {
                return Err(format!("{who:?} is sure of {part:?} and may not read it").into());
            }
            tally.incomplete = tally.incomplete.saturating_add(1);
        }
        if let Some(lacks) = expected.difference(&mine).next() {
            return Err(format!("{who:?} lacks {lacks} of what it wants, {wants:?}").into());
        }
        for id in &expected {
            self.compare_entry(who, whole, id, tally)?;
        }
        if fresh {
            for id in mine.difference(&expected) {
                let entry = self.made_as(id)?;
                if let Some(change) = change_of(entry)
                    && &*change.ty.package != myko_entry::CONTROL
                {
                    return Err(format!("{who:?} holds {id}, which it does not want").into());
                }
            }
        }
        for record in node.journal().records() {
            if matches!(record.delivery(), Delivery::Withheld(_)) {
                tally.withheld = tally.withheld.saturating_add(1);
            }
        }
        Ok(())
    }

    fn finish(&mut self, tally: &mut Tally) -> Outcome {
        self.flights.clear();
        self.mail.clear();
        self.carry(tally)?;
        if self.dice.chance(50) {
            let to = self.dice.pick(&self.servers.clone())?;
            self.introduce(to)?;
        }
        self.settle(tally)?;
        // From one view of every record they go on to decide.
        if self.dice.chance(40) {
            self.decide_now(tally)?;
            self.carry(tally)?;
            self.settle(tally)?;
        }
        for (record, version) in self.finished.clone().into_keys() {
            if self.stranded.contains(&(record.clone(), version)) {
                continue;
            }
            for server in self.servers {
                let newest = self.w.mesh.node(server)?.newest(&record)?;
                if newest.is_none_or(|newest| newest.version() < version) {
                    return Err(format!("{server:?} lacks {version:?} of {record:?}").into());
                }
            }
        }
        if !self.knows_newcomer(self.servers[0])? {
            tally.unknown = tally.unknown.saturating_add(1);
        }
        let [a, b, c] = self.servers;
        for other in [b, c] {
            let (one, two) = (full(&self.w, a)?, full(&self.w, other)?);
            // An offer that nobody took up names a chain that nothing names, so
            // it stays with the node that asked for it.
            let offers: BTreeSet<_> = self.offers().into_iter().collect();
            if let Some(id) = one
                .symmetric_difference(&two)
                .find(|id| !offers.contains(*id))
            {
                let what = self.made.get(id).and_then(content_of);
                let stands = [a, other].map(|who| {
                    let node = self.w.mesh.node(who);
                    node.map(|node| node.standing_of(id))
                });
                return Err(
                    format!("{a:?} and {other:?} differ in {id}, {stands:?}: {what:?}").into(),
                );
            }
        }
        for server in self.servers {
            let gaps = self
                .w
                .mesh
                .node(server)?
                .gaps(&self.w.project, &Part::All)?;
            if !gaps.is_empty() {
                return Err(format!("{server:?} is not sure of everything: {gaps:?}").into());
            }
        }
        for who in self.partial().into_iter().chain([self.relay]) {
            let wants = self.w.mesh.node(who)?.wants(&self.w.project)?.count();
            if wants == 0 || self.dice.chance(30) {
                self.rescope(who)?;
                tally.moved = tally.moved.saturating_add(1);
            }
            let first = self.dice.pick(&self.servers.clone())?;
            if self.dice.chance(50) {
                let room = self.dice.pick(&ROOMS)?;
                self.walk(first, who, 2, room, tally)?;
                self.w.mesh.restart(who)?;
            }
            let second = self.dice.pick(&self.servers.clone())?;
            self.walk_whole(second, who, tally)?;
            self.compare(who, a, false, tally)
                .map_err(|failure| format!("after its last walk: {failure}"))?;
            let twin = self.w.mesh.blank_twin(who)?;
            let parts: Vec<_> = self
                .w
                .mesh
                .node(who)?
                .wants(&self.w.project)?
                .cloned()
                .collect();
            let project = self.w.project;
            self.w.mesh.node_mut(twin)?.want(project, parts)?;
            self.twin_walk(first, twin, who, tally)?;
        }
        Ok(())
    }

    /// Has a node in the place of `who`, with nothing, copy the same from
    /// `from`, and compares it alike.
    fn twin_walk(&mut self, from: Who, twin: Who, who: Who, tally: &mut Tally) -> Outcome {
        let project = self.w.project;
        let room = self.dice.pick(&[1500, 200_000])?;
        self.w.mesh.walk_in(from, twin, project, room)?;
        let stand_in = std::mem::replace(self.seat_of(who)?, twin);
        let outcome = self.compare(twin, self.servers[0], true, tally);
        *self.seat_of(twin)? = stand_in;
        outcome.map_err(|failure| format!("a twin of {who:?} from nothing: {failure}").into())
    }

    /// Where the cast has `who`.
    fn seat_of(&mut self, who: Who) -> Outcome<&mut Who> {
        [&mut self.phone, &mut self.relay, &mut self.lent]
            .into_iter()
            .chain(&mut self.guests)
            .chain(&mut self.persons)
            .find(|seat| **seat == who)
            .ok_or_else(|| "not one that copies parts".into())
    }
}

fn names(statement: &Statement, id: NodeId) -> bool {
    match statement {
        Statement::Grant(grant) => grant.holder == Holder::Node(id),
        Statement::ActsFor(acts) => acts.node == id,
        _ => false,
    }
}

/// The entries `who` holds whole under the project.
fn full(w: &World, who: Who) -> Outcome<BTreeSet<EntryId>> {
    let journal = w.mesh.node(who)?.journal();
    let under: BTreeMap<_, Root> = journal
        .records()
        .filter_map(|record| Some((record.header().chain(), record.header().opening()?.1)))
        .collect();
    Ok(journal
        .records()
        .filter(|record| under.get(&record.header().chain()) == Some(&w.project))
        .filter(|record| matches!(record.delivery(), Delivery::Full(_)))
        .map(|record| record.header().id())
        .collect())
}

fn run(number: u64, tally: &mut Tally) -> Outcome {
    let seed = number.wrapping_mul(7919).wrapping_add(31);
    let mut history = History::new(seed)?;
    let size = [6, 12, 20, 35, 60]
        .get(usize::try_from(number % 5).unwrap_or(0))
        .copied()
        .unwrap_or(20);
    let mut outcome = Ok(());
    for _ in 0..size {
        outcome = history.act(tally);
        if outcome.is_err() {
            break;
        }
    }
    let outcome = outcome.and_then(|()| history.finish(tally));
    tally.histories = tally.histories.saturating_add(1);
    tally.went_on = tally.went_on.saturating_add(history.w.mesh.went_on);
    tally.read = tally.read.saturating_add(history.read);
    outcome.map_err(|failure| {
        format!(
            "history {number}, size {size}\n  {}\n{failure}",
            history.trace.join("\n  ")
        )
        .into()
    })
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn every_node_holds_and_answers_what_its_scope_covers() -> Outcome {
    let histories = setting("MYKO_HISTORIES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 0);
    let mut workers = Vec::new();
    for thread in 0..threads {
        workers.push(std::thread::spawn(move || {
            let mut tally = Tally::default();
            let mut failures = Vec::new();
            for number in (0..histories).filter(|number| number % threads == thread) {
                if let Err(failure) = run(first.saturating_add(number), &mut tally) {
                    failures.push(failure.to_string());
                }
            }
            (tally, failures)
        }));
    }
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker stopped")?;
        tally.add(&counted);
        failures.extend(failed);
    }
    println!("{tally:?}, failures {}", failures.len());
    let mut kinds: BTreeMap<String, (usize, &str)> = BTreeMap::new();
    for failure in &failures {
        let last = failure.lines().last().unwrap_or_default();
        let kind = last.chars().filter(|one| !one.is_ascii_hexdigit());
        let first = failure.lines().next().unwrap_or_default();
        let (count, _) = kinds.entry(kind.take(60).collect()).or_insert((0, first));
        *count = count.saturating_add(1);
    }
    for (kind, (count, such_as)) in kinds {
        println!("  {count} of {kind}, such as {such_as}");
    }
    if let Some(shortest) = failures.iter().min_by_key(|failure| failure.len()) {
        println!("{shortest}");
        return Err(format!("{} histories fail", failures.len()).into());
    }
    // The histories reach what they are for.
    for (name, count) in [
        ("cut walks", tally.cut_walks),
        ("walks that end the pass of another", tally.resumed),
        ("restarts", tally.restarts),
        ("changed scopes", tally.rescoped),
        ("forks", tally.forks),
        ("answers that are complete", tally.complete),
        ("answers that are not", tally.incomplete),
        ("values compared", tally.compared),
        ("headers", tally.withheld),
        ("sweeps", tally.swept),
        ("lies", tally.lies),
        ("failed commits", tally.failed),
        ("stops", tally.stopped),
        ("entries handed over", tally.handed),
        ("lendings", tally.lent),
        ("replies that crossed others", tally.crossed),
        ("grants to who stayed unknown", tally.unknown),
        ("sign-ins with a browser", tally.signed_in),
        ("writes in a browser", tally.in_browser),
        ("sign-outs", tally.signed_out),
        ("second entries of a browser", tally.twins),
        ("replies in more than one slice", tally.sliced),
        ("walks that ended through and left nothing", tally.through),
        ("removals named and not held", tally.unheld),
    ] {
        assert!(count > 0 || histories < DEFAULT_HISTORIES, "no {name}");
    }
    let goes_on = tally.went_on > 0;
    assert!(
        goes_on == (Way::set() != Way::Asks) || histories < DEFAULT_HISTORIES,
        "{} replies that nobody asked for",
        tally.went_on
    );
    Ok(())
}

/// In these a walk goes on in the middle, passes over an entry whose earlier one
/// it was not given, and is broken off. That is rare, and the ones below are of
/// 4,000. A walk that ends `Through` there passed over something without a word.
#[test]
fn a_history_in_which_a_walk_passes_over_an_entry_breaks_it_off() -> Outcome {
    for number in [401_001_769, 401_002_404, 401_003_019] {
        let mut tally = Tally::default();
        run(number, &mut tally)?;
        assert!(tally.broken_off > 0 || Way::set() != Way::Both, "{number}");
    }
    Ok(())
}

/// Six of 20,000. In the first two a receipt names an entry on one branch of a
/// browser's chain, and the other branch counts for nothing. In the third a write
/// of a sign-in that had ended places an entity. In the fourth a receipt names a
/// chain in the last pass. In the fifth the founding of a principal comes that
/// nothing here waits for. In the last a node is handed an entry without the one
/// before it, and nobody else speaks of its chain.
#[test]
fn histories_that_the_checker_misread_agree() -> Outcome {
    for number in [
        411_019_824,
        411_006_279,
        411_003_448,
        411_006_654,
        411_015_764,
        411_017_924,
    ] {
        run(number, &mut Tally::default())?;
    }
    Ok(())
}

/// Here a walk goes on where an earlier one was cut, and a removal comes in what
/// is left. A walk that passes over it says so, and names what it lacks.
#[test]
fn a_history_in_which_a_removal_comes_after_a_walk_was_cut_agrees() -> Outcome {
    run(408_001_548, &mut Tally::default())?;
    Ok(())
}
