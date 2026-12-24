use std::{cell::Cell, collections::BTreeMap, error::Error, rc::Rc, sync::Arc};

use myko_entry::{
    ActsBy, Authority, CONTROL, ChainHead, ChainId, Change, Content, Decision, Delivery, Edit,
    Entry, FieldEdit, FieldEdits, FoundPrincipal, FoundThing, Group, Keypair, Lifetime, Link,
    ListVersion, Member, Millis, NodeList, Opens, Payload, Place, PrincipalId, RecordVersion,
    Roles, Root, RootKind, RuleSet, Salt, Seen, Sequence, Signer as _, Signs, Subject, ThingId,
    TypeName, Unsigned, WallTime, is_majority,
};
use myko_journal::{Journal as _, MemoryJournal, Shelf};
use myko_node::{
    Build, Clock, Draft, Entropy, Env, HeadReading, Identity, LevelReading, Migration, Node, Shown,
    Verdict, WriteError,
};

/// What a case returns. A case that reaches a part of the model this build
/// does not have fails with the `Missing` unit as its error.
pub type Outcome<T = ()> = Result<T, Box<dyn Error>>;

pub type TestNode = Node<MemoryJournal, Keypair>;

/// One node of a mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Who(usize);

/// Every role a designated node can hold.
pub const EVERY_ROLE: Roles = Roles {
    signs: Signs::Votes,
    hosts_proof_page: true,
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

struct Seat {
    seed: [u8; 32],
    build: Build,
    node: TestNode,
}

/// Nodes in one process, each with its own journal. Nothing moves between
/// them unless a case delivers it, so a case decides what each node sees.
#[derive(Default)]
pub struct Mesh {
    clock: Rc<Cell<u64>>,
    /// How many nodes were opened, so each run of each node draws its own
    /// random bytes. Two copies of one machine then write different entries.
    opened: u64,
    seats: Vec<Seat>,
}

impl Mesh {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn open(&mut self, seed: [u8; 32], journal: MemoryJournal, build: Build) -> Outcome<TestNode> {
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

    fn seat(&self, who: Who) -> Outcome<&Seat> {
        Ok(self.seats.get(who.0).ok_or("no such node")?)
    }

    fn seat_mut(&mut self, who: Who) -> Outcome<&mut Seat> {
        Ok(self.seats.get_mut(who.0).ok_or("no such node")?)
    }

    fn add(&mut self, seed: [u8; 32], journal: MemoryJournal, build: Build) -> Outcome<Who> {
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
            MemoryJournal::new(),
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

    pub fn node(&self, who: Who) -> Outcome<&TestNode> {
        Ok(&self.seat(who)?.node)
    }

    pub fn node_mut(&mut self, who: Who) -> Outcome<&mut TestNode> {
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
        })
    }

    /// Moves every node's clock forward.
    pub fn advance(&self, millis: u64) {
        self.clock.set(self.clock.get().saturating_add(millis));
    }

    /// Stops a node and starts it again on the same journal.
    pub fn restart(&mut self, who: Who) -> Outcome {
        let journal = self.snapshot(who)?;
        self.roll_back(who, journal)
    }

    /// A copy of a node's disk as it is now.
    pub fn snapshot(&self, who: Who) -> Outcome<MemoryJournal> {
        Ok(self.node(who)?.journal().clone())
    }

    /// Stops a node and starts it on `disk`, as a restore from a backup does.
    pub fn roll_back(&mut self, who: Who, disk: MemoryJournal) -> Outcome {
        let Seat { seed, build, .. } = self.seat(who)?;
        let (seed, build) = (*seed, build.clone());
        let node = self.open(seed, disk, build)?;
        self.seat_mut(who)?.node = node;
        Ok(())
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
            recovery: Vec::new(),
            undo_window: Millis(0),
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
        let bytes = Delivery::Full(entry.clone()).encode();
        Ok(self.node_mut(to)?.receive(&bytes)?)
    }

    /// Hands `to` an entry's header and withholds its content.
    pub fn deliver_header(&mut self, to: Who, entry: &Entry) -> Outcome<Verdict> {
        let bytes = Delivery::Withheld(entry.header().clone()).encode();
        Ok(self.node_mut(to)?.receive(&bytes)?)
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

    /// The votes of `voters` for `draft` as `record` of its subject.
    pub fn decide(
        &self,
        owner: PrincipalId,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
        voters: &[Who],
    ) -> Outcome<Authority> {
        let ballot = draft.edit.ballot(
            owner,
            root,
            &draft.ty,
            &draft.subject,
            record,
            ListVersion::FIRST,
        );
        let cast = voters
            .iter()
            .map(|who| Ok(ballot.vote(self.node(*who)?.id(), &self.key(*who)?)))
            .collect::<Outcome<Vec<_>>>()?;
        Ok(Authority::Strict(Decision::new(
            record,
            ListVersion::FIRST,
            cast,
        )))
    }

    /// A change signed with `by`'s key that did not pass `by`'s own checks,
    /// claiming to act for `owner` as a designated node. It is what a node
    /// that ignores the rules sends. The node itself does not hold it.
    pub fn forge(&self, by: Who, owner: PrincipalId, root: Root, draft: Draft) -> Outcome<Entry> {
        let content = Content::Change(Box::new(self.change(by, owner, draft)?));
        self.forge_content(by, root, &content)
    }

    /// The change `by` would write for `owner` as a designated node.
    pub fn change(&self, by: Who, owner: PrincipalId, draft: Draft) -> Outcome<Change> {
        Ok(Change {
            writer: self.node(by)?.id(),
            made_for: owner,
            by: ActsBy::Designation(ListVersion::FIRST),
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

    /// As `forge`, claiming designation on the node list at `list`.
    pub fn forge_on_list(
        &self,
        by: Who,
        owner: PrincipalId,
        root: Root,
        draft: Draft,
        list: ListVersion,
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

    /// Any content signed with `by`'s key, placed after the head of `by`'s
    /// chain under `root`, without `by`'s own checks.
    pub fn forge_content(&self, by: Who, root: Root, content: &Content) -> Outcome<Entry> {
        let key = self.key(by)?;
        let node = self.node(by)?;
        let chain = ChainId::of(&key.public(), &root);
        let place = match node.head(&chain)? {
            HeadReading::Unknown => Place::First {
                key: key.public(),
                opens: Opens::Under(root),
            },
            HeadReading::Current(head) | HeadReading::Behind { copy: head, .. } => {
                Place::Next(Link::after(&head).ok_or("the chain is full")?)
            }
            HeadReading::Forked(_) => return Err("the chain is forked".into()),
        };
        Ok(Unsigned::new(
            RuleSet::CURRENT,
            node.starts(),
            place,
            content,
            Salt([9; 32]),
        )
        .sign(&key))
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
            by: ActsBy::Designation(ListVersion::FIRST),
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

    /// The shelf `at` keeps `entry` on. `None` when it does not hold it.
    pub fn shelf(&self, at: Who, entry: &Entry) -> Outcome<Option<Shelf>> {
        Ok(self
            .node(at)?
            .journal()
            .entry(&entry.header().id())?
            .map(|record| record.shelf))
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

    /// `draft` written by `by` as `record`, with the vote of every voter of
    /// the root's owner that is a node of this mesh and does not refuse.
    ///
    /// Fails with a voter's reason when too few vote.
    // NOTE(ts): strict commit (unit 5) gathers votes between nodes. Until
    // then the mesh asks each voter, and the voter's own checks answer.
    pub fn write_decided(
        &mut self,
        by: Who,
        root: Root,
        mut draft: Draft,
        record: RecordVersion,
    ) -> Outcome<Entry> {
        let node = self.node(by)?;
        let owner = node
            .owner_of(&root)?
            .ok_or("the root's owner is not held")?;
        let list = node.designated(&owner)?.ok_or("the owner is not held")?;
        let mut votes = Vec::new();
        let mut reason = None;
        for seat in &self.seats {
            if list
                .member(&seat.node.id())
                .is_some_and(|member| member.roles.votes() && member.key == seat.node.key())
            {
                match seat.node.vote(root, &draft, record) {
                    Ok(vote) => votes.push(vote),
                    Err(refused) => reason = Some(refused),
                }
            }
        }
        if let Some(refused) = reason
            && !is_majority(votes.len(), list.voters())
        {
            return Err(refused.into());
        }
        draft.authority = Authority::Strict(Decision::new(record, ListVersion::FIRST, votes));
        Ok(self.node_mut(by)?.write(root, draft)?)
    }

    /// One decision that raises each of these packages.
    pub fn raise(&mut self, by: Who, root: Root, raises: &[(&str, u32)]) -> Outcome<Entry> {
        let raises: BTreeMap<Arc<str>, u32> = raises
            .iter()
            .map(|(package, level)| ((*package).into(), *level))
            .collect();
        let (draft, record) = self.node(by)?.draft_levels(root, &raises)?;
        self.write_decided(by, root, draft, record)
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
        self.write_decided(by, root, draft, RecordVersion(1))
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
        Ok(self.node_mut(to)?.receive(bytes)?)
    }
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
