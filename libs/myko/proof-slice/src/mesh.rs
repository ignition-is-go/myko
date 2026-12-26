use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    error::Error,
    rc::Rc,
    sync::Arc,
};

use myko_entry::{
    Access, Act, ActsBy, ActsFor, Authority, Ballot, CONTROL, ChainHead, ChainId, Change, Content,
    Decision, DecisionId, Delivery, Edit, Entry, FieldEdit, FieldEdits, Finished, Following,
    FoundPrincipal, FoundThing, Grant, Group, Holder, Keypair, Leaf, Lending, LendingAccepted,
    Lifetime, Link, MajorityRefused, Mark, Member, Message, Motion, NodeId, NodeList, Opened,
    Opens, Payload, Place, PrincipalId, Promise, Proof, Proposal, PublicKey, RecordChange,
    RecordId, RecordVersion, Removal, Removed, Roles, Root, RootKind, Round, RuleSet, Salt, Scope,
    Seen, Sequence, SignedReads, Signer as _, Signs, StartId, Statement, Strict, Subject, Term,
    ThingId, TypeName, Unsigned, Vote, WallTime, is_majority,
};
use myko_journal::{Failure, Journal, MemoryJournal, Record, Shelf};
use myko_node::{
    Build, Clock, Disagreement, Draft, Entropy, Env, HeadReading, Identity, LevelReading,
    Migration, Node, Outcome as Learned, Refusal, Removing, Shown, Standing, Step, Verdict,
    WriteError, standing_on,
};

/// What a case returns. A case that reaches a part of the model this build
/// does not have fails with the `Missing` unit as its error.
pub type Outcome<T = ()> = Result<T, Box<dyn Error>>;

use crate::unbuilt::Commit;

pub type TestNode = Node<MemoryJournal, Keypair>;

/// A journal a mesh can open again and read whole.
pub trait Disk: Journal + Sized {
    /// An empty one.
    fn blank() -> Outcome<Self>;

    /// What a node finds that starts on this disk after a power cut now.
    fn again(&self) -> Outcome<Self>;

    /// Every record on it.
    fn everything(&self) -> Outcome<Vec<Record>>;

    /// Makes the next commit fail, or takes that back.
    fn fail_next(&self, failure: Option<Failure>);
}

impl Disk for MemoryJournal {
    fn blank() -> Outcome<Self> {
        Ok(Self::new())
    }

    fn again(&self) -> Outcome<Self> {
        Ok(self.clone())
    }

    fn everything(&self) -> Outcome<Vec<Record>> {
        Ok(self.records().cloned().collect())
    }

    fn fail_next(&self, failure: Option<Failure>) {
        Self::fail_next(self, failure);
    }
}

/// One node of a mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Who(usize);

/// Every role a designated node can hold.
pub const EVERY_ROLE: Roles = Roles {
    signs: Signs::Votes,
    hosts_proof_page: true,
};

/// The mark of what a case signs with a node's key and without the node. Its
/// journal does not count it.
pub const UNSEEN: Mark = Mark {
    start: StartId([0; 16]),
    count: std::num::NonZeroU64::MIN,
};

struct ManualClock(Rc<Cell<u64>>);

impl Clock for ManualClock {
    fn now(&self) -> WallTime {
        WallTime(self.0.get())
    }
}

/// Random bytes that are the same on every run.
struct Seeded {
    seed: [u8; 32],
    drawn: u64,
}

impl Entropy for Seeded {
    fn fill(&mut self, bytes: &mut [u8]) {
        blake3::Hasher::new_keyed(&self.seed)
            .update(&self.drawn.to_be_bytes())
            .finalize_xof()
            .fill(bytes);
        self.drawn = self.drawn.wrapping_add(1);
    }
}

/// A control type, unrelated to any field name, that every node is built to
/// read except one started with [`Mesh::start_reading`].
const LATER_CONTROL: &str = "retention-policy@1";

/// What the programs of the cases state that they read, for the nodes that
/// hand values out as bytes: each package, up to this major.
const STATED: [(&str, u32); 2] = [(NOTES, 9), ("proof-slice-lamps", 9)];

const NOTES: &str = "proof-slice-notes";

struct Seat<J> {
    seed: [u8; 32],
    build: Build,
    node: Node<J, Keypair>,
}

/// Nodes in one process, each with its own journal. Nothing moves between
/// them unless a case delivers it, so a case decides what each node sees.
pub struct Mesh<J = MemoryJournal> {
    clock: Rc<Cell<u64>>,
    /// How many nodes were opened, so each run of each node draws its own
    /// random bytes. Two copies of one machine then write different entries.
    opened: u64,
    seats: Vec<Seat<J>>,
    /// The last entry signed for each chain without its node's own checks.
    /// The node does not hold it, so the next one cannot be placed from the
    /// node's journal.
    forged: RefCell<BTreeMap<ChainId, ChainHead>>,
    /// A case that measures cost, or holds very many entries, sets this.
    /// Every other delivery is followed by [`Mesh::audit`].
    pub unaudited: bool,
}

impl<J> Default for Mesh<J> {
    fn default() -> Self {
        Self {
            clock: Rc::default(),
            opened: 0,
            seats: Vec::new(),
            forged: RefCell::default(),
            unaudited: false,
        }
    }
}

impl Mesh {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl<J: Disk> Mesh<J> {
    fn open(&mut self, seed: [u8; 32], journal: J, build: Build) -> Outcome<Node<J, Keypair>> {
        let mut entropy = Seeded {
            seed,
            drawn: self.opened,
        };
        self.opened = self.opened.saturating_add(1);
        let mut reseed = [0; 32];
        entropy.fill(&mut reseed);
        Ok(Node::open(
            Identity::first(Keypair::from_seed(&seed)),
            journal,
            build,
            Env {
                clock: Box::new(ManualClock(Rc::clone(&self.clock))),
                entropy: Box::new(Seeded {
                    seed: reseed,
                    drawn: 0,
                }),
            },
        )?)
    }

    fn seat(&self, who: Who) -> Outcome<&Seat<J>> {
        Ok(self.seats.get(who.0).ok_or("no such node")?)
    }

    fn seat_mut(&mut self, who: Who) -> Outcome<&mut Seat<J>> {
        Ok(self.seats.get_mut(who.0).ok_or("no such node")?)
    }

    fn add(&mut self, seed: [u8; 32], journal: J, build: Build) -> Outcome<Who> {
        let node = self.open(seed, journal, build.clone())?;
        self.seats.push(Seat { seed, build, node });
        Ok(Who(self.seats.len().saturating_sub(1)))
    }

    /// Starts a node with an empty journal. Its key comes from its name.
    ///
    /// It hands values out as bytes, so no level is above it. It states that
    /// the case reads the majors in [`STATED`], so it may sign those.
    pub fn start(&mut self, name: &str) -> Outcome<Who> {
        let build = STATED.into_iter().fold(
            Build::opaque().controlled_by(LATER_CONTROL),
            |build, (package, newest)| build.reading(package, newest),
        );
        self.start_built(name, build)
    }

    /// As `start`, for a node whose program is `build`.
    pub fn start_built(&mut self, name: &str, build: Build) -> Outcome<Who> {
        self.add(
            *blake3::hash(name.as_bytes()).as_bytes(),
            J::blank()?,
            build,
        )
    }

    /// Starts a node built to read `ty` up to level `reads`, knowing only
    /// the fields in `knows`.
    pub fn start_reading(
        &mut self,
        name: &str,
        ty: &TypeName,
        reads: u32,
        knows: &[&str],
    ) -> Outcome<Who> {
        self.start_built(
            name,
            Build::storing()
                .reading(&ty.package, reads)
                .knowing(ty, knows),
        )
    }

    /// Stops a node and starts it again as `build`, on the same journal.
    pub fn install(&mut self, who: Who, build: Build) -> Outcome {
        self.seat_mut(who)?.build = build;
        self.restart(who)
    }

    pub fn build(&self, who: Who) -> Outcome<Build> {
        Ok(self.seat(who)?.build.clone())
    }

    pub fn node(&self, who: Who) -> Outcome<&Node<J, Keypair>> {
        Ok(&self.seat(who)?.node)
    }

    pub fn node_mut(&mut self, who: Who) -> Outcome<&mut Node<J, Keypair>> {
        Ok(&mut self.seat_mut(who)?.node)
    }

    /// The node's key, for a case that signs without the node's checks.
    pub fn key(&self, who: Who) -> Outcome<Keypair> {
        Ok(Keypair::from_seed(&self.seat(who)?.seed))
    }

    pub fn member(&self, who: Who, roles: Roles) -> Outcome<Member> {
        let node = self.node(who)?;
        Ok(Member {
            node: node.id(),
            key: node.key(),
            roles,
            admission: node.admission(),
        })
    }

    /// Moves every node's clock forward.
    pub fn advance(&self, millis: u64) {
        self.clock.set(self.clock.get().saturating_add(millis));
    }

    /// Sets every node's clock, forward or back.
    pub fn set_now(&self, millis: u64) {
        self.clock.set(millis);
    }

    /// What every node's clock reads.
    pub fn now(&self) -> WallTime {
        WallTime(self.clock.get())
    }

    /// Has `who` read its clock and judge again what the clock decides.
    pub fn expire(&mut self, who: Who) -> Outcome {
        self.node_mut(who)?.expire()?;
        self.audited(who)
    }

    /// Stops a node and starts it again on the same journal.
    pub fn restart(&mut self, who: Who) -> Outcome {
        let journal = self.snapshot(who)?;
        self.start_on(who, journal)
    }

    /// A copy of a node's disk as it is now.
    pub fn snapshot(&self, who: Who) -> Outcome<J> {
        self.node(who)?.journal().again()
    }

    /// Stops a node and starts it on `disk`, as a restore from a backup does.
    /// The clocks go on meanwhile.
    pub fn roll_back(&mut self, who: Who, disk: J) -> Outcome {
        self.advance(1);
        self.start_on(who, disk)
    }

    fn start_on(&mut self, who: Who, disk: J) -> Outcome {
        let Seat { seed, build, .. } = self.seat(who)?;
        let (seed, build) = (*seed, build.clone());
        let node = self.open(seed, disk, build)?;
        self.seat_mut(who)?.node = node;
        self.audited(who)
    }

    /// Starts a second node from a copy of a node's disk, with the same key.
    pub fn clone_machine(&mut self, who: Who) -> Outcome<Who> {
        let Seat { seed, build, .. } = self.seat(who)?;
        let (seed, build) = (*seed, build.clone());
        let disk = self.snapshot(who)?;
        self.add(seed, disk, build)
    }

    /// Founds a principal on `founder`, designating `members`.
    pub fn found_principal(
        &mut self,
        founder: Who,
        members: &[(Who, Roles)],
    ) -> Outcome<(PrincipalId, Entry)> {
        let members = members
            .iter()
            .map(|(who, roles)| self.member(*who, *roles))
            .collect::<Outcome<Vec<_>>>()?;
        Ok(self.node_mut(founder)?.found_principal(FoundPrincipal {
            nodes: NodeList::new(members)?,
        })?)
    }

    pub fn found_thing(
        &mut self,
        founder: Who,
        owner: PrincipalId,
        ty: &TypeName,
    ) -> Outcome<(ThingId, Entry)> {
        Ok(self.node_mut(founder)?.found_thing(owner, ty.clone())?)
    }

    /// A relaxed change that sets one field of one note, in the shape of the
    /// root's level, as a program on `by` that knows every level writes it.
    fn at_level(
        &self,
        by: Who,
        root: Root,
        entity: &str,
        field: &str,
        value: &[u8],
    ) -> Outcome<Draft> {
        let mut draft = relaxed(entity, field, value)?;
        if let LevelReading::At(level) = self.level(by, root, &draft.ty)? {
            draft.ty.major = level;
        }
        Ok(draft)
    }

    /// A relaxed write of one field on `by`, through the node's own checks.
    pub fn write(
        &mut self,
        by: Who,
        root: Root,
        entity: &str,
        field: &str,
        value: &[u8],
    ) -> Outcome<Entry> {
        let draft = self.at_level(by, root, entity, field, value)?;
        Ok(self.node_mut(by)?.write(root, draft)?)
    }

    /// A relaxed write of one field on `by`, answering the node's refusal
    /// instead of failing the case.
    pub fn try_write(
        &mut self,
        by: Who,
        root: Root,
        entity: &str,
        field: &str,
        value: &[u8],
    ) -> Outcome<Result<Entry, WriteError>> {
        let draft = self.at_level(by, root, entity, field, value)?;
        Ok(self.node_mut(by)?.write(root, draft))
    }

    pub fn receipt(&mut self, by: Who, root: Root) -> Outcome<Entry> {
        Ok(self.node_mut(by)?.sign_receipt(root)?)
    }

    /// Hands `to` an entry with its content.
    pub fn deliver(&mut self, to: Who, entry: &Entry) -> Outcome<Verdict> {
        self.deliver_bytes(to, &Delivery::Full(entry.clone()).encode())
    }

    /// Hands `to` an entry's header and withholds its content.
    pub fn deliver_header(&mut self, to: Who, entry: &Entry) -> Outcome<Verdict> {
        self.deliver_bytes(to, &Delivery::Withheld(entry.header().clone()).encode())
    }

    /// Where the standing a node answers, or the shelf its journal stores,
    /// differs from the standing function applied to every record on the
    /// node's disk. A correct node gives none.
    ///
    /// The disk is read whole here, without the node's own loader, and the
    /// node's own audit is added.
    pub fn audit(&mut self, who: Who) -> Outcome<Vec<Disagreement>> {
        let mut found = self.node_mut(who)?.audit()?;
        let now = WallTime(self.clock.get());
        let node = self.node(who)?;
        let records = node.journal().everything()?;
        let reference = standing_on(records.iter().map(Record::durable), node.next_lists()?, now);
        for record in &records {
            let entry = record.header().id();
            let expected = reference.get(&entry);
            let answered = node.standing_of(&entry);
            let shelved = expected.is_some_and(|expected| expected.shelf() == record.shelf);
            if (expected != answered.as_ref() || !shelved)
                && found.iter().all(|one| one.entry != entry)
            {
                found.push(Disagreement {
                    entry,
                    reference: expected.cloned(),
                    node: answered,
                    shelf: Some(record.shelf),
                });
            }
        }
        Ok(found)
    }

    /// Fails the case unless the node agrees with the standing function.
    pub fn audited(&mut self, who: Who) -> Outcome {
        if self.unaudited {
            return Ok(());
        }
        match self.audit(who)?.as_slice() {
            [] => Ok(()),
            found => {
                Err(format!("the node disagrees with the standing function: {found:#?}").into())
            }
        }
    }

    /// Passes on what `from` accepted of `chain`, in order, as a relay does.
    /// A relay that hides the newest entries stops at `through`.
    pub fn relay(
        &mut self,
        from: Who,
        to: Who,
        chain: &ChainId,
        through: Option<Sequence>,
    ) -> Outcome<Vec<Verdict>> {
        let journal = self.snapshot(from)?;
        let mut verdicts = Vec::new();
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at.filter(|number| through.is_none_or(|last| *number <= last)) {
            let records = journal.at(chain, number)?;
            if records.is_empty() {
                break;
            }
            for record in records {
                if record.shelf == Shelf::Accepted {
                    let bytes = record.delivery().encode();
                    verdicts.push(self.node_mut(to)?.receive(&bytes)?);
                }
            }
            at = number.next();
        }
        Ok(verdicts)
    }

    /// The change `draft` as `record` of its subject, for the next decision of
    /// `owner` as `at` knows its sequence.
    pub fn leaf(
        &self,
        at: Who,
        owner: PrincipalId,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
    ) -> Outcome<Leaf> {
        let founding = DecisionId::founding(&owner);
        let motion = Motion::from(draft);
        let subject = motion.record(root);
        let (mut last, mut last_in_root) = (None, None);
        let node = self.node(at)?;
        let mut below = node.newest_decision(owner)?.0;
        while let Some(finished) = node.finished(owner, &below)? {
            for leaf in finished
                .decision
                .leaves()
                .iter()
                .filter(|leaf| leaf.root == root)
            {
                last_in_root.get_or_insert(below);
                if leaf.record().as_ref() == Some(&subject) {
                    last.get_or_insert(below);
                }
            }
            below = finished.decision.below();
        }
        Ok(Leaf {
            root,
            last_in_root: last_in_root.unwrap_or(founding),
            act: Act::Change(Box::new(RecordChange {
                last: last.unwrap_or(founding),
                version: record,
                motion,
            })),
        })
    }

    /// The decision with these changes that would be next for `owner` as `at`
    /// knows its sequence.
    pub fn next_decision(
        &self,
        at: Who,
        owner: PrincipalId,
        leaves: Vec<Leaf>,
    ) -> Outcome<Decision> {
        let (below, list) = self.node(at)?.newest_decision(owner)?;
        Ok(Decision::new(owner, list, below, Salt([6; 32]), leaves)
            .ok_or("each thing is changed once")?)
    }

    /// Votes of `voters` for `decision` in round 1, signed with their keys and
    /// without asking the nodes, as voters of `list`. It is what voters that
    /// break their promises sign. A list that the decision is not made under
    /// gives votes that prove nothing.
    pub fn proof(
        &self,
        proposer: Who,
        decision: &Decision,
        list: DecisionId,
        voters: &[Who],
    ) -> Outcome<Proof> {
        let round = Round {
            number: 1,
            proposer: self.node(proposer)?.id(),
        };
        let ballot = Ballot {
            owner: decision.owner(),
            list,
            round,
            decision: decision.id(),
        };
        let cast = voters
            .iter()
            .map(|who| Ok(ballot.vote(self.node(*who)?.id(), UNSEEN, &self.key(*who)?)))
            .collect::<Outcome<Vec<_>>>()?;
        Ok(Proof::new(round, cast))
    }

    /// Votes of `voters` for `draft` as `record` of its subject, signed with
    /// their keys and without asking the nodes. [`Mesh::commit_strict`] asks
    /// the nodes.
    pub fn decide(
        &self,
        owner: PrincipalId,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
        voters: &[Who],
    ) -> Outcome<Authority> {
        let first = *voters.first().ok_or("nobody votes")?;
        let list = self.node(first)?.newest_decision(owner)?.1;
        self.decide_on(first, list, root, draft, record, voters)
    }

    /// As [`Mesh::decide`] for the owner of `root`, proposed by `first`, with
    /// a decision made as if `list` were in force. `voters` may be empty.
    pub fn decide_on(
        &self,
        first: Who,
        list: DecisionId,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
        voters: &[Who],
    ) -> Outcome<Authority> {
        let owner = self.owner_of(first, root)?;
        let mut is_level = false;
        let mut leaf = self.leaf(first, owner, root, draft, record)?;
        let mut ready = Vec::new();
        if let Act::Change(change) = &mut leaf.act
            && let Some(levels) = change.motion.levels()
        {
            is_level = true;
            let following = Following {
                owner,
                root,
                last: change.last,
            };
            for who in voters {
                let (voter, key) = (self.node(*who)?.id(), self.key(*who)?);
                ready.push(
                    SignedReads::sign(&following, voter, levels.clone(), UNSEEN, &key).sealed(),
                );
            }
            ready.sort_by_key(|stated| stated.voter);
            change.motion.ready.clone_from(&ready);
        }
        let below = self.node(first)?.newest_decision(owner)?.0;
        let decision = Decision::new(owner, list, below, Salt([6; 32]), vec![leaf])
            .ok_or("each thing is changed once")?;
        let proof = self.proof(first, &decision, list, voters)?;
        let (leaf, backing) = decision
            .shown(&proof)
            .pop()
            .ok_or("a decision of one change")?;
        let Act::Change(change) = leaf.act else {
            return Err("a decision of a change".into());
        };
        let strict = Box::new(Strict {
            last_in_root: leaf.last_in_root,
            last: change.last,
            version: change.version,
            backing,
        });
        Ok(if is_level {
            Authority::Level {
                decision: strict,
                ready,
            }
        } else {
            Authority::Strict(strict)
        })
    }

    /// A change signed with `by`'s key that did not pass `by`'s own checks,
    /// claiming to act for `owner` as a designated node. It is what a node
    /// that ignores the rules sends. The node itself does not hold it.
    pub fn forge(&self, by: Who, owner: PrincipalId, root: Root, draft: Draft) -> Outcome<Entry> {
        let content = Content::Change(Box::new(self.change(by, owner, draft)?));
        self.forge_content(by, root, &content)
    }

    /// The name of the newest list of `owner` that an entry at `at` makes. The
    /// founding when it holds none.
    pub fn list_known(&self, at: Who, owner: PrincipalId) -> Outcome<DecisionId> {
        Ok(self
            .node(at)?
            .newest_list_of(&owner)?
            .map_or_else(|| DecisionId::founding(&owner), |(list, _)| list))
    }

    /// The change `by` would write for the root's `owner` as a designated
    /// node.
    pub fn change(&self, by: Who, owner: PrincipalId, draft: Draft) -> Outcome<Change> {
        Ok(Change {
            writer: self.node(by)?.id(),
            made_for: owner,
            by: ActsBy::Designation(self.list_known(by, owner)?),
            group: Group([0; 16]),
            origin: None,
            ty: draft.ty,
            subject: draft.subject,
            edit: draft.edit,
            authority: draft.authority,
            fresh_proof: None,
            time: WallTime(self.clock.get()),
        })
    }

    /// The change a person would write under `grant`, on `by`, a node on that
    /// person's own list. Nothing checks it.
    pub fn change_as(
        &self,
        by: Who,
        person: PrincipalId,
        grant: &Entry,
        draft: Draft,
    ) -> Outcome<Change> {
        let mut change = self.change(by, person, draft)?;
        change.by = ActsBy::Grant {
            grant: grant.header().id(),
            list: self.list_known(by, person)?,
        };
        Ok(change)
    }

    /// As `forge`, claiming designation on the node list at `list`.
    pub fn forge_on_list(
        &self,
        by: Who,
        owner: PrincipalId,
        root: Root,
        draft: Draft,
        list: DecisionId,
    ) -> Outcome<Entry> {
        let mut change = self.change(by, owner, draft)?;
        change.by = ActsBy::Designation(list);
        self.forge_content(by, root, &Content::Change(Box::new(change)))
    }

    /// Any content signed with `by`'s key at `place`, without `by`'s own
    /// checks.
    pub fn forge_at(&self, by: Who, place: Place, content: &Content) -> Outcome<Entry> {
        Ok(Unsigned::new(
            RuleSet::CURRENT,
            self.node(by)?.starts(),
            place,
            content,
            Salt([9; 32]),
        )
        .sign(&self.key(by)?))
    }

    /// Any content signed with `key` at `place` as a run of `by`, without
    /// `by`'s own checks. It is how a case signs with a key `by` held
    /// before it took a new one.
    pub fn forge_with_key(
        &self,
        key: &Keypair,
        by: Who,
        place: Place,
        content: &Content,
    ) -> Outcome<Entry> {
        Ok(Unsigned::new(
            RuleSet::CURRENT,
            self.node(by)?.starts(),
            place,
            content,
            Salt([9; 32]),
        )
        .sign(key))
    }

    /// Any content signed with `by`'s key after the last entry of `by`'s
    /// chain under `root`, without `by`'s own checks. The ones signed here
    /// that `by` does not hold count, so a case signs several in a row and
    /// forks no chain. [`Mesh::forge_at`] forks one on purpose.
    pub fn forge_content(&self, by: Who, root: Root, content: &Content) -> Outcome<Entry> {
        let key = self.key(by)?.public();
        let chain = ChainId::of(&key, &root);
        let own = match self.node(by)?.head(&chain)? {
            HeadReading::Unknown => None,
            HeadReading::Current(head) | HeadReading::Behind { copy: head, .. } => Some(head),
            HeadReading::Forked(_) => return Err("the chain is forked".into()),
        };
        let last = own
            .into_iter()
            .chain(self.forged.borrow().get(&chain).copied())
            .max_by_key(|head| head.number);
        let place = match last {
            None => Place::First {
                key,
                opens: Opens::Under(root),
            },
            Some(head) => Place::Next(Link::after(&head).ok_or("the chain is full")?),
        };
        let entry = self.forge_at(by, place, content)?;
        self.forged.borrow_mut().insert(chain, head_of(&entry)?);
        Ok(entry)
    }

    /// A transient entry from `by` under `root`, as bytes for a receiver.
    pub fn transient(
        &self,
        by: Who,
        owner: PrincipalId,
        root: Root,
        draft: Draft,
        lifetime: Lifetime,
    ) -> Outcome<Vec<u8>> {
        let key = self.key(by)?;
        let node = self.node(by)?;
        let content = Content::Change(Box::new(Change {
            writer: node.id(),
            made_for: owner,
            by: ActsBy::Designation(self.list_known(by, owner)?),
            group: Group([0; 16]),
            origin: None,
            ty: draft.ty,
            subject: draft.subject,
            edit: draft.edit,
            authority: draft.authority,
            fresh_proof: None,
            time: WallTime(self.clock.get()),
        }));
        let place = Place::Transient {
            chain: ChainId::of(&key.public(), &root),
            counter: 1,
            lifetime,
        };
        let entry = Unsigned::new(
            RuleSet::CURRENT,
            node.starts(),
            place,
            &content,
            Salt([8; 32]),
        )
        .sign(&key);
        Ok(Delivery::Full(entry).encode())
    }

    /// A founding of a thing for `owner`, signed with `by`'s key without
    /// `by`'s own checks.
    pub fn forge_founding(&self, by: Who, owner: PrincipalId, ty: &TypeName) -> Outcome<Entry> {
        let key = self.key(by)?;
        let place = Place::First {
            key: key.public(),
            opens: Opens::Founding(RootKind::Thing),
        };
        let content = Content::FoundThing(FoundThing {
            owner,
            ty: ty.clone(),
        });
        Ok(Unsigned::new(
            RuleSet::CURRENT,
            self.node(by)?.starts(),
            place,
            &content,
            Salt([7; 32]),
        )
        .sign(&key))
    }

    /// The shelf `at` keeps `entry` on. `None` when it does not hold it, or
    /// refuses it and holds its place in its chain alone. A refused entry
    /// that lies on the accepted shelf is a fault, and is answered as it is.
    pub fn shelf(&self, at: Who, entry: &Entry) -> Outcome<Option<Shelf>> {
        let (node, id) = (self.node(at)?, entry.header().id());
        let refused = |standing: Standing| matches!(&standing.verdict, Verdict::Refused(reason) if *reason != Refusal::NoAcceptance);
        let lies_on = node.journal().entry(&id)?.map(|record| record.shelf);
        if lies_on != Some(Shelf::Accepted) && node.standing_of(&id).is_some_and(refused) {
            return Ok(None);
        }
        Ok(lies_on)
    }

    /// What `at` shows for one field of a note.
    pub fn shown(&self, at: Who, root: Root, entity: &str, field: &str) -> Outcome<Shown> {
        Ok(self
            .node(at)?
            .shown(root, &note(), &Subject::Entity(entity.into()), field))
    }

    /// A write that names what `by` had seen of each field it sets.
    pub fn write_seen(&mut self, by: Who, root: Root, draft: &Draft) -> Outcome<Entry> {
        Ok(self.node_mut(by)?.write_seen(root, draft.clone())?)
    }

    /// Where `at` says the package of `ty` stands under `root`.
    pub fn level(&self, at: Who, root: Root, ty: &TypeName) -> Outcome<LevelReading> {
        Ok(self.node(at)?.level(&root, &ty.package))
    }

    /// Whether `at` may serve what it holds of `root`.
    pub fn serving(&self, at: Who, root: Root) -> Outcome<bool> {
        Ok(self.node(at)?.serves(&root))
    }

    /// Carries `step` of `from`, and every message that comes of it, between
    /// the nodes in `reachable`, until none is left. Answers what `from`
    /// learned.
    pub fn carry_messages(
        &mut self,
        from: Who,
        step: Step,
        reachable: &[Who],
    ) -> Outcome<Vec<Learned>> {
        let mut learned = step.outcomes;
        let start = self.node(from)?.id();
        let mut wire: VecDeque<_> = step
            .send
            .into_iter()
            .map(|(to, message)| (start, to, message))
            .collect();
        let mut nodes = BTreeMap::from([(start, from)]);
        for who in reachable {
            nodes.insert(self.node(*who)?.id(), *who);
        }
        while let Some((sender, to, message)) = wire.pop_front() {
            let Some(who) = nodes.get(&to).copied() else {
                continue;
            };
            let message = Message::decode(&message.encode())?;
            let step = self.node_mut(who)?.answer(sender, message)?;
            self.audited(who)?;
            wire.extend(
                step.send
                    .into_iter()
                    .map(|(next, message)| (to, next, message)),
            );
            if who == from {
                learned.extend(step.outcomes);
            }
        }
        Ok(learned)
    }

    /// Has `proposer` ask for `draft` as `record`, among the nodes in
    /// `reachable`.
    fn exchange(
        &mut self,
        proposer: Who,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
        reachable: &[Who],
    ) -> Outcome<Vec<Learned>> {
        let step = self
            .node_mut(proposer)?
            .decide(root, Motion::from(draft), record)?;
        self.audited(proposer)?;
        self.carry_messages(proposer, step, reachable)
    }

    /// Hands every entry of `learned` to each of `to`.
    fn hand_out(&mut self, learned: &[Learned], from: Who, to: &[Who]) -> Outcome {
        for outcome in learned {
            let Learned::Decided { entries, .. } = outcome else {
                continue;
            };
            for who in to.iter().filter(|who| **who != from) {
                for entry in entries {
                    self.deliver(*who, entry)?;
                }
            }
        }
        Ok(())
    }

    /// `by` changes the list of `owner` to `nodes`, among the nodes in
    /// `reachable`, and hands them the entries. Answers the entries, none when
    /// it was not decided.
    pub fn change_list(
        &mut self,
        by: Who,
        owner: PrincipalId,
        nodes: &[(Who, Roles)],
        reachable: &[Who],
    ) -> Outcome<Vec<Entry>> {
        let nodes = nodes
            .iter()
            .map(|(who, roles)| self.member(*who, *roles))
            .collect::<Outcome<Vec<_>>>()?;
        let step = self
            .node_mut(by)?
            .change_list(owner, NodeList::new(nodes)?)?;
        self.audited(by)?;
        let learned = self.carry_messages(by, step, reachable)?;
        self.hand_out(&learned, by, reachable)?;
        Ok(entries_of(learned))
    }

    /// `by` has `key` removed under `root`, among the nodes in `reachable`, and
    /// hands them the entries.
    pub fn remove_key(
        &mut self,
        by: Who,
        root: Root,
        key: PublicKey,
        removing: Removing,
        reachable: &[Who],
    ) -> Outcome<Vec<Entry>> {
        let step = self.node_mut(by)?.remove_key(root, key, removing)?;
        self.audited(by)?;
        let learned = self.carry_messages(by, step, reachable)?;
        self.hand_out(&learned, by, reachable)?;
        Ok(entries_of(learned))
    }

    /// `proposer` gathers votes from the nodes it can reach and writes the
    /// strict entry if a majority agreed, and hands it to them. Each voter
    /// keeps its promise durably.
    pub fn commit_strict(
        &mut self,
        proposer: Who,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
        reachable: &[Who],
    ) -> Outcome<Commit> {
        let learned = self.exchange(proposer, root, draft, record, reachable)?;
        self.hand_out(&learned, proposer, reachable)?;
        if let Some((_, entry)) = decided(&learned, root, draft, Some(record)) {
            return Ok(Commit {
                verdict: Verdict::Accepted,
                entry,
            });
        }
        let node = self.node(proposer)?;
        let owner = node.owner_of(&root)?.ok_or("the owner is not held")?;
        let list = node.designated(&owner)?.ok_or("the owner is not held")?;
        Ok(Commit {
            verdict: Verdict::Refused(Refusal::NoMajority(MajorityRefused::Minority {
                signed: 0,
                voters: list.voters(),
            })),
            entry: None,
        })
    }

    /// `voter` votes for `decision`, or answers nothing because of an earlier
    /// vote or because the place is finished. Another voter asks it for a
    /// promise and then shows it a whole proposal. The other promises and the
    /// proposer's vote are signed here without asking their nodes.
    pub fn vote(&mut self, voter: Who, decision: &Decision) -> Outcome<Option<Vote>> {
        let owner = decision.owner();
        let node = self.node(voter)?;
        let (id, list) = (node.id(), node.newest_decision(owner)?.1);
        let nodes = node.list_of(owner)?.ok_or("no owner")?;
        let mut others: Vec<(NodeId, Keypair)> = Vec::new();
        for seat in &self.seats {
            let other = seat.node.id();
            if other != id
                && nodes.voter(&other).is_some()
                && others.iter().all(|(of, _)| *of != other)
            {
                others.push((other, Keypair::from_seed(&seat.seed)));
            }
        }
        let (asks, asks_key) = others.first().ok_or("no other voter")?;
        let mut term = Term {
            owner,
            list,
            round: Round {
                number: 1,
                proposer: *asks,
            },
        };
        let own: Promise = loop {
            let prepare = Message::Prepare {
                term,
                finished: decision.below(),
            };
            let step = self.node_mut(voter)?.answer(*asks, prepare)?;
            let mut next = None;
            for (_, message) in step.send {
                match message {
                    Message::Promised { promise, .. } => next = Some(Ok(promise)),
                    Message::Outranked { own: Some(own), .. } => next = Some(Err(own)),
                    _ => {}
                }
            }
            match next {
                Some(Ok(promise)) => break promise,
                Some(Err(own)) if own.number >= term.round.number => {
                    term.round.number = own.number.checked_add(1).ok_or("the last round")?;
                }
                _ => return Ok(None),
            }
        };
        let mut promises = vec![own];
        for (other, key) in &others {
            if !is_majority(promises.len(), nodes.voters()) || other == asks {
                promises.push(term.promise(*other, decision.below(), None, UNSEEN, key));
            }
        }
        promises.sort_by_key(|promise| promise.voter);
        let proposal = Proposal {
            term,
            decision: decision.clone(),
            promises,
            vote: term.ballot(decision.id()).vote(*asks, UNSEEN, asks_key),
        };
        let step = self
            .node_mut(voter)?
            .answer(*asks, Message::Propose(Box::new(proposal)))?;
        Ok(step
            .send
            .into_iter()
            .find_map(|(_, message)| match message {
                Message::Voted { vote, .. } => Some(vote),
                _ => None,
            }))
    }

    /// `draft` decided as `record`, or as the next version that is free, by
    /// every voter of the root's owner that is a node of this mesh. The entry
    /// is the proposer's, which is `by` when it is a voter, and `by` holds it.
    ///
    /// Fails with a voter's reason when too few vote.
    pub fn write_decided(
        &mut self,
        by: Who,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
    ) -> Outcome<Entry> {
        let node = self.node(by)?;
        let owner = node
            .owner_of(&root)?
            .ok_or("the root's owner is not held")?;
        let list = node.designated(&owner)?.ok_or("the owner is not held")?;
        let motion = Motion::from(draft);
        let mut voters = Vec::new();
        let mut reason = None;
        for (at, seat) in self.seats.iter().enumerate() {
            let is_voter = list
                .member(&seat.node.id())
                .is_some_and(|member| member.roles.votes() && member.key == seat.node.key());
            if is_voter && seat.node.owner_of(&root)?.is_some() {
                voters.push(Who(at));
                reason = seat.node.willing(&root, &motion).err().or(reason);
            }
        }
        let proposer = if voters.contains(&by) {
            by
        } else {
            *voters.first().ok_or("no voter is a node of the mesh")?
        };
        let mut at = record;
        for _ in 0..2 {
            let learned = self.exchange(proposer, root, draft, at, &voters)?;
            if let Some((_, Some(entry))) = decided(&learned, root, draft, None) {
                if proposer != by {
                    self.deliver(by, &entry)?;
                }
                return Ok(entry);
            }
            let newest = learned.iter().find_map(|learned| match learned {
                Learned::NotNext { last, .. } => Some(last.version),
                _ => None,
            });
            let Some(newest) = newest else {
                break;
            };
            at = newest.next().ok_or("the last version")?;
        }
        Err(reason.map_or_else(
            || "the voters did not decide it".into(),
            |refused| WriteError::from(refused).into(),
        ))
    }

    /// One decision that raises each of these packages.
    pub fn raise(&mut self, by: Who, root: Root, raises: &[(&str, u32)]) -> Outcome<Entry> {
        let raises: BTreeMap<Arc<str>, u32> = raises
            .iter()
            .map(|(package, level)| ((*package).into(), *level))
            .collect();
        let (draft, record) = self.node(by)?.draft_levels(root, &raises)?;
        self.write_decided(by, root, &draft, record)
    }

    /// One upgrade that raises every type in `types` to `level` together.
    /// The owner does it by hand, so it waits for no holder.
    pub fn raise_level(
        &mut self,
        by: Who,
        root: Root,
        types: &[TypeName],
        level: u32,
    ) -> Outcome<Entry> {
        let raises: Vec<_> = types.iter().map(|ty| (&*ty.package, level)).collect();
        self.raise(by, root, &raises)
    }

    /// Migrates and raises every package that each designated node said it
    /// can read at a higher major. `None` when there is none.
    ///
    /// It counts designated nodes only, so it is for tests. A product that
    /// did this would hold every other holder that reads less.
    pub fn raise_when_ready(&mut self, by: Who, root: Root) -> Outcome<Option<Entry>> {
        let ready: BTreeMap<_, _> = self
            .node(by)?
            .ready(&root)?
            .into_iter()
            .filter_map(|(package, ready)| Some((package, ready.to?)))
            .collect();
        if ready.is_empty() {
            return Ok(None);
        }
        for (package, to) in &ready {
            self.node_mut(by)?.migrate(root, package, *to)?;
        }
        let raises: Vec<_> = ready
            .iter()
            .map(|(package, to)| (&**package, *to))
            .collect();
        self.raise(by, root, &raises).map(Some)
    }

    /// A statement of a kind every node must read to keep serving: a
    /// decision of a control type.
    pub fn require_statement(&mut self, by: Who, root: Root, kind: &str) -> Outcome<Entry> {
        let mut draft = relaxed(kind, "terms", b"as the owner decided")?;
        draft.ty = TypeName::new(CONTROL, kind, 1);
        self.write_decided(by, root, &draft, RecordVersion(1))
    }

    /// Writes each value of `ty`'s package as `upgrade` makes it, and stops
    /// before the level is published. `by` runs a build with that reader from
    /// then on.
    pub fn migrate_values(
        &mut self,
        by: Who,
        root: Root,
        ty: &TypeName,
        level: u32,
        upgrade: fn(&[u8]) -> Vec<u8>,
    ) -> Outcome<Migration> {
        let from = level.checked_sub(1).ok_or("a level has one before it")?;
        let build = self.build(by)?.upgrading(
            &ty.package,
            from,
            Arc::new(move |_, _, value| Some(upgrade(value))),
        );
        self.install(by, build)?;
        Ok(self.node_mut(by)?.migrate(root, &ty.package, level)?)
    }

    /// Runs again the one migration under `root` that is not published.
    pub fn resume_migration(&mut self, by: Who, root: Root) -> Outcome<Migration> {
        let node = self.node_mut(by)?;
        let (package, to) = node
            .unpublished(root)
            .pop()
            .ok_or("no migration was begun")?;
        Ok(node.migrate(root, &package, to)?)
    }

    /// Makes a migration's values current. What was written since it ran is
    /// migrated first.
    pub fn publish_level(&mut self, by: Who, migration: &Migration) -> Outcome<Entry> {
        let Migration {
            root, package, to, ..
        } = migration;
        self.node_mut(by)?.migrate(*root, package, *to)?;
        self.raise(by, *root, &[(package, *to)])
    }

    /// Hands `to` bytes as they came off the wire.
    pub fn deliver_bytes(&mut self, to: Who, bytes: &[u8]) -> Outcome<Verdict> {
        let verdict = self.node_mut(to)?.receive(bytes)?;
        self.audited(to)?;
        Ok(verdict)
    }
}

/// The verbs of statements: who may write what, said by signed entries.
impl<J: Disk> Mesh<J> {
    fn owner_of(&self, at: Who, root: Root) -> Outcome<PrincipalId> {
        Ok(self
            .node(at)?
            .owner_of(&root)?
            .ok_or("the node does not hold the root's founding")?)
    }

    /// The root an entry sits under, read from `at`'s copy of its chain.
    fn root_of(&self, at: Who, entry: &Entry) -> Outcome<Root> {
        let first = self
            .node(at)?
            .journal()
            .at(&entry.header().chain(), Sequence::FIRST)?;
        Ok(entry
            .header()
            .opening()
            .or_else(|| first.iter().find_map(|record| record.header().opening()))
            .map(|(_, root)| root)
            .ok_or("the node does not hold the start of the entry's chain")?)
    }

    /// `by`, for the root's owner, grants the node `to` the note named by
    /// `scope`, to read and to write under its own key. A scope names one
    /// entity, not the ones under it.
    pub fn grant(&mut self, by: Who, root: Root, to: Who, scope: &str) -> Outcome<Entry> {
        let holder = Holder::Node(self.node(to)?.id());
        let grant = Grant {
            holder,
            access: Access::Write,
            scope: Scope::Subject {
                ty: note(),
                subject: Subject::Entity(scope.into()),
            },
            not_before: None,
            not_after: None,
        };
        Ok(self.node_mut(by)?.state(root, Statement::Grant(grant))?)
    }

    /// `by`, for the root's owner, grants `to` every entity of type `ty`.
    pub fn grant_type(
        &mut self,
        by: Who,
        root: Root,
        to: PrincipalId,
        ty: &TypeName,
    ) -> Outcome<Entry> {
        let grant = Grant {
            holder: Holder::Principal(to),
            access: Access::Write,
            scope: Scope::Type(ty.clone()),
            not_before: None,
            not_after: None,
        };
        Ok(self.node_mut(by)?.state(root, Statement::Grant(grant))?)
    }

    /// A write by a node that is not designated, under a statement, signed
    /// without the writer's own checks.
    pub fn write_under(
        &mut self,
        by: Who,
        evidence: &Entry,
        root: Root,
        draft: &Draft,
    ) -> Outcome<Entry> {
        let time = WallTime(self.clock.get());
        self.write_under_dated(by, evidence, root, draft, time)
    }

    /// As `write_under`, with the entry's time set by the writer.
    pub fn write_under_dated(
        &mut self,
        by: Who,
        evidence: &Entry,
        root: Root,
        draft: &Draft,
        time: WallTime,
    ) -> Outcome<Entry> {
        let owner = self.owner_of(by, root)?;
        let mut change = self.change(by, owner, draft.clone())?;
        change.by = ActsBy::Statement(evidence.header().id());
        change.time = time;
        self.forge_content(by, root, &Content::Change(Box::new(change)))
    }

    /// A statement that `node` acts for the root's owner until `expires`.
    pub fn acts_for(
        &mut self,
        by: Who,
        root: Root,
        node: Who,
        expires: WallTime,
    ) -> Outcome<Entry> {
        let acts = ActsFor {
            node: self.node(node)?.id(),
            principal: self.owner_of(by, root)?,
            not_before: None,
            not_after: Some(expires),
        };
        Ok(self.node_mut(by)?.state(root, Statement::ActsFor(acts))?)
    }

    /// `by` removes `statement`. A write under it stands when it is no
    /// later in its chain than `last_accepted`, and not otherwise. A receipt
    /// decides nothing here.
    pub fn remove(
        &mut self,
        by: Who,
        root: Root,
        statement: &Entry,
        last_accepted: &Entry,
    ) -> Outcome<Entry> {
        let removal = Removal::new(
            Removed::Statement(statement.header().id()),
            vec![head_of(last_accepted)?],
        )
        .ok_or("a removal names each chain once")?;
        Ok(self
            .node_mut(by)?
            .state(root, Statement::Removal(removal))?)
    }

    /// Whether `at` shows `entry`: it holds the content, under `root`, as
    /// accepted.
    pub fn visible(&self, at: Who, root: Root, entry: &Entry) -> Outcome<bool> {
        let held = self.node(at)?.journal().entry(&entry.header().id())?;
        Ok(match held {
            Some(record) => {
                record.shelf == Shelf::Accepted
                    && matches!(record.delivery(), Delivery::Full(_))
                    && self.root_of(at, entry)? == root
            }
            None => false,
        })
    }

    /// The owner's half of lending `by` to `borrower`. The owner is the one
    /// principal that designated `by`. The statement sits under the
    /// borrower, with what it governs.
    pub fn lend(&mut self, by: Who, borrower: PrincipalId) -> Outcome<Entry> {
        let node = self.node(by)?;
        let mut lenders = Vec::new();
        for chain in node.journal().chains()? {
            for record in node.journal().at(&chain, Sequence::FIRST)? {
                if let (Shelf::Accepted, Some(Root::Principal(principal))) =
                    (record.shelf, record.header().founds())
                    && node
                        .designated(&principal)?
                        .is_some_and(|nodes| nodes.member(&node.id()).is_some())
                {
                    lenders.push(principal);
                }
            }
        }
        let [lender] = lenders.as_slice() else {
            return Err("the node is designated by no principal, or by more than one".into());
        };
        let lending = Lending {
            lender: *lender,
            node: node.id(),
            borrower,
            not_before: None,
            not_after: None,
        };
        Ok(self
            .node_mut(by)?
            .state(Root::Principal(borrower), Statement::Lending(lending))?)
    }

    /// The borrower's half: `by`, a designated node of the borrower, accepts
    /// the owner's offer. A node that may not accept refuses to write it, and
    /// the entry is then signed without `by`'s own checks.
    pub fn accept_lending(&mut self, by: Who, offer: &Entry) -> Outcome<Entry> {
        let root = self.root_of(by, offer)?;
        let accepted = Statement::LendingAccepted(LendingAccepted {
            lending: offer.header().id(),
        });
        match self.node_mut(by)?.state(root, accepted.clone()) {
            Ok(entry) => Ok(entry),
            Err(WriteError::NotAccepted(_)) => {
                self.forge_content(by, root, &Content::Statement(Box::new(accepted)))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// An entry `by` signs as made for `made_for`, naming `evidence`, without
    /// `by`'s own checks.
    pub fn act_for(
        &mut self,
        by: Who,
        made_for: PrincipalId,
        evidence: &Entry,
        root: Root,
        draft: &Draft,
    ) -> Outcome<Entry> {
        let mut change = self.change(by, made_for, draft.clone())?;
        change.by = ActsBy::Statement(evidence.header().id());
        self.forge_content(by, root, &Content::Change(Box::new(change)))
    }
}

fn entries_of(learned: Vec<Learned>) -> Vec<Entry> {
    learned
        .into_iter()
        .filter_map(|learned| match learned {
            Learned::Decided { entries, .. } => Some(entries),
            _ => None,
        })
        .flatten()
        .collect()
}

/// The decision in `learned` that makes `draft` the change of its record, and
/// the entry that carries it.
pub fn decided(
    learned: &[Learned],
    root: Root,
    draft: &Draft,
    version: Option<RecordVersion>,
) -> Option<(Finished, Option<Entry>)> {
    let motion = Motion::from(draft);
    let record: RecordId = motion.record(root);
    learned.iter().find_map(|learned| {
        let Learned::Decided { finished, entries } = learned else {
            return None;
        };
        let is_it = finished.decision.leaves().iter().any(|leaf| {
            leaf.record().as_ref() == Some(&record)
                && matches!(&leaf.act, Act::Change(change)
                    if version.is_none_or(|version| change.version == version)
                        && change.motion.edit == motion.edit)
        });
        let entry = entries.iter().find(|entry| {
            matches!(entry.open(), Ok(Opened::Content(Content::Change(change)))
                if Motion::of(&change).record(root) == record)
        });
        is_it.then(|| ((**finished).clone(), entry.cloned()))
    })
}

/// The name of a list that no node of a mesh ever holds.
pub fn unknown_list() -> Outcome<DecisionId> {
    let nobody = format!("principal-blake3:{}", "ee".repeat(32));
    Ok(DecisionId::founding(&PrincipalId::parse(&nobody)?))
}

/// An entry as the head of its chain.
pub fn head_of(entry: &Entry) -> Outcome<ChainHead> {
    Ok(entry
        .header()
        .head()
        .ok_or("a transient entry is not a head")?)
}

/// The type every case writes, in a package no real application defines.
#[must_use]
pub fn note() -> TypeName {
    TypeName::new(NOTES, "Note", 1)
}

/// A relaxed change that sets one field of one note.
pub fn relaxed(entity: &str, field: &str, value: &[u8]) -> Outcome<Draft> {
    draft(entity, field, value, Authority::Relaxed)
}

/// A change that sets one field of one note.
pub fn draft(entity: &str, field: &str, value: &[u8], authority: Authority) -> Outcome<Draft> {
    let edits = FieldEdits::new(vec![FieldEdit {
        field: field.into(),
        value: Some(Payload::new(value)),
        seen: Seen::default(),
    }])
    .ok_or("an edit names at least one field")?;
    Ok(Draft {
        ty: note(),
        subject: Subject::Entity(entity.into()),
        edit: Edit::Fields(edits),
        authority,
    })
}

/// A relaxed change that sets one field of one note, or deletes it when
/// `value` is `None`, naming `seen` as what its writer had seen.
pub fn named(entity: &str, field: &str, value: Option<&[u8]>, seen: &[&Entry]) -> Outcome<Draft> {
    let edits = FieldEdits::new(vec![FieldEdit {
        field: field.into(),
        value: value.map(Payload::new),
        seen: Seen::new(seen.iter().map(|entry| entry.header().id()).collect()),
    }])
    .ok_or("an edit names at least one field")?;
    Ok(Draft {
        ty: note(),
        subject: Subject::Entity(entity.into()),
        edit: Edit::Fields(edits),
        authority: Authority::Relaxed,
    })
}

/// A relaxed removal of one note, naming `seen` as what its writer had seen.
pub fn removal(entity: &str, seen: &[&Entry]) -> Draft {
    Draft {
        ty: note(),
        subject: Subject::Entity(entity.into()),
        edit: Edit::Remove(Seen::new(
            seen.iter().map(|entry| entry.header().id()).collect(),
        )),
        authority: Authority::Relaxed,
    }
}

/// A mesh with one owner and one project, founded by the first node. Every
/// node is designated with every role, and holds both foundings.
pub struct World {
    pub mesh: Mesh,
    pub owner: PrincipalId,
    pub project: Root,
    pub foundings: [Entry; 2],
}

impl World {
    /// A world of the nodes with these names, each with every role. The first
    /// one founds it.
    pub fn of<const N: usize>(names: [&str; N]) -> Outcome<(Self, [Who; N])> {
        Self::with(names.map(|name| (name, EVERY_ROLE)))
    }

    /// A world of the nodes with these names and roles. The first one founds
    /// it.
    pub fn with<const N: usize>(named: [(&str, Roles); N]) -> Outcome<(Self, [Who; N])> {
        let mut mesh = Mesh::new();
        let mut members = [(Who(0), Roles::default()); N];
        for (member, (name, roles)) in members.iter_mut().zip(named) {
            *member = (mesh.start(name)?, roles);
        }
        let nodes = members.map(|(who, _)| who);
        let founder = *nodes.first().ok_or("a world needs a node")?;
        let (owner, owner_founding) = mesh.found_principal(founder, &members)?;
        let (project, project_founding) = mesh.found_thing(founder, owner, &note())?;
        let mut world = Self {
            mesh,
            owner,
            project: Root::Thing(project),
            foundings: [owner_founding, project_founding],
        };
        for who in nodes.into_iter().skip(1) {
            world.join(who)?;
        }
        Ok((world, nodes))
    }

    /// Two nodes, for the two-party cases.
    pub fn pair() -> Outcome<(Self, [Who; 2])> {
        Self::of(["a", "b"])
    }

    /// Three nodes, for the voting cases.
    pub fn trio() -> Outcome<(Self, [Who; 3])> {
        Self::of(["a", "b", "c"])
    }

    /// Hands `who` the owner's and the project's foundings.
    pub fn join(&mut self, who: Who) -> Outcome {
        for founding in &self.foundings {
            let verdict = self.mesh.deliver(who, founding)?;
            if verdict != Verdict::Accepted {
                return Err(format!("a founding was not accepted: {verdict:?}").into());
            }
        }
        Ok(())
    }
}
