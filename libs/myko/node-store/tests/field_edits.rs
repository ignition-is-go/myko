//! A write of a whole row says only what its writer changed. An entry of
//! another signer that lands after the write took its place and before the node
//! builds it keeps its field, and the write keeps its own.
//!
//! The entry lands while the store waits for its disk. A node that stopped is
//! opened again on the journal, which has the entry by then, and builds what
//! waits. See `stopped_node.rs` for how a test stops a node.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use common::{
    fixed_env,
    held::{Control, LIMIT, Release, open_again, titled},
    user::command,
};
use home::Home;
use myko::{
    item::{AnyItem, item_origin},
    prelude::*,
    server::{MykoServerContext, PartitionKey, PartitionSchema},
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Access, Authority, Content, Delivery, Edit, EntryId, FieldEdit, FieldEdits, Grant, Holder,
    Keypair, NodeId, Opened, Payload, Root, Scope, Seen, Signer as _, Statement, Subject, TypeName,
    WallTime,
};
use myko_journal::{MemoryJournal, Record};
use myko_node::{Build, Draft, Identity, Node};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};
use page::{Page, PageId};
use room::Room;
use sample::{Sample, SampleId};
use sheet::{Sheet, SheetId};

mod room {
    use myko::prelude::*;

    #[myko_item]
    pub struct Room {}
}

mod sheet {
    use myko::prelude::*;

    /// Shared.
    #[myko_item]
    pub struct Sheet {
        pub left: i64,
        pub right: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub more: Option<i64>,
    }
}

mod page {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Lives in a room.
    #[myko_item]
    pub struct Page {
        #[myko_partition_key]
        pub room: Arc<str>,
        pub left: i64,
        pub right: i64,
    }
}

mod home {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Says in which room the sample of the same id lives.
    #[myko_item]
    pub struct Home {
        pub room: Arc<str>,
    }
}

mod sample {
    use myko::prelude::*;

    #[myko_item]
    pub struct Sample {
        pub left: i64,
        pub right: i64,
    }
}

type Server = Arc<MykoServerContext>;

/// `left`, `right` and `more` of a row.
type Fields = (i64, i64, Option<i64>);

/// Each row as every start of a test has it.
const START: Fields = (1, 1, Some(1));

/// What the other signer writes to each row, unless it removes it.
const THEIRS: i64 = 9;

/// One way to write a row, with what a start shows of the row after it.
struct Way {
    ty: &'static str,
    name: &'static str,
    write: fn(&Server, &str),
    shows: Option<Fields>,
    is_removed: bool,
}

const fn way(
    ty: &'static str,
    name: &'static str,
    write: fn(&Server, &str),
    shows: Option<Fields>,
) -> Way {
    let is_removed = false;
    Way {
        ty,
        name,
        write,
        shows,
        is_removed,
    }
}

/// The other signer removes the row.
const fn removed(name: &'static str, write: fn(&Server, &str), shows: Option<Fields>) -> Way {
    let is_removed = true;
    Way {
        is_removed,
        ..way("Sheet", name, write, shows)
    }
}

const fn sheet_of(id: SheetId, (left, right, more): Fields) -> Sheet {
    Sheet {
        id,
        left,
        right,
        more,
    }
}

fn sheet(id: &str, left: i64) -> Sheet {
    sheet_of(id.into(), (left, 1, Some(1)))
}

fn page(id: &str, left: i64) -> Page {
    Page {
        id: id.into(),
        room: "r".into(),
        left,
        right: 1,
    }
}

fn sample(id: &str, left: i64) -> Sample {
    Sample {
        id: id.into(),
        left,
        right: 1,
    }
}

fn arc(item: impl AnyItem) -> Arc<dyn AnyItem> {
    Arc::new(item)
}

fn room(server: &Server) -> Server {
    Arc::new(server.partition(&PartitionKey::new("r")).unwrap())
}

/// A shared row, so that what comes with it follows root to its partition.
fn beside(id: &str) -> Arc<dyn AnyItem> {
    arc(sheet(&format!("beside {id}"), 1))
}

const BOTH: Option<Fields> = Some((2, THEIRS, Some(1)));
/// Of a type that has no `more`.
const BOTH_OF_TWO: Option<Fields> = Some((2, THEIRS, None));

const RETURNS: &str = "removal and the row again";

const WAYS: &[Way] = &[
    way(
        "Sheet",
        "set",
        |to, id| to.set(&sheet(id, 2)).unwrap(),
        BOTH,
    ),
    way(
        "Sheet",
        "batch",
        |to, id| to.batch_set(&[sheet(id, 2)]).unwrap(),
        BOTH,
    ),
    way(
        "Sheet",
        "batch of any",
        |to, id| {
            let row = arc(sheet(id, 2));
            to.set_batch_any([beside(id), row]).unwrap();
        },
        BOTH,
    ),
    way(
        "Sheet",
        "replace",
        |to, id| {
            let nothing: [Arc<dyn AnyItem>; 0] = [];
            to.replace_batch_any([arc(sheet(id, 2))], nothing).unwrap();
        },
        BOTH,
    ),
    way(
        "Sheet",
        "event of a client",
        |to, id| {
            let event = MEvent::from_item(&sheet(id, 2), MEventType::SET, "device");
            to.apply_event(event).unwrap();
        },
        BOTH,
    ),
    way(
        "Sheet",
        "events of a client",
        |to, id| {
            let event = |left| MEvent::from_item(&sheet(id, left), MEventType::SET, "device");
            to.apply_event_batch(vec![event(5), event(2)]).unwrap();
        },
        BOTH,
    ),
    way(
        "Sheet",
        "command",
        |to, id| {
            let ctx = command(to, "ann", id);
            let (done, unstored) = to.operate(|| {
                let done = ctx.emit_set(&sheet(id, 5));
                let done = done.and_then(|()| ctx.emit_set(&sheet(id, 2)));
                drop(ctx);
                done
            });
            unstored.when_stored(drop);
            done.unwrap();
        },
        BOTH,
    ),
    // The second takes the place of the first, which was not built.
    way(
        "Sheet",
        "live values",
        |to, id| {
            to.set(&sheet(id, 2)).unwrap();
            let row = sheet_of(id.into(), (2, 1, Some(5)));
            to.set(&row).unwrap();
        },
        Some((2, THEIRS, Some(5))),
    ),
    way(
        "Sheet",
        "twice in a batch",
        |to, id| {
            let row = sheet_of(id.into(), (1, 1, Some(5)));
            to.batch_set(&[sheet(id, 5), row]).unwrap();
        },
        Some((1, THEIRS, Some(5))),
    ),
    // Memory has the value already, and the store does not.
    way(
        "Sheet",
        "after a value for memory alone",
        |to, id| {
            to.set_transient(&sheet(id, 5)).unwrap();
            to.set_transient(&sheet(id, 2)).unwrap();
            to.set(&sheet(id, 2)).unwrap();
        },
        BOTH,
    ),
    way(
        "Sheet",
        "unchanged",
        |to, id| to.set(&sheet(id, 1)).unwrap(),
        Some((1, THEIRS, Some(1))),
    ),
    way(
        "Sheet",
        "without a field",
        |to, id| to.set(&sheet_of(id.into(), (2, 1, None))).unwrap(),
        BOTH_OF_TWO,
    ),
    // The later of two writes of one field.
    way(
        "Sheet",
        "same field",
        |to, id| to.set(&sheet_of(id.into(), (1, 2, Some(1)))).unwrap(),
        Some((1, 2, Some(1))),
    ),
    way(
        "Sheet",
        "removal",
        |to, id| to.del(&sheet(id, 1)).unwrap(),
        None,
    ),
    way(
        "Sheet",
        "removal by id",
        |to, id| to.del_by_id(Sheet::ENTITY_NAME_STATIC, id).unwrap(),
        None,
    ),
    way(
        "Sheet",
        RETURNS,
        |to, id| {
            to.batch_del(&[sheet(id, 1)]).unwrap();
            to.batch_set(&[sheet(id, 2)]).unwrap();
        },
        Some((2, 1, Some(1))),
    ),
    removed(
        "changed",
        |to, id| to.set(&sheet(id, 2)).unwrap(),
        Some((2, 1, Some(1))),
    ),
    removed(
        "not changed",
        |to, id| to.set(&sheet(id, 1)).unwrap(),
        Some(START),
    ),
    way(
        "Page",
        "in a partition",
        |to, id| to.set(&page(id, 2)).unwrap(),
        BOTH_OF_TWO,
    ),
    way(
        "Page",
        "by a partition",
        |to, id| room(to).set(&page(id, 2)).unwrap(),
        BOTH_OF_TWO,
    ),
    way(
        "Page",
        "behind a shared row",
        |to, id| {
            to.set_batch_any([beside(id), arc(page(id, 5))]).unwrap();
            to.set_batch_any([beside(id), arc(page(id, 1))]).unwrap();
        },
        Some((1, THEIRS, None)),
    ),
    way(
        "Page",
        "for memory alone in a partition",
        |to, id| {
            room(to).set_transient(&page(id, 2)).unwrap();
            to.set_batch_any([beside(id), arc(page(id, 2))]).unwrap();
        },
        BOTH_OF_TWO,
    ),
    way(
        "Page",
        "removal by id in a partition",
        |to, id| {
            let room = room(to);
            room.del_by_id(Page::ENTITY_NAME_STATIC, id).unwrap();
        },
        None,
    ),
    way(
        "Sample",
        "placed",
        |to, id| to.set(&sample(id, 2)).unwrap(),
        BOTH_OF_TWO,
    ),
    way(
        "Sample",
        "placed behind a shared row",
        |to, id| {
            let row = arc(sample(id, 2));
            to.set_batch_any([beside(id), row]).unwrap();
        },
        BOTH_OF_TWO,
    ),
];

fn schema() -> PartitionSchema {
    PartitionSchema::new().lifecycle::<Room>().route::<Sample>(
        &[Home::ENTITY_NAME_STATIC],
        |root, sample| {
            let homes = root.registry.get(Home::ENTITY_NAME_STATIC)?;
            let home = homes.get_value(&sample.id())?;
            let home = AnyItem::as_any(home.as_ref()).downcast_ref::<Home>()?;
            Some(PartitionKey::new(home.room.clone()))
        },
    )
}

fn serve(store: &Arc<NodeStore>) -> (MykoServer, Server) {
    let started = MykoServer::builder()
        .with_store(store.clone())
        .with_partitions(schema())
        .build();
    started.load_store().unwrap();
    let server = Arc::new(started.ctx());
    (started, server)
}

fn shown(server: &Server, ty: &str, id: &str) -> Option<Fields> {
    server.settle();
    match ty {
        "Sheet" => {
            let row = server.entity_snapshot::<Sheet>(&SheetId::from(id))?;
            Some((row.left, row.right, row.more))
        }
        "Page" => {
            let row = room(server).entity_snapshot::<Page>(&PageId::from(id))?;
            Some((row.left, row.right, None))
        }
        _ => {
            let row = room(server).entity_snapshot::<Sample>(&SampleId::from(id))?;
            Some((row.left, row.right, None))
        }
    }
}

fn now() -> WallTime {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    WallTime(u64::try_from(since.as_millis()).unwrap())
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn type_of(name: &str) -> TypeName {
    let here = item_origin(name).unwrap();
    TypeName::new(here.package, name, here.major)
}

/// The node of the store, on what its disk holds.
fn node_of_the_store(control: &Control) -> Node<MemoryJournal, Keypair> {
    let identity = Identity::first(Keypair::from_seed(&[5; 32]));
    Node::open(identity, control.records(), Build::opaque(), fixed_env()).unwrap()
}

/// Every record of `node`, each after those that its chain has before it.
fn records(node: &Node<MemoryJournal, Keypair>) -> Vec<Record> {
    let mut records: Vec<_> = node.journal().records().cloned().collect();
    records.sort_by_key(|record| record.number());
    records
}

/// The changes of the row `id` that `records` hold.
fn changes(records: &[Record], ty: &TypeName, id: &str) -> Vec<EntryId> {
    let of_row = |record: &&Record| {
        matches!(record.delivery(), Delivery::Full(entry)
            if matches!(entry.open(), Ok(Opened::Content(Content::Change(change)))
                if change.ty == *ty
                    && matches!(&change.subject, Subject::Entity(row) if **row == *id)))
    };
    let of_row = records.iter().filter(of_row);
    of_row.map(|record| record.header().id()).collect()
}

fn field(name: &str, value: i64, seen: Vec<EntryId>) -> Edit {
    let edit = FieldEdit {
        field: name.into(),
        value: Some(Payload::new(value.to_string().into_bytes())),
        seen: Seen::new(seen),
    };
    Edit::Fields(FieldEdits::new(vec![edit]).unwrap())
}

/// Writes one change of each row of [`WAYS`] as another node, which knows all
/// that the store has. The store does not get them yet. It gets another entry
/// at once, under a grant that ends at `ends`: the end of it is when the
/// store's node reads the journal.
fn write_as_another(control: &Control, root: Root, ends: WallTime) -> Vec<Vec<u8>> {
    let mut mine = node_of_the_store(control);
    let key = Keypair::from_seed(&[8; 32]);
    let mut grant = |not_after| {
        let grant = Grant {
            holder: Holder::Node(NodeId::of_first_key(&key.public())),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after,
        };
        let stated = mine.state(root, Statement::Grant(grant)).unwrap();
        stated.header().id()
    };
    let (short, lasting) = (grant(Some(ends)), grant(None));
    let mut other = Node::open(
        Identity::first(key),
        MemoryJournal::new(),
        Build::opaque(),
        fixed_env(),
    )
    .unwrap();
    // A node takes nothing of a root that it was not told to copy.
    other.want(root, []).unwrap();
    let known = records(&mine);
    for record in &known {
        other.receive(&record.delivery().encode()).unwrap();
    }
    let mut write = |under, ty: TypeName, id: &str, edit| {
        let draft = Draft {
            ty,
            subject: Subject::Entity(id.into()),
            edit,
            authority: Authority::Relaxed,
        };
        let written = other.write_under(root, under, draft).unwrap();
        Delivery::Full(written).encode()
    };
    let ends = write(
        short,
        type_of("StoreNote"),
        "theirs",
        field("rank", 1, vec![]),
    );
    let written = WAYS
        .iter()
        .map(|way| {
            let ty = type_of(way.ty);
            let seen = changes(&known, &ty, way.name);
            assert!(!seen.is_empty(), "{} is not there", way.name);
            let edit = if way.is_removed {
                Edit::Remove(Seen::new(seen))
            } else {
                field("right", THEIRS, seen)
            };
            write(lasting, ty, way.name, edit)
        })
        .collect();
    mine.receive(&ends).unwrap();
    assert_eq!(mine.held(&root).unwrap(), Vec::new());
    control.put_journal(mine.close());
    written
}

fn fill(server: &Server) {
    server.set(&Room { id: "r".into() }).unwrap();
    for way in WAYS {
        let id = way.name;
        match way.ty {
            "Sheet" => server.set(&sheet(id, 1)).unwrap(),
            "Page" => server.set(&page(id, 1)).unwrap(),
            _ => {
                let home = Home {
                    id: id.into(),
                    room: "r".into(),
                };
                server.set(&home).unwrap();
                server.set(&sample(id, 1)).unwrap();
            }
        }
    }
}

#[test]
fn an_entry_of_another_signer_that_lands_before_the_build_keeps_its_field() {
    lands_before_the_build("field-edits", None);
}

/// The store keeps the last value of a row that nobody asked for. That one then
/// says what the earlier ones changed too.
#[test]
fn a_value_that_takes_the_place_of_another_says_what_both_changed() {
    lands_before_the_build("field-edits-live", NonZeroU64::new(1));
}

fn lands_before_the_build(name: &str, max_pending: Option<NonZeroU64>) {
    let options = StoreOptions {
        max_pending,
        retry_delay: Duration::from_millis(1),
        ..StoreOptions::default()
    };
    let path = common::folder(name);
    common::write_key(&path);
    let control = Arc::new(Control::default());
    let store = open_again(&control, &path, options);
    let _release = Release(Arc::clone(&control));
    let (started, server) = serve(&store);
    fill(&server);
    drop((started, server));
    let root = Root::Principal(store.owner());
    store.close().unwrap();
    drop(store);

    let ends = WallTime(now().0 + 1500);
    let theirs = write_as_another(&control, root, ends);
    let store = open_again(&control, &path, options);
    let (started, server) = serve(&store);
    assert!(now() < ends, "the start took too long to see the grant end");
    for way in WAYS {
        let start = match way.ty {
            "Sheet" => START,
            _ => (START.0, START.1, None),
        };
        assert_eq!(
            shown(&server, way.ty, way.name),
            Some(start),
            "{}",
            way.name
        );
    }
    until("the grant did not end", || now() > ends);

    // The node stops at this write, and every later one waits behind it.
    control.set(|disk| {
        disk.reads_left = Some(0);
        disk.away = true;
    });
    store.persister().persist(titled("mine", "again")).unwrap();
    until("the node did not stop", || store.status().failure.is_some());
    for way in WAYS {
        (way.write)(&server, way.name);
    }
    let mut node = node_of_the_store(&control);
    for entry in &theirs {
        node.receive(entry).unwrap();
    }
    assert_eq!(node.held(&root).unwrap(), Vec::new());
    control.put_journal(node.close());
    control.set(|disk| {
        disk.reads_left = None;
        disk.away = false;
    });
    until("the store did not go on", || {
        let status = store.status();
        status.pending == 0 && status.failure.is_none()
    });
    drop((started, server));
    store.close().unwrap();
    drop(store);

    let store = open_again(&control, &path, options);
    let (started, server) = serve(&store);
    let wrong: Vec<_> = WAYS
        .iter()
        .map(|way| (way, shown(&server, way.ty, way.name)))
        .map(|(way, shown)| {
            let is_replaced = max_pending.is_some() && way.name == RETURNS;
            // The removal is never stored, so to others the row stayed.
            let shows = if is_replaced { BOTH } else { way.shows };
            (way.name, way.is_removed, shown, shows)
        })
        .filter(|(_, _, shown, shows)| shown != shows)
        .collect();
    assert!(
        wrong.is_empty(),
        "(name, removed, is, should be): {wrong:#?}"
    );
    drop((started, server));
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}
