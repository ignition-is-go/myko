// Assertions report what was held and sent; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn, clippy::indexing_slicing)]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use myko_federation::{
    entry::{EntityRef, Entry},
    *,
};
use serde::Serialize;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// Types declared the way an application declares them.
mod declared {
    use myko_items::{myko_edge, myko_item, myko_service};

    #[myko_service(Album, Photo, Chunk)]
    pub struct Library;

    #[myko_item(service = Library, scope_root)]
    pub struct Album {
        title: String,
    }

    #[myko_item(service = Library, scope_root)]
    pub struct Photo {
        caption: String,
    }

    #[myko_item(service = Library, scope_root)]
    pub struct Chunk {
        bytes: Vec<u8>,
    }

    #[myko_edge(Album => Photo, member)]
    pub struct InAlbum;

    #[myko_edge(Album => Photo, member)]
    pub struct Featured;

    #[myko_edge(Photo => Chunk, contains)]
    pub struct Piece {
        pub index: u32,
    }

    #[myko_edge(Album => Photo, refers)]
    pub struct Cover;
}

use declared::{Album, Chunk, Cover, Featured, InAlbum, Photo, Piece};

/// An edge type no crate in this build declares.
const LIKES: TypeName = TypeName::new("elsewhere::Likes");

#[derive(Debug, Default)]
struct MemoryJournal {
    node_id: Option<NodeId>,
    events: Mutex<Vec<EventEnvelope>>,
}

impl MemoryJournal {
    fn new(node_id: NodeId) -> Arc<Self> {
        Arc::new(Self {
            node_id: Some(node_id),
            events: Mutex::new(Vec::new()),
        })
    }

    /// Encodes and decodes every event the way a durable journal stores it.
    fn reopened(&self) -> Result<Arc<Self>, Box<dyn Error>> {
        let events = self
            .replay()?
            .iter()
            .map(|event| serde_json::from_str(&bytes::compact(|| serde_json::to_string(event))?))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Arc::new(Self {
            node_id: self.node_id,
            events: Mutex::new(events),
        }))
    }
}

impl EventJournal for MemoryJournal {
    fn node_id(&self) -> Result<NodeId, NodeError> {
        self.node_id
            .ok_or_else(|| NodeError::Backend("journal has no node".to_owned()))
    }

    fn storage_incarnation(&self) -> Result<StorageIncarnationId, NodeError> {
        Ok(StorageIncarnationId::from_uuid(Uuid::from_u128(9)))
    }

    fn replay(&self) -> Result<Vec<EventEnvelope>, NodeError> {
        self.events
            .lock()
            .map(|events| events.clone())
            .map_err(|_| NodeError::Backend("test journal lock poisoned".to_owned()))
    }

    fn append(&self, event: &EventEnvelope) -> Result<(), NodeError> {
        self.events
            .lock()
            .map_err(|_| NodeError::Backend("test journal lock poisoned".to_owned()))?
            .push(event.clone());
        Ok(())
    }
}

const fn node(number: u128) -> NodeId {
    NodeId::from_uuid(Uuid::from_u128(number))
}

fn entity<T: MykoItem>(id: &str) -> EntityRef {
    EntityRef::new(T::TYPE_NAME, id)
}

fn is<T: MykoItem>(id: &str) -> Subject {
    Subject::Entity(entity::<T>(id))
}

fn edge<E: MykoEdge>(from: &str, to: &str) -> Subject {
    Subject::Edge(EdgeRef::of::<E>(
        &from.to_owned().into(),
        &to.to_owned().into(),
    ))
}

const fn likes(from: EntityRef, to: EntityRef) -> Subject {
    Subject::Edge(EdgeRef {
        ty: LIKES,
        from,
        to,
    })
}

fn set(subject: Subject, value: &impl Serialize) -> Result<EntryDraft, serde_json::Error> {
    Ok(EntryDraft {
        subject,
        change: Change::Set {
            payload: Payload::new(serde_json::to_vec(value)?),
        },
    })
}

fn connect(subject: Subject) -> EntryDraft {
    EntryDraft {
        subject,
        change: Change::Set {
            payload: Payload::empty(),
        },
    }
}

const fn remove(subject: Subject) -> EntryDraft {
    EntryDraft {
        subject,
        change: Change::Removed,
    }
}

/// Commits one command's group of entries and returns its event.
fn commit(backend: &InMemoryBackend, entries: Vec<EntryDraft>) -> Result<EventEnvelope, NodeError> {
    let principal = PrincipalId::new("test:walk");
    let request = CommandRequest {
        id: CommandId::from_uuid(Uuid::new_v4()),
        service_id: ServiceId::new("walk"),
        scope_id: ScopeId::new("walk/fixture:1"),
        principal_id: principal.clone(),
        authority: AuthorityPresentation::direct_node(principal),
        resource_claims: Vec::new(),
        application_capabilities: Vec::new(),
        arguments_digest: None,
        command_type: "walk.fixture".to_owned(),
        payload: Vec::new(),
    };
    backend.admit(request.clone())?;
    backend.commit(
        request.id,
        ChangeBatch {
            id: BatchId::new(),
            command_id: request.id,
            service_id: request.service_id,
            scope_id: request.scope_id,
            causal_parents: Vec::new(),
            changes: Vec::new(),
            entries,
        },
        Vec::new(),
    )?;
    backend
        .events_after(None)?
        .pop()
        .ok_or_else(|| NodeError::Backend("the commit recorded no event".to_owned()))
}

/// The id of every entry a backend holds, by subject.
fn held(backend: &InMemoryBackend) -> Result<BTreeMap<Subject, BTreeSet<EntryId>>, NodeError> {
    backend.read_entities(|store| {
        store
            .subjects()
            .map(|subject| {
                let ids = store.history(subject).iter().map(|header| header.id);
                (subject.clone(), ids.collect())
            })
            .collect()
    })
}

fn subjects(backend: &InMemoryBackend) -> Result<BTreeSet<Subject>, NodeError> {
    Ok(held(backend)?.into_keys().collect())
}

fn versions(backend: &InMemoryBackend, subject: &Subject) -> Result<usize, NodeError> {
    backend.read_entities(|store| store.history(subject).len())
}

fn stands(backend: &InMemoryBackend, subject: &Subject) -> Result<bool, NodeError> {
    backend.read_entities(|store| {
        store
            .current(subject)
            .is_some_and(|entry| matches!(entry.change, Change::Set { .. }))
    })
}

/// A node that follows walks on other nodes, with a cursor per source walk.
struct Follower {
    backend: InMemoryBackend,
    cursor: Option<LogPosition>,
}

impl Follower {
    fn new(number: u128) -> Self {
        Self {
            backend: InMemoryBackend::new(node(number)),
            cursor: None,
        }
    }

    /// Asks `source` for what the walk has since this follower's cursor,
    /// holds it, and returns what was sent.
    fn pull(&mut self, source: &InMemoryBackend, walk: &Walk) -> Result<Vec<Entry>, NodeError> {
        let batch = source.export_walk(walk, self.cursor)?;
        self.backend.ingest_walk_batch(batch.clone())?;
        self.cursor = batch.through;
        Ok(batch.groups.into_iter().flatten().collect())
    }
}

fn sent_subjects(sent: &[Entry]) -> BTreeSet<Subject> {
    sent.iter().map(|entry| entry.subject.clone()).collect()
}

fn album_walk(id: &str) -> Walk {
    Walk::from::<Album>(&id.to_owned().into())
}

/// A laptop holding two albums that share photo p, a photo q written three
/// times and placed only in album a, a cover pointer from album b to r, and
/// an edge of an undeclared type from album b to u. Returns the commit that
/// created both albums, p, its chunk and their edges as one group.
fn library() -> Result<(InMemoryBackend, EventEnvelope), Box<dyn Error>> {
    let laptop = InMemoryBackend::new(node(1));
    let created = commit(
        &laptop,
        vec![
            set(is::<Album>("a"), &"Holiday")?,
            set(is::<Album>("b"), &"Best of")?,
            set(is::<Photo>("p"), &"beach")?,
            set(is::<Chunk>("c"), &vec![7_u8; 64])?,
            connect(edge::<InAlbum>("a", "p")),
            connect(edge::<InAlbum>("b", "p")),
            set(edge::<Piece>("p", "c"), &Piece { index: 0 })?,
        ],
    )?;
    for caption in ["dawn", "noon", "dusk"] {
        commit(&laptop, vec![set(is::<Photo>("q"), &caption)?])?;
    }
    commit(&laptop, vec![connect(edge::<InAlbum>("a", "q"))])?;
    commit(
        &laptop,
        vec![
            set(is::<Photo>("r"), &"cover shot")?,
            connect(edge::<Cover>("b", "r")),
            set(is::<Photo>("u"), &"liked")?,
            connect(likes(entity::<Album>("b"), entity::<Photo>("u"))),
        ],
    )?;
    Ok((laptop, created))
}

/// What a walk along copying edges from album b reaches in [`library`].
fn in_best() -> BTreeSet<Subject> {
    BTreeSet::from([
        is::<Album>("b"),
        edge::<InAlbum>("b", "p"),
        is::<Photo>("p"),
        edge::<Piece>("p", "c"),
        is::<Chunk>("c"),
    ])
}

fn value(entry: &Entry) -> Option<Payload> {
    match &entry.change {
        Change::Set { payload } => Some(payload.clone()),
        Change::Removed => None,
    }
}

#[test]
fn walk_copies_what_edges_reach_and_nothing_else() -> TestResult {
    let (laptop, created) = library()?;

    // A photo in two albums reaches a watcher of one, without the other
    // album, the other album's edge, or anything a pointer or an undeclared
    // edge type leads to.
    let best = album_walk("b");
    let mut phone = Follower::new(2);
    let first = laptop.export_walk(&best, None)?;
    assert_eq!(first.through, laptop.latest_position()?);
    phone.pull(&laptop, &best)?;
    assert_eq!(subjects(&phone.backend)?, in_best());

    // The command's group arrives as the part the walk reaches, together.
    assert_eq!(first.groups.len(), 1, "{first:#?}");
    assert!(
        first.groups[0]
            .iter()
            .all(|entry| entry.group == created.origin)
    );
    assert_eq!(sent_subjects(&first.groups[0]), in_best());
    assert_eq!(
        laptop.read_entities(|store| {
            store
                .subjects()
                .filter_map(|subject| store.current(subject))
                .filter(|entry| entry.group == created.origin)
                .count()
        })?,
        7,
        "the source holds two more entries of that group, which stayed behind"
    );

    // The value travels as the buffer the source holds.
    let sent_chunk = first.groups[0]
        .iter()
        .find(|entry| entry.subject == is::<Chunk>("c"))
        .and_then(value)
        .ok_or("the chunk was not sent")?;
    let held_chunk =
        value(&laptop.held_entries(&is::<Chunk>("c"))?[0].entry).ok_or("the chunk has no value")?;
    assert!(sent_chunk.shares_buffer_with(&held_chunk));

    // With a cursor, only what is new is sent.
    commit(&laptop, vec![set(is::<Photo>("p"), &"beach at dawn")?])?;
    commit(&laptop, vec![set(is::<Photo>("q"), &"midnight")?])?;
    let sent = phone.pull(&laptop, &best)?;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0].subject, is::<Photo>("p"));
    assert_eq!(sent[0].height, 2);

    // An edge added after the cursor pulls in the older history of what it
    // reaches: all four versions of q were written before the cursor.
    commit(&laptop, vec![connect(edge::<InAlbum>("b", "q"))])?;
    let sent = phone.pull(&laptop, &best)?;
    assert_eq!(
        sent_subjects(&sent),
        BTreeSet::from([edge::<InAlbum>("b", "q"), is::<Photo>("q")])
    );
    assert_eq!(versions(&phone.backend, &is::<Photo>("q"))?, 4);
    assert_eq!(
        held(&phone.backend)?.get(&is::<Photo>("q")),
        held(&laptop)?.get(&is::<Photo>("q"))
    );

    // A second way to reach a member the watcher already has sends the new
    // edge and none of the member's history again.
    commit(&laptop, vec![connect(edge::<Featured>("b", "p"))])?;
    let sent = phone.pull(&laptop, &best)?;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0].subject, edge::<Featured>("b", "p"));

    // A pointer copies nothing unless the walk names it, and an edge type
    // this build does not declare is followed only when named.
    let mut tablet = Follower::new(3);
    tablet.pull(&laptop, &album_walk("b").only::<Cover>())?;
    assert_eq!(
        subjects(&tablet.backend)?,
        BTreeSet::from([is::<Album>("b"), edge::<Cover>("b", "r"), is::<Photo>("r")])
    );
    let liked = Walk {
        start: entity::<Album>("b"),
        follow: Follow::Only(BTreeSet::from([LIKES])),
    };
    let mut watch = Follower::new(4);
    watch.pull(&laptop, &liked)?;
    assert_eq!(
        subjects(&watch.backend)?,
        BTreeSet::from([
            is::<Album>("b"),
            likes(entity::<Album>("b"), entity::<Photo>("u")),
            is::<Photo>("u")
        ])
    );
    Ok(())
}

#[test]
fn removing_an_edge_sends_the_removal_and_nothing_more_of_what_it_led_to() -> TestResult {
    let (laptop, _) = library()?;
    let best = album_walk("b");
    let mut phone = Follower::new(2);
    commit(&laptop, vec![connect(edge::<InAlbum>("b", "q"))])?;
    phone.pull(&laptop, &best)?;
    assert_eq!(versions(&phone.backend, &is::<Photo>("q"))?, 3);

    commit(&laptop, vec![remove(edge::<InAlbum>("b", "q"))])?;
    let sent = phone.pull(&laptop, &best)?;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0].subject, edge::<InAlbum>("b", "q"));
    assert_eq!(sent[0].change, Change::Removed);
    assert!(!stands(&phone.backend, &edge::<InAlbum>("b", "q"))?);
    assert!(
        stands(&phone.backend, &is::<Photo>("q"))?,
        "the watcher keeps what the edge led to"
    );

    commit(&laptop, vec![set(is::<Photo>("q"), &"after leaving")?])?;
    assert!(phone.pull(&laptop, &best)?.is_empty());
    assert_eq!(versions(&phone.backend, &is::<Photo>("q"))?, 3);

    // A command that removes an edge and what it led to sends only the
    // edge's removal: by then the walk no longer reaches the photo.
    commit(
        &laptop,
        vec![remove(edge::<InAlbum>("b", "p")), remove(is::<Photo>("p"))],
    )?;
    let sent = phone.pull(&laptop, &best)?;
    assert_eq!(
        sent_subjects(&sent),
        BTreeSet::from([edge::<InAlbum>("b", "p")])
    );
    assert!(!stands(&laptop, &is::<Photo>("p"))?);
    assert!(stands(&phone.backend, &is::<Photo>("p"))?);

    // Reached again, a member is brought up to date from the start.
    commit(&laptop, vec![connect(edge::<InAlbum>("b", "q"))])?;
    phone.pull(&laptop, &best)?;
    assert_eq!(
        held(&phone.backend)?.get(&is::<Photo>("q")),
        held(&laptop)?.get(&is::<Photo>("q"))
    );
    assert_eq!(versions(&phone.backend, &is::<Photo>("q"))?, 4);
    Ok(())
}

#[test]
fn a_group_held_in_two_pieces_is_sent_on_as_one_group() -> TestResult {
    let (laptop, created) = library()?;
    let (best, holiday) = (album_walk("b"), album_walk("a"));
    let phone = InMemoryBackend::new(node(2));
    phone.ingest_walk_batch(laptop.export_walk(&best, None)?)?;
    phone.ingest_walk_batch(laptop.export_walk(&holiday, None)?)?;
    let journaled_at = |subject: &Subject| -> Result<_, NodeError> {
        Ok(phone
            .held_entries(subject)?
            .first()
            .map(|held| held.position.get()))
    };
    assert!(
        journaled_at(&is::<Photo>("p"))? < journaled_at(&is::<Album>("a"))?,
        "the phone journaled the album after the photo of the same group"
    );

    let relayed = phone.export_walk(&holiday, None)?;
    let of_first_command = relayed
        .groups
        .iter()
        .filter(|group| group.iter().any(|entry| entry.group == created.origin))
        .collect::<Vec<_>>();
    assert_eq!(of_first_command.len(), 1, "{relayed:#?}");
    assert_eq!(
        sent_subjects(of_first_command[0]),
        BTreeSet::from([
            is::<Album>("a"),
            edge::<InAlbum>("a", "p"),
            is::<Photo>("p"),
            edge::<Piece>("p", "c"),
            is::<Chunk>("c"),
        ])
    );

    let mut desk = Follower::new(5);
    desk.pull(&phone, &holiday)?;
    assert_eq!(
        held(&desk.backend)?.get(&is::<Photo>("q")),
        held(&laptop)?.get(&is::<Photo>("q")),
        "a relay passes on every version it holds"
    );
    Ok(())
}

#[test]
fn a_cursor_past_the_journal_and_a_group_of_mixed_commits_are_refused() -> TestResult {
    let (laptop, _) = library()?;
    let best = album_walk("b");
    assert!(matches!(
        laptop.export_walk(&best, Some(LogPosition::new(1_000_000))),
        Err(NodeError::HistoryCutUnavailable { .. })
    ));

    commit(&laptop, vec![set(is::<Photo>("p"), &"beach at dawn")?])?;
    let mut mixed = laptop.export_walk(&best, None)?;
    assert_eq!(mixed.groups.len(), 2);
    mixed.groups = vec![mixed.groups.into_iter().flatten().collect()];
    let receiver = InMemoryBackend::new(node(6));
    assert!(matches!(
        receiver.ingest_walk_batch(mixed),
        Err(NodeError::InvalidReplicationBatch(_))
    ));
    assert!(subjects(&receiver)?.is_empty());
    Ok(())
}

/// A small deterministic generator, so a failing seed can be replayed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^= mixed >> 31;
        let sides = u64::try_from(sides).unwrap_or(1);
        usize::try_from(mixed.checked_rem(sides).unwrap_or(0)).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.roll(100) < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.roll(items.len())]
    }
}

const ENTITIES: usize = 5;

fn generated_entity(dice: &mut Dice) -> EntityRef {
    entity::<Photo>(&format!("e{}", dice.roll(ENTITIES)))
}

/// A group of one to three changes to random entities and edges. Edges of
/// every kind run between any two entities, so walks meet cycles, diamonds,
/// pointers and undeclared types. Half the changes return to a subject some
/// writer already changed, so subjects gather histories from both writers.
fn generated_group(dice: &mut Dice, touched: &mut Vec<Subject>) -> Vec<EntryDraft> {
    let edge_types = [
        InAlbum::TYPE,
        InAlbum::TYPE,
        Piece::TYPE,
        Piece::TYPE,
        Cover::TYPE,
        LIKES,
    ];
    (0..=dice.roll(3))
        .map(|_| {
            let subject = if !touched.is_empty() && dice.chance(50) {
                dice.pick(touched).clone()
            } else if dice.chance(35) {
                Subject::Entity(generated_entity(dice))
            } else {
                Subject::Edge(EdgeRef {
                    ty: dice.pick(&edge_types).clone(),
                    from: generated_entity(dice),
                    to: generated_entity(dice),
                })
            };
            touched.push(subject.clone());
            if dice.chance(30) {
                remove(subject)
            } else {
                EntryDraft {
                    subject,
                    change: Change::Set {
                        payload: Payload::new(vec![u8::try_from(dice.roll(250)).unwrap_or(0)]),
                    },
                }
            }
        })
        .collect()
}

/// Every entry a backend holds, read from its journal.
fn all_entries(backend: &InMemoryBackend) -> Result<Vec<Entry>, NodeError> {
    let mut entries = Vec::new();
    for subject in subjects(backend)? {
        entries.extend(
            backend
                .held_entries(&subject)?
                .into_iter()
                .map(|held| held.entry),
        );
    }
    Ok(entries)
}

/// The walk's members worked out from the store's public reads alone: the
/// entities followed edges lead to from the start, and every held edge of a
/// followed type leading from one of them, removed or not.
fn members_of(backend: &InMemoryBackend, walk: &Walk) -> Result<BTreeSet<Subject>, NodeError> {
    backend.read_entities(|store| {
        let mut reached = BTreeSet::from([walk.start.clone()]);
        let mut pending = vec![walk.start.clone()];
        while let Some(near) = pending.pop() {
            for edge in store.edges_from(&near) {
                if walk.follows(&edge.ty) && reached.insert(edge.to.clone()) {
                    pending.push(edge.to);
                }
            }
        }
        let edges = store
            .subjects()
            .filter(|subject| match subject {
                Subject::Edge(edge) => walk.follows(&edge.ty) && reached.contains(&edge.from),
                Subject::Entity(_) => false,
            })
            .cloned()
            .collect::<Vec<_>>();
        reached
            .into_iter()
            .map(Subject::Entity)
            .chain(edges)
            .collect()
    })
}

struct GeneratedFollower {
    walk: Walk,
    follower: Follower,
    /// Every cursor this follower was ever handed, the first being none.
    cursors: Vec<Option<LogPosition>>,
    /// Every subject that was a member at one of this follower's pulls.
    entitled: BTreeSet<Subject>,
}

impl GeneratedFollower {
    /// Pulls and then checks the cursor's promise: the follower holds every
    /// entry the source holds about every member.
    fn pull_and_check(
        &mut self,
        source: &InMemoryBackend,
        dice: &mut Dice,
        seed: u64,
    ) -> TestResult {
        // An older cursor of its own is still a true statement about what the
        // follower holds, so the source must cope with being asked again.
        if dice.chance(20) {
            self.follower.cursor = *dice.pick(&self.cursors);
        }
        let batch = source.export_walk(&self.walk, self.follower.cursor)?;
        if dice.chance(15) {
            self.follower.backend.ingest_walk_batch(batch.clone())?;
        }
        self.follower.backend.ingest_walk_batch(batch.clone())?;
        self.follower.cursor = batch.through;
        self.cursors.push(batch.through);

        let members = members_of(source, &self.walk)?;
        let tracked = {
            let mut tracked = BTreeSet::new();
            NodeBackend::with_entities_mut(source, &mut |store| {
                tracked = store.walk_members(&self.walk).cloned().collect();
            })?;
            tracked
        };
        assert_eq!(
            tracked,
            members
                .iter()
                .filter_map(|subject| match subject {
                    Subject::Entity(entity) => Some(entity.clone()),
                    Subject::Edge(_) => None,
                })
                .collect(),
            "seed {seed}: the members the source tracks are the ones the walk reaches"
        );
        self.entitled.extend(members.iter().cloned());

        let at_source = held(source)?;
        let at_follower = held(&self.follower.backend)?;
        for member in &members {
            assert_eq!(
                at_follower.get(member),
                at_source.get(member),
                "seed {seed}: after a pull through {:?} the follower of {:?} lacks entries of \
                 member {member:?}",
                batch.through,
                self.walk
            );
        }
        for (subject, ids) in &at_follower {
            assert!(
                self.entitled.contains(subject),
                "seed {seed}: {subject:?} was never a member of {:?} at a pull",
                self.walk
            );
            assert!(
                at_source
                    .get(subject)
                    .is_some_and(|source| ids.is_subset(source)),
                "seed {seed}: the follower holds an entry of {subject:?} the source does not"
            );
        }
        Ok(())
    }
}

/// Runs one generated history: two writers, entries delivered to the source
/// out of order and in parts of groups, the source reopened from its journal,
/// and followers that pull at arbitrary moments from arbitrary cursors.
fn generated_history(seed: u64) -> TestResult {
    let mut dice = Dice(seed);
    let journal = MemoryJournal::new(node(1));
    let mut journal = journal;
    let mut source = InMemoryBackend::from_journal(journal.clone())?;
    let elsewhere = InMemoryBackend::new(node(2));

    let start = |number: usize| entity::<Photo>(&format!("e{number}"));
    let walks = [
        Walk {
            start: start(0),
            follow: Follow::Copying,
        },
        Walk {
            start: start(1),
            follow: Follow::Copying,
        },
        Walk {
            start: start(0),
            follow: Follow::Only(BTreeSet::from([Cover::TYPE, LIKES])),
        },
    ];
    let mut followers = (10_u128..)
        .zip(walks.iter().chain(&walks))
        .map(|(number, walk)| GeneratedFollower {
            walk: walk.clone(),
            follower: Follower::new(number),
            cursors: vec![None],
            entitled: BTreeSet::new(),
        })
        .collect::<Vec<_>>();

    let mut touched = Vec::new();
    for _ in 0..80 {
        match dice.roll(100) {
            0..40 => {
                commit(&source, generated_group(&mut dice, &mut touched))?;
            }
            40..52 => {
                commit(&elsewhere, generated_group(&mut dice, &mut touched))?;
            }
            // The other writer catches up, so what it writes next outranks
            // what the source holds.
            52..58 => {
                elsewhere.copy_entries(node(1), all_entries(&source)?)?;
            }
            // Part of what the other writer holds arrives, in any order.
            58..72 => {
                let mut arriving = all_entries(&elsewhere)?;
                arriving.retain(|_| dice.chance(50));
                for index in (1..arriving.len()).rev() {
                    arriving.swap(index, dice.roll(index.saturating_add(1)));
                }
                source.copy_entries(node(2), arriving)?;
            }
            72..76 => {
                journal = journal.reopened()?;
                source = InMemoryBackend::from_journal(journal.clone())?;
            }
            _ => {
                let chosen = dice.roll(followers.len());
                followers[chosen].pull_and_check(&source, &mut dice, seed)?;
            }
        }
    }
    for follower in &mut followers {
        follower.pull_and_check(&source, &mut dice, seed)?;
    }
    Ok(())
}

#[test]
fn a_follower_ends_holding_what_the_source_holds_of_the_walk() -> TestResult {
    for seed in 0..300 {
        generated_history(seed)?;
    }
    Ok(())
}

/// A source holding one album of `photos` photos, each written `versions`
/// times, and a follower that has pulled all of it.
struct Library {
    source: InMemoryBackend,
    follower: Follower,
    walk: Walk,
    photos: usize,
}

impl Library {
    fn new(photos: usize, versions: usize) -> Result<Self, Box<dyn Error>> {
        let source = InMemoryBackend::new(node(1));
        let names = (0..photos)
            .map(|number| format!("p{number}"))
            .collect::<Vec<_>>();
        let mut first = vec![set(is::<Album>("a"), &"Holiday")?];
        for name in &names {
            first.push(connect(edge::<InAlbum>("a", name)));
        }
        commit(&source, first)?;
        for version in 0..versions {
            let group = names
                .iter()
                .map(|name| set(is::<Photo>(name), &version))
                .collect::<Result<Vec<_>, _>>()?;
            commit(&source, group)?;
        }
        let walk = album_walk("a");
        let mut follower = Follower::new(2);
        let sent = follower.pull(&source, &walk)?;
        assert_eq!(
            sent.len(),
            photos
                .saturating_mul(versions.saturating_add(1))
                .saturating_add(1)
        );
        Ok(Self {
            source,
            follower,
            walk,
            photos,
        })
    }

    /// The typical time to export after one more write, over many writes.
    fn export_after_one_write(&mut self) -> Result<Duration, Box<dyn Error>> {
        let mut samples = Vec::new();
        for sample in 0..41_usize {
            let photo = sample.saturating_mul(7).checked_rem(self.photos);
            let name = format!("p{}", photo.unwrap_or(0));
            commit(&self.source, vec![set(is::<Photo>(&name), &"again")?])?;
            let started = Instant::now();
            let batch = self.source.export_walk(&self.walk, self.follower.cursor)?;
            samples.push(started.elapsed());
            assert_eq!(batch.groups.iter().map(Vec::len).sum::<usize>(), 1);
            self.follower.backend.ingest_walk_batch(batch.clone())?;
            self.follower.cursor = batch.through;
        }
        samples.sort();
        Ok(samples[samples.len() / 2])
    }
}

#[test]
fn export_with_a_cursor_costs_the_same_whatever_was_sent_before() -> TestResult {
    let mut small = Library::new(200, 2)?;
    let mut deep = Library::new(200, 50)?;
    let mut wide = Library::new(5_000, 2)?;
    let after_small = small.export_after_one_write()?;
    let after_deep = deep.export_after_one_write()?;
    let after_wide = wide.export_after_one_write()?;
    println!(
        "export after one write: 200 photos x 2 versions {after_small:?}; \
         200 x 50 versions {after_deep:?}; 5000 x 2 versions {after_wide:?}"
    );
    // NOTE(ts): an export that follows what was already sent grows 25 times
    // between the first measurement and each of the others. The bound leaves
    // room for a noisy machine and still fails that.
    let bound = after_small
        .saturating_mul(4)
        .saturating_add(Duration::from_micros(50));
    assert!(
        after_deep < bound,
        "export got slower with history: {after_small:?} then {after_deep:?}"
    );
    assert!(
        after_wide < bound,
        "export got slower with members: {after_small:?} then {after_wide:?}"
    );

    // What the one exception costs: the first export after a followed edge
    // inside the walk is removed walks the members once.
    commit(&wide.source, vec![remove(edge::<InAlbum>("a", "p0"))])?;
    let started = Instant::now();
    let batch = wide.source.export_walk(&wide.walk, wide.follower.cursor)?;
    println!(
        "export after removing one of 5000 edges: {:?} for {} entries",
        started.elapsed(),
        batch.groups.iter().map(Vec::len).sum::<usize>()
    );
    Ok(())
}
