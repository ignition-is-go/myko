// Assertions report the failing order; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn, clippy::indexing_slicing)]

use std::{
    error::Error,
    sync::{Arc, Mutex},
};

use myko_federation::{
    entry::{EntityRef, Entry},
    *,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

const ALBUM: TypeName = TypeName::new("photos::Album");
const PHOTO: TypeName = TypeName::new("photos::Photo");
const IN_ALBUM: TypeName = TypeName::new("photos::InAlbum");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Photo {
    caption: String,
}

#[derive(Debug, Default)]
struct MemoryJournal {
    node_id: Option<NodeId>,
    events: Mutex<Vec<EventEnvelope>>,
}

impl MemoryJournal {
    fn new(node_id: NodeId, events: Vec<EventEnvelope>) -> Arc<Self> {
        Arc::new(Self {
            node_id: Some(node_id),
            events: Mutex::new(events),
        })
    }

    /// Encodes and decodes every event the way a durable journal stores it.
    fn reopened(&self) -> Result<Arc<Self>, Box<dyn Error>> {
        let events = self
            .replay()?
            .iter()
            .map(|event| serde_json::from_str(&stored(event)?))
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

fn stored<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    bytes::compact(|| serde_json::to_string(value))
}

const fn node(number: u128) -> NodeId {
    NodeId::from_uuid(Uuid::from_u128(number))
}

const fn group(node_id: NodeId, sequence: u64) -> EventId {
    EventId::new(node_id, LogPosition::new(sequence))
}

fn album(id: &str) -> EntityRef {
    EntityRef::new(ALBUM, id)
}

fn photo(id: &str) -> EntityRef {
    EntityRef::new(PHOTO, id)
}

fn in_album(album_id: &str, photo_id: &str) -> Subject {
    Subject::Edge(EdgeRef {
        ty: IN_ALBUM,
        from: album(album_id),
        to: photo(photo_id),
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

fn captioned(caption: &str) -> Photo {
    Photo {
        caption: caption.to_owned(),
    }
}

fn held_ids(store: &EntityStore) -> Vec<EntryId> {
    let mut ids = store
        .subjects()
        .flat_map(|subject| store.history(subject))
        .map(|header| header.id)
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

/// Every entry `writer` wrote that the backend holds, read from its journal.
fn written_by(backend: &InMemoryBackend, writer: NodeId) -> Result<Vec<Entry>, NodeError> {
    let subjects = backend.read_entities(|store| store.subjects().cloned().collect::<Vec<_>>())?;
    let mut entries = Vec::new();
    for subject in &subjects {
        entries.extend(
            backend
                .held_entries(subject)?
                .into_iter()
                .map(|held| held.entry)
                .filter(|entry| entry.id.node == writer),
        );
    }
    entries.sort_by_key(|entry| entry.id);
    Ok(entries)
}

/// Everything an application or a copying node can read from a store.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    current: Vec<Entry>,
    photos_in_album: Vec<EntityRef>,
    albums_of_photo: Vec<EntityRef>,
    photo_rows: Vec<(Arc<str>, Arc<Photo>)>,
    held: Vec<EntryId>,
}

fn observe(store: &mut EntityStore) -> Observed {
    let mut current = store
        .subjects()
        .filter_map(|subject| store.current(subject).cloned())
        .collect::<Vec<_>>();
    current.sort_by(|left, right| left.subject.cmp(&right.subject));
    let mut photo_rows = store.rows::<Photo>(&PHOTO).snapshot();
    photo_rows.sort_by(|left, right| left.0.cmp(&right.0));
    Observed {
        current,
        photos_in_album: store
            .reached_from(&album("a"), &IN_ALBUM)
            .cloned()
            .collect(),
        albums_of_photo: store.reaching(&photo("p"), &IN_ALBUM).cloned().collect(),
        photo_rows,
        held: held_ids(store),
    }
}

/// Three writers: one creates an album, a photo and the edge between them in
/// one group; one writes the same photo without having seen that; one copies
/// the group and then recaptions the photo and removes the edge.
fn three_writers() -> Result<Vec<Entry>, Box<dyn Error>> {
    let (laptop, phone, gpu) = (node(1), node(2), node(3));

    let on_laptop = InMemoryBackend::new(laptop);
    commit(
        &on_laptop,
        1,
        vec![
            set(Subject::Entity(album("a")), &"Holiday")?,
            set(Subject::Entity(photo("p")), &captioned("beach"))?,
            set(in_album("a", "p"), &())?,
        ],
    )?;
    let created = written_by(&on_laptop, laptop)?;

    let on_phone = InMemoryBackend::new(phone);
    commit(
        &on_phone,
        2,
        vec![set(Subject::Entity(photo("p")), &captioned("phone first"))?],
    )?;
    commit(
        &on_phone,
        3,
        vec![set(
            Subject::Entity(photo("p")),
            &captioned("phone second"),
        )?],
    )?;

    let on_gpu = InMemoryBackend::new(gpu);
    on_gpu.copy_entries(laptop, created.clone())?;
    commit(
        &on_gpu,
        4,
        vec![
            set(Subject::Entity(photo("p")), &captioned("sunset"))?,
            EntryDraft {
                subject: in_album("a", "p"),
                change: Change::Removed,
            },
        ],
    )?;

    let mut entries = created;
    entries.extend(written_by(&on_phone, phone)?);
    entries.extend(written_by(&on_gpu, gpu)?);
    Ok(entries)
}

fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut all = Vec::new();
    for (index, first) in items.iter().enumerate() {
        let mut rest = items.to_vec();
        rest.remove(index);
        for mut tail in permutations(&rest) {
            tail.insert(0, first.clone());
            all.push(tail);
        }
    }
    all
}

#[test]
fn entity_store_converges_in_any_arrival_order() -> TestResult {
    let entries = three_writers()?;
    assert_eq!(entries.len(), 7);
    assert_eq!(
        entries.iter().map(|entry| entry.height).collect::<Vec<_>>(),
        [1, 1, 1, 1, 2, 2, 2],
        "heights follow what each writer held"
    );

    let mut reference = EntityStore::default();
    reference.apply(LogPosition::new(1), &entries).publish();
    let expected = observe(&mut reference);
    assert_eq!(
        expected.photo_rows,
        [(Arc::from("p"), Arc::new(captioned("sunset")))],
        "the highest entry wins, and node order breaks the tie at height 2"
    );
    assert!(
        expected.photos_in_album.is_empty() && expected.albums_of_photo.is_empty(),
        "the removal is higher than the edge it removes"
    );

    let orders = permutations(&entries);
    assert_eq!(orders.len(), 5040);
    let mut split_groups = 0_usize;
    for (number, order) in orders.iter().enumerate() {
        let batch_len = number % 3 + 1;
        let mut store = EntityStore::default();
        // NOTE(ts): half the orders open the typed rows first, so rows fed
        // entry by entry and rows filled from held state must agree.
        if number % 2 == 0 {
            drop(store.rows::<Photo>(&PHOTO));
        }
        for (position, batch) in (1_u64..).zip(order.chunks(batch_len)) {
            let of_first_group = batch
                .iter()
                .filter(|entry| entry.group == entries[0].group)
                .count();
            if (1..3).contains(&of_first_group) {
                split_groups += 1;
            }
            store.apply(LogPosition::new(position), batch).publish();
        }
        // A repeated delivery of entries already held changes nothing.
        store
            .apply(LogPosition::new(99), &order[..batch_len])
            .publish();
        assert_eq!(observe(&mut store), expected, "order {number}: {order:#?}");
    }
    assert!(
        split_groups > 0,
        "some orders split the group of three across batches"
    );
    Ok(())
}

fn journal_written_before_entries() -> Vec<&'static str> {
    include_str!("fixtures/journal_before_entries.jsonl")
        .lines()
        .collect()
}

#[test]
fn store_written_before_entries_still_opens() -> TestResult {
    let lines = journal_written_before_entries();
    let events = lines
        .iter()
        .map(|line| serde_json::from_str::<EventEnvelope>(line))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(events.len(), 2);
    for (event, line) in events.iter().zip(&lines) {
        assert_eq!(
            stored(event)?,
            *line,
            "an event without entries is stored as it was"
        );
    }

    let journal = MemoryJournal::new(node(1), events.clone());
    let backend = InMemoryBackend::from_journal(journal.clone())?;
    assert_eq!(backend.events_after(None)?, events);
    assert_eq!(backend.read_entities(|store| store.subjects().count())?, 0);

    let copied = Entry {
        id: EntryId {
            node: node(2),
            sequence: LogPosition::new(5),
            index: 0,
        },
        group: group(node(2), 5),
        height: 1,
        made_for: MadeFor::Nobody,
        subject: Subject::Entity(photo("p")),
        change: Change::Set {
            payload: Payload::new(serde_json::to_vec(&captioned("beach"))?),
        },
    };
    let recorded = backend
        .copy_entries(node(2), vec![copied])?
        .ok_or("the entry was not recorded")?;
    assert_eq!(recorded.position, LogPosition::new(3));
    assert_eq!(
        recorded.origin,
        group(node(1), 3),
        "recorded under the receiver's origin"
    );

    let reopened = InMemoryBackend::from_journal(journal.reopened()?)?;
    assert_eq!(reopened.events_after(None)?.len(), 3);
    assert_eq!(
        reopened.entity_rows::<Photo>(&PHOTO)?.snapshot(),
        [(Arc::from("p"), Arc::new(captioned("beach")))]
    );
    Ok(())
}

#[test]
fn copied_entry_keeps_its_payload_bytes_without_being_decoded() -> TestResult {
    // Not JSON and not UTF-8: no entity type can decode this value.
    let value = vec![0xff, 0xfe, 0x00, b'{', 0x80];
    let subject = Subject::Entity(photo("opaque"));
    let entry = Entry {
        id: EntryId {
            node: node(7),
            sequence: LogPosition::new(3),
            index: 2,
        },
        group: group(node(7), 3),
        height: 4,
        made_for: MadeFor::principal(PrincipalId::new("trevor"), PermissionRole::Full),
        subject: subject.clone(),
        change: Change::Set {
            payload: Payload::new(value.clone()),
        },
    };
    let payload_of = |entry: &Entry| match &entry.change {
        Change::Set { payload } => Ok(payload.clone()),
        Change::Removed => Err("the entry lost its value"),
    };
    let original = payload_of(&entry)?;

    let journal = MemoryJournal::new(node(1), Vec::new());
    let forwarder = InMemoryBackend::from_journal(journal.clone())?;
    forwarder.copy_entries(node(7), vec![entry.clone()])?;
    assert_eq!(
        forwarder.copy_entries(node(7), vec![entry.clone()])?,
        None,
        "an entry already held is not recorded twice"
    );
    assert!(
        forwarder.entity_rows::<Photo>(&PHOTO)?.is_empty(),
        "no row decodes"
    );

    let held = forwarder.held_entries(&subject)?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].entry, entry);
    assert!(
        payload_of(&held[0].entry)?.shares_buffer_with(&original),
        "holding an entry does not copy its value"
    );

    let journaled = stored(&journal.replay()?[0])?;
    assert!(journaled.contains(r#""payload":"//4Ae4A=""#), "{journaled}");

    let after_restart = InMemoryBackend::from_journal(journal.reopened()?)?;
    let exported = after_restart
        .held_entries(&subject)?
        .into_iter()
        .map(|held| held.entry)
        .collect::<Vec<_>>();
    let on_the_wire = stored(&exported)?;
    assert!(
        on_the_wire.contains(r#""payload":"//4Ae4A=""#),
        "{on_the_wire}"
    );

    let receiver = InMemoryBackend::new(node(3));
    receiver.copy_entries(node(1), serde_json::from_str(&on_the_wire)?)?;
    let arrived = receiver
        .read_entities(|store| store.current(&subject).cloned())?
        .ok_or("the receiver holds no entry")?;
    assert_eq!(arrived, entry);
    assert_eq!(payload_of(&arrived)?.as_bytes(), value.as_slice());
    Ok(())
}

fn request(command: u128) -> CommandRequest {
    let principal = PrincipalId::new("test:entity-store");
    CommandRequest {
        id: CommandId::from_uuid(Uuid::from_u128(command)),
        service_id: ServiceId::new("entity-store"),
        scope_id: ScopeId::new("entity-store/fixture:1"),
        principal_id: principal.clone(),
        authority: AuthorityPresentation::direct_node(principal),
        resource_claims: Vec::new(),
        application_capabilities: Vec::new(),
        arguments_digest: None,
        command_type: "entity-store.fixture".to_owned(),
        payload: Vec::new(),
    }
}

fn commit(
    backend: &InMemoryBackend,
    command: u128,
    entries: Vec<EntryDraft>,
) -> Result<EventEnvelope, Box<dyn Error>> {
    let request = request(command);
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
        .ok_or_else(|| "the commit recorded no event".into())
}

#[test]
fn committed_drafts_become_entries_only_on_their_writer() -> TestResult {
    let journal = MemoryJournal::new(node(1), Vec::new());
    let writer = InMemoryBackend::from_journal(journal.clone())?;
    let subject = Subject::Entity(photo("p"));
    let first = commit(
        &writer,
        1,
        vec![
            set(Subject::Entity(album("a")), &"Holiday")?,
            set(subject.clone(), &captioned("beach"))?,
        ],
    )?;
    let second = commit(
        &writer,
        2,
        vec![set(subject.clone(), &captioned("sunset"))?],
    )?;

    let written = writer.held_entries(&subject)?;
    assert_eq!(
        written
            .iter()
            .map(|held| (
                held.position,
                held.entry.id,
                held.entry.group,
                held.entry.height
            ))
            .collect::<Vec<_>>(),
        [
            (
                first.position,
                EntryId {
                    node: node(1),
                    sequence: first.origin.sequence,
                    index: 1
                },
                first.origin,
                1
            ),
            (
                second.position,
                EntryId {
                    node: node(1),
                    sequence: second.origin.sequence,
                    index: 0
                },
                second.origin,
                2
            ),
        ]
    );

    let reopened = InMemoryBackend::from_journal(journal.reopened()?)?;
    assert_eq!(
        reopened.held_entries(&subject)?,
        written,
        "replay gives every entry the identity and height it was written with"
    );

    let other = InMemoryBackend::new(node(2));
    other.ingest(first)?;
    assert_eq!(
        other.read_entities(|store| store.subjects().count())?,
        0,
        "a commit event copied whole carries drafts, which only the writer may number"
    );
    other.copy_entries(
        node(1),
        written.iter().map(|held| held.entry.clone()).collect(),
    )?;
    assert_eq!(
        other.entity_rows::<Photo>(&PHOTO)?.snapshot(),
        [(Arc::from("p"), Arc::new(captioned("sunset")))]
    );
    Ok(())
}

#[test]
fn a_record_of_copied_entries_stays_on_the_node_that_made_it() -> TestResult {
    let holder = InMemoryBackend::new(node(1));
    let entries = three_writers()?;
    let record = holder
        .copy_entries(node(2), entries)?
        .ok_or("the entries were not recorded")?;

    assert!(!ReplicationSelection::All.includes(&record.event));
    assert!(!ReplicationSelection::All.includes_in(&record.event, &ScopeTopology::default()));
    assert!(record.event.affected_scope_ids().is_empty());

    let other = InMemoryBackend::new(node(3));
    assert!(matches!(
        other.ingest(record),
        Err(NodeError::InvalidReplicationBatch(_))
    ));
    Ok(())
}

#[test]
fn a_superseded_value_is_kept_by_the_journal_and_not_by_the_store() -> TestResult {
    let subject = Subject::Entity(photo("p"));
    let first_value: Arc<[u8]> = serde_json::to_vec(&captioned("beach"))?.into();
    let entry = |sequence: u64, height: u64, payload: Payload| Entry {
        id: EntryId {
            node: node(7),
            sequence: LogPosition::new(sequence),
            index: 0,
        },
        group: group(node(7), sequence),
        height,
        made_for: MadeFor::Nobody,
        subject: subject.clone(),
        change: Change::Set { payload },
    };

    let mut store = EntityStore::default();
    store
        .apply(
            LogPosition::new(1),
            &[entry(1, 1, Payload::new(Arc::clone(&first_value)))],
        )
        .publish();
    assert_eq!(
        Arc::strong_count(&first_value),
        2,
        "the store keeps the value that decides the photo"
    );

    store
        .apply(
            LogPosition::new(2),
            &[entry(
                2,
                2,
                Payload::new(serde_json::to_vec(&captioned("sunset"))?),
            )],
        )
        .publish();
    assert_eq!(
        Arc::strong_count(&first_value),
        1,
        "the store let go of the superseded value"
    );
    assert_eq!(
        store.history(&subject),
        [
            EntryHeader {
                position: LogPosition::new(1),
                slot: 0,
                id: entry(1, 1, Payload::new(Vec::new())).id,
                height: 1,
                kind: ChangeKind::Set,
            },
            EntryHeader {
                position: LogPosition::new(2),
                slot: 0,
                id: entry(2, 2, Payload::new(Vec::new())).id,
                height: 2,
                kind: ChangeKind::Set,
            },
        ],
        "and still knows it holds the superseded entry and where"
    );

    let holder = InMemoryBackend::new(node(1));
    holder.copy_entries(
        node(7),
        vec![entry(1, 1, Payload::new(Arc::clone(&first_value)))],
    )?;
    holder.copy_entries(
        node(7),
        vec![entry(
            2,
            2,
            Payload::new(serde_json::to_vec(&captioned("sunset"))?),
        )],
    )?;
    let held = holder.held_entries(&subject)?;
    assert_eq!(held.len(), 2);
    assert_eq!(
        held[0].entry,
        entry(1, 1, Payload::new(Arc::clone(&first_value))),
        "the journal still serves the superseded entry whole"
    );
    Ok(())
}

/// A subscriber to one type's rows that reads the backend from inside its
/// notification: another type's rows, one entity, and the journal.
#[test]
fn a_row_subscriber_reads_the_backend_from_inside_its_notification() -> TestResult {
    use std::{sync::mpsc, time::Duration};

    let (seen, outcome) = mpsc::channel();
    let worker = std::thread::spawn(move || -> Result<(), String> {
        let backend = Arc::new(InMemoryBackend::new(node(1)));
        let photos = backend
            .entity_rows::<Photo>(&PHOTO)
            .map_err(|error| error.to_string())?;
        let reader = Arc::clone(&backend);
        let _watching = photos.subscribe_diffs(move |diff| {
            if matches!(diff, hyphae::MapDiff::Initial { .. }) {
                return;
            }
            let albums = reader
                .entity_rows::<String>(&ALBUM)
                .map(|rows| rows.snapshot());
            let current = reader.read_entities(|store| {
                store
                    .current(&Subject::Entity(photo("p")))
                    .map(|entry| entry.height)
            });
            let journaled = reader.held_entries(&Subject::Entity(photo("p")));
            let _sent = seen.send((
                albums.map_err(|error| error.to_string()),
                current.map_err(|error| error.to_string()),
                journaled
                    .map(|held| held.len())
                    .map_err(|error| error.to_string()),
            ));
        });
        commit(
            &backend,
            1,
            vec![
                set(Subject::Entity(album("a")), &"Holiday").map_err(|error| error.to_string())?,
                set(Subject::Entity(photo("p")), &captioned("beach"))
                    .map_err(|error| error.to_string())?,
            ],
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    });

    let (albums, current, journaled) = outcome
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "the subscriber never returned from reading the backend: deadlock")?;
    assert_eq!(
        albums?,
        [(Arc::from("a"), Arc::new("Holiday".to_owned()))],
        "the subscriber sees the album written in the same group"
    );
    assert_eq!(current?, Some(1));
    assert_eq!(journaled?, 1);
    worker
        .join()
        .map_err(|_| "the writer panicked")?
        .map_err(Into::into)
}

/// Types declared the way an application declares them, for the edge tests.
mod declared {
    use myko_items::{myko_edge, myko_item, myko_service};

    #[myko_service(Album, Photo)]
    pub struct Library;

    #[myko_item(service = Library, scope_root)]
    pub struct Album {
        title: String,
    }

    #[myko_item(service = Library, scope_root)]
    pub struct Photo {
        caption: String,
    }

    #[myko_edge(Album => Photo, member)]
    pub struct InAlbum;

    #[myko_edge(Album => Photo, refers, type_name = "photos::Cover")]
    pub struct Cover {
        pub crop: u32,
    }
}

fn connecting<E: MykoEdge>(
    from: &<E::From as MykoItem>::Id,
    to: &<E::To as MykoItem>::Id,
    payload: &E,
) -> Result<EntryDraft, serde_json::Error> {
    Ok(EntryDraft {
        subject: Subject::Edge(EdgeRef::of::<E>(from, to)),
        change: Change::Set {
            payload: payload.to_payload()?,
        },
    })
}

#[test]
fn edge_types_are_named_and_declared_like_entity_types() {
    use declared::{Album, Cover, InAlbum, Photo};

    assert_eq!(
        InAlbum::TYPE,
        TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::InAlbum"))
    );
    assert_eq!(Cover::TYPE, TypeName::new("photos::Cover"));
    assert_eq!(InAlbum::PRESET, EdgePreset::Member);
    assert_eq!(EdgePreset::declared(&Cover::TYPE), Some(EdgePreset::Refers));
    assert_eq!(EdgePreset::declared(&Album::TYPE_NAME), None);
    let declared = EdgeDeclaration::all()
        .find(|edge| edge.ty == InAlbum::TYPE)
        .map(|edge| (edge.from.clone(), edge.to.clone(), edge.preset.copies()));
    assert_eq!(
        declared,
        Some((
            EndType::Of(Album::TYPE_NAME),
            EndType::Of(Photo::TYPE_NAME),
            Copies::Downward
        ))
    );
    assert_eq!(EdgePreset::Refers.copies(), Copies::Nothing);
}

#[test]
#[allow(clippy::too_many_lines)] // One edge is followed through both nodes and both arrival orders.
fn two_nodes_connecting_the_same_pair_produce_one_edge() -> TestResult {
    use declared::{AlbumId, Cover, InAlbum, PhotoId};

    let (album_id, photo_id) = (AlbumId::from("a".to_owned()), PhotoId::from("p".to_owned()));
    let edge = EdgeRef::of::<InAlbum>(&album_id, &photo_id);
    let subject = Subject::Edge(edge.clone());
    let draft = connecting(&album_id, &photo_id, &InAlbum)?;
    assert!(
        matches!(&draft.change, Change::Set { payload } if payload.as_bytes().is_empty()),
        "an edge that carries nothing has no bytes to encode or decode"
    );

    let (laptop, phone) = (node(1), node(2));
    let on_laptop = InMemoryBackend::new(laptop);
    let on_phone = InMemoryBackend::new(phone);
    let rows_on_laptop = on_laptop.edge_rows::<InAlbum>()?;
    commit(&on_laptop, 1, vec![draft])?;
    commit(
        &on_phone,
        2,
        vec![
            connecting(&album_id, &photo_id, &InAlbum)?,
            connecting(&album_id, &photo_id, &Cover { crop: 3 })?,
        ],
    )?;
    let from_laptop = written_by(&on_laptop, laptop)?;
    let from_phone = written_by(&on_phone, phone)?;
    assert_eq!(
        (from_laptop.len(), from_phone.len()),
        (1, 2),
        "the phone also connected the pair with another edge type"
    );
    assert_eq!(
        from_laptop[0].subject, from_phone[0].subject,
        "each node named the edge from its type and ends alone"
    );

    on_laptop.copy_entries(phone, from_phone.clone())?;
    on_phone.copy_entries(laptop, from_laptop.clone())?;

    let observe = |backend: &InMemoryBackend| -> Result<_, NodeError> {
        let rows = backend.edge_rows::<InAlbum>()?.snapshot();
        backend.read_entities(|store| {
            (
                store.current(&subject).cloned(),
                store.history(&subject).len(),
                store
                    .subjects()
                    .filter(|held| matches!(held, Subject::Edge(held) if held.ty == InAlbum::TYPE))
                    .count(),
                store
                    .reached_from(&edge.from, &InAlbum::TYPE)
                    .cloned()
                    .collect::<Vec<_>>(),
                store
                    .reaching(&edge.to, &InAlbum::TYPE)
                    .cloned()
                    .collect::<Vec<_>>(),
                rows.iter()
                    .map(|(key, row)| (key.clone(), row.from.clone(), row.to.clone()))
                    .collect::<Vec<_>>(),
            )
        })
    };
    let connected = observe(&on_laptop)?;
    assert_eq!(connected, observe(&on_phone)?, "both nodes hold one edge");
    let (current, history, edges_of_type, reached, reaching, rows) = connected;
    assert_eq!(
        current.as_ref().map(|entry| entry.id.node),
        Some(phone),
        "the two connections are one edge's history, decided by the usual order"
    );
    assert_eq!((history, edges_of_type), (2, 1));
    assert_eq!(reached, std::slice::from_ref(&edge.to));
    assert_eq!(reaching, std::slice::from_ref(&edge.from));
    assert_eq!(
        rows,
        [((Arc::from("a"), Arc::from("p")), album_id, photo_id)]
    );
    assert_eq!(
        on_laptop
            .edge_rows::<Cover>()?
            .get_value(&(Arc::from("a"), Arc::from("p")))
            .map(|row| row.payload.crop),
        Some(3),
        "an edge type that carries data decodes it into its row"
    );

    for order in [
        [from_laptop.clone(), from_phone.clone()],
        [from_phone, from_laptop],
    ] {
        let watcher = InMemoryBackend::new(node(3));
        for entries in order {
            watcher.copy_entries(node(9), entries)?;
        }
        assert_eq!(
            watcher.read_entities(|store| store.current(&subject).cloned())?,
            current,
            "a third node agrees whichever connection it copied first"
        );
    }

    // NOTE(ts): the laptop removes the edge after seeing both connections, so
    // one removal outranks both and no second edge is left behind.
    commit(
        &on_laptop,
        3,
        vec![EntryDraft {
            subject: subject.clone(),
            change: Change::Removed,
        }],
    )?;
    on_phone.copy_entries(laptop, written_by(&on_laptop, laptop)?)?;
    for backend in [&on_laptop, &on_phone] {
        let (_, history, _, reached, reaching, rows) = observe(backend)?;
        assert_eq!(history, 3);
        assert!(reached.is_empty() && reaching.is_empty() && rows.is_empty());
    }
    assert!(
        rows_on_laptop.is_empty(),
        "rows opened before the edge existed followed it"
    );
    Ok(())
}

/// Acts for whatever principal it was last told, as a node's slip would.
#[derive(Default, Clone)]
struct Acting(Arc<Mutex<Option<MadeFor>>>);

impl Acting {
    fn now(&self, made_for: MadeFor) {
        if let Ok(mut acting) = self.0.lock() {
            *acting = Some(made_for);
        }
    }
}

impl ActingFor for Acting {
    fn made_for(&self, _held: &EntityStore) -> MadeFor {
        self.0
            .lock()
            .ok()
            .and_then(|acting| acting.clone())
            .unwrap_or(MadeFor::Nobody)
    }
}

fn principal(name: &str, role: PermissionRole) -> MadeFor {
    MadeFor::principal(PrincipalId::new(name), role)
}

fn whom(backend: &InMemoryBackend, subject: &Subject) -> Result<Vec<(NodeId, MadeFor)>, NodeError> {
    Ok(backend
        .held_entries(subject)?
        .into_iter()
        .map(|held| (held.entry.id.node, held.entry.made_for))
        .collect())
}

#[test]
fn a_commit_names_the_principal_its_node_acted_for_and_the_node() -> TestResult {
    let journal = MemoryJournal::new(node(1), Vec::new());
    let writer = InMemoryBackend::from_journal(journal.clone())?;
    let subject = Subject::Entity(photo("p"));

    commit(&writer, 1, vec![set(subject.clone(), &captioned("beach"))?])?;
    let acting = Acting::default();
    writer.act_for(Arc::new(acting.clone()))?;
    acting.now(principal("trevor", PermissionRole::Full));
    commit(
        &writer,
        2,
        vec![
            set(Subject::Entity(album("a")), &"Holiday")?,
            set(subject.clone(), &captioned("sunset"))?,
        ],
    )?;
    acting.now(MadeFor::Nobody);
    commit(&writer, 3, vec![set(subject.clone(), &captioned("dusk"))?])?;
    acting.now(principal("family", PermissionRole::Viewer));
    commit(&writer, 4, vec![set(subject.clone(), &captioned("night"))?])?;

    let expected = vec![
        (node(1), MadeFor::Nobody),
        (node(1), principal("trevor", PermissionRole::Full)),
        (node(1), MadeFor::Nobody),
        (node(1), principal("family", PermissionRole::Viewer)),
    ];
    assert_eq!(
        whom(&writer, &subject)?,
        expected,
        "each command names whom its node acted for when it committed, and a later change leaves earlier entries as they were"
    );
    assert_eq!(
        whom(&writer, &Subject::Entity(album("a")))?,
        [(node(1), principal("trevor", PermissionRole::Full))],
        "every entry of a group names the same principal"
    );

    acting.now(principal("someone else", PermissionRole::Full));
    let reopened = InMemoryBackend::from_journal(journal.reopened()?)?;
    assert_eq!(
        whom(&reopened, &subject)?,
        expected,
        "replay reads whom from the journal, not from whom the node acts for now"
    );
    Ok(())
}

#[test]
fn a_relayed_entry_keeps_its_writer_and_principal_and_its_value_unparsed() -> TestResult {
    let subject = Subject::Entity(photo("opaque"));
    let writer = InMemoryBackend::new(node(1));
    let writer_acts = Acting::default();
    writer.act_for(Arc::new(writer_acts.clone()))?;
    writer_acts.now(principal("trevor", PermissionRole::Full));
    commit(
        &writer,
        1,
        vec![EntryDraft {
            subject: subject.clone(),
            // Not JSON: nothing on the way may decode it.
            change: Change::Set {
                payload: Payload::new(vec![0xff, 0x00, 0x80]),
            },
        }],
    )?;
    let written = written_by(&writer, node(1))?;

    let relay = InMemoryBackend::new(node(2));
    let relay_acts = Acting::default();
    relay.act_for(Arc::new(relay_acts.clone()))?;
    relay_acts.now(principal("neighbour", PermissionRole::Full));
    relay.copy_entries(node(1), written.clone())?;
    let relayed = relay
        .held_entries(&subject)?
        .into_iter()
        .map(|held| held.entry)
        .collect::<Vec<_>>();
    assert_eq!(relayed, written, "the relay holds the entry as written");
    let value = |entry: &Entry| match &entry.change {
        Change::Set { payload } => Ok(payload.clone()),
        Change::Removed => Err("the entry lost its value"),
    };
    assert!(
        value(&relayed[0])?.shares_buffer_with(&value(&written[0])?),
        "the relay passes the value on without copying or parsing it"
    );

    let receiver = InMemoryBackend::new(node(3));
    receiver.copy_entries(node(2), serde_json::from_str(&stored(&relayed)?)?)?;
    assert_eq!(
        whom(&receiver, &subject)?,
        [(node(1), principal("trevor", PermissionRole::Full))],
        "the entry arrives naming its writer's node and principal, not the relay's"
    );
    Ok(())
}

#[test]
fn a_journal_written_before_principals_were_recorded_still_opens() -> TestResult {
    let lines = include_str!("fixtures/journal_before_made_for.jsonl")
        .lines()
        .collect::<Vec<_>>();
    let events = lines
        .iter()
        .map(|line| serde_json::from_str::<EventEnvelope>(line))
        .collect::<Result<Vec<_>, _>>()?;
    for (event, line) in events.iter().zip(&lines) {
        assert_eq!(stored(event)?, *line, "an old event is stored as it was");
    }

    let journal = MemoryJournal::new(node(1), events);
    let backend = InMemoryBackend::from_journal(journal.clone())?;
    let acting = Acting::default();
    backend.act_for(Arc::new(acting.clone()))?;
    acting.now(principal("trevor", PermissionRole::Full));
    for (subject, writer) in [
        (Subject::Entity(album("a")), node(1)),
        (Subject::Entity(photo("p")), node(1)),
        (Subject::Entity(photo("q")), node(2)),
    ] {
        assert_eq!(
            whom(&backend, &subject)?,
            [(writer, MadeFor::Unrecorded)],
            "an old entry reads as written by a build that did not record whom, not as made for nobody"
        );
    }

    commit(
        &backend,
        9,
        vec![set(Subject::Entity(photo("p")), &captioned("new"))?],
    )?;
    let reopened = InMemoryBackend::from_journal(journal.reopened()?)?;
    assert_eq!(
        whom(&reopened, &Subject::Entity(photo("p")))?,
        [
            (node(1), MadeFor::Unrecorded),
            (node(1), principal("trevor", PermissionRole::Full)),
        ]
    );
    Ok(())
}
