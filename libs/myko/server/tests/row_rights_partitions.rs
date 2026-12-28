//! Rows of a partition whose place is decided by shared rows. A shared
//! change reaches a partition some time after it was made, and a row written
//! meanwhile still never goes to a reader who has lost the right to it.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cmp_owned,
    clippy::missing_const_for_fn,
    clippy::type_complexity
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};

use myko::{
    hyphae::{MapDiff, MapQuery, SelectExt as _, scheduler::Domain},
    prelude::{AnyItem, QueryBuildArgs, QueryHandler, QueryTestContext, Querying},
    report::ReportContext,
    request::RequestContext,
    server::{MykoServerContext, PartitionKey, PartitionSchema},
};
use myko_auth::{
    Access, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
    Capability, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef, RoleKey,
    SubjectRef, Who,
};
use myko_server::MykoServer;

pub mod project {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct RpProject {}
}
pub mod folder {
    use super::project::{RpProject, RpProjectId};
    use myko::prelude::*;
    #[myko_item]
    pub struct RpFolder {
        #[belongs_to(RpProject)]
        pub project_id: RpProjectId,
    }
}
pub mod room {
    use myko::prelude::*;
    /// Setting one opens the partition named by its id.
    #[myko_item]
    pub struct RpRoom {}
}
pub mod note {
    use super::folder::{RpFolder, RpFolderId};
    use myko::prelude::*;
    #[myko_item]
    pub struct RpNote {
        #[myko_partition_key]
        pub room: std::sync::Arc<str>,
        #[belongs_to(RpFolder)]
        pub folder_id: RpFolderId,
        pub text: String,
    }
}
pub mod seat {
    use myko::prelude::*;
    /// Names the room of the notes that name it.
    #[myko_item]
    pub struct RpSeat {
        pub room: std::sync::Arc<str>,
    }
}
use folder::RpFolder;
use note::{GetAllRpNotes, RpNote};
use project::RpProject;
use room::RpRoom;
use seat::RpSeat;

const TYPES: [&str; 3] = ["RpProject", "RpFolder", "RpNote"];

struct Rng(u64);
impl Rng {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }
}

struct Fixed(Arc<Access>);
impl Authorizer for Fixed {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        Some(self.0.clone())
    }
}

/// The context of `who`, who may read what is under `projects`.
fn context(ctx: &MykoServerContext, who: &str, projects: &BTreeSet<String>) -> ReportContext {
    let read = || {
        Capability::new(
            TYPES
                .iter()
                .map(|entity_type| EntityScope {
                    entity_type,
                    action: EntityAction::Read,
                })
                .collect::<Vec<_>>(),
        )
    };
    let access = Access::compile(
        Who {
            principal: who.to_owned().into(),
            roles: Arc::from([RoleKey("reader".into())]),
        },
        [],
        projects.iter().map(|id| {
            (
                ResourceRef {
                    entity_type: "RpProject",
                    id: id.as_str().into(),
                },
                SubjectRef::Principal(who.to_owned().into()),
                read(),
            )
        }),
    );
    let identity = AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "histories".into(),
            kind: PrincipalKind::User,
            subject: who.into(),
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: serde_json::Value::Null,
        expires_at: SystemTime::now() + Duration::from_hours(1),
    };
    let request = RequestContext::from_client(format!("tx-{who}").into(), who.into(), ctx.host_id)
        .with_auth(Some(AuthSession::new(identity, Arc::new(Fixed(access)))));
    ReportContext::new(Arc::new(request), Arc::new(ctx.clone()))
}

fn folder(n: usize, project: usize) -> RpFolder {
    RpFolder {
        id: format!("f{n}").into(),
        project_id: format!("p{project}").into(),
    }
}

type Frames = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Every row and removal that `reader` is told of the notes in `partition`,
/// as id and text.
fn watch(partition: &MykoServerContext, reader: &ReportContext) -> (Frames, impl Sized) {
    fn take(diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>, to: &mut Vec<(String, Option<String>)>) {
        let text = |row: &Arc<dyn AnyItem>| {
            let note = row.as_any().downcast_ref::<RpNote>().expect("note");
            Some(note.text.clone())
        };
        match diff {
            MapDiff::Initial { entries } => {
                to.extend(entries.iter().map(|(id, row)| (id.to_string(), text(row))));
            }
            MapDiff::Insert { key, value } => to.push((key.to_string(), text(value))),
            MapDiff::Update { key, new_value, .. } => {
                to.push((key.to_string(), text(new_value)));
            }
            MapDiff::Remove { key, .. } => to.push((key.to_string(), None)),
            MapDiff::Batch { changes } => {
                for change in changes {
                    take(change, to);
                }
            }
        }
    }
    let frames = Frames::default();
    let to = frames.clone();
    let guard = partition.in_domain(|| {
        let answer = reader.query_map_untyped(GetAllRpNotes {});
        let guard = answer.subscribe_diffs(move |diff| {
            take(diff, &mut to.lock().expect("frames"));
        });
        (answer, guard)
    });
    (frames, guard)
}

/// Reader `r` may read what is under `p0`.
fn history(seed: u64) -> Result<(), String> {
    let mut rng = Rng(seed);
    let schema = PartitionSchema::new().lifecycle::<RpRoom>();
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    for n in 0..2 {
        ctx.set(&RpProject {
            id: format!("p{n}").into(),
        })
        .expect("project");
        ctx.set(&folder(n, n)).expect("folder");
    }
    ctx.set(&RpRoom { id: "room".into() }).expect("room");
    ctx.settle();
    let partition = ctx
        .partition(&PartitionKey::new("room"))
        .expect("partition");
    let reader = context(&partition, "r", &BTreeSet::from(["p0".to_owned()]));
    let mut place = [0, 1];
    let mut notes: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut held = BTreeMap::new();
    let (frames, guard) = watch(&partition, &reader);
    for step in 0..30 {
        let mut rows: Vec<Arc<dyn AnyItem>> = Vec::new();
        let n = rng.below(2);
        if rng.below(3) != 0 {
            place[n] = rng.below(2);
            rows.push(Arc::new(folder(n, place[n])));
        }
        let readable = |place: [usize; 2], notes: &BTreeMap<String, (usize, String)>| {
            notes
                .iter()
                .filter(|(_, (at, _))| place[*at] == 0)
                .map(|(id, (_, text))| (id.clone(), text.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        // The shared rows of one call are a step of their own, which comes
        // before that of the partition's rows.
        let between = readable(place, &notes);
        if rows.is_empty() || rng.below(3) != 0 {
            let (id, at) = (format!("n{}", rng.below(3)), rng.below(2));
            let text = format!("{id}-{step}");
            notes.insert(id.clone(), (at, text.clone()));
            rows.push(Arc::new(RpNote {
                id: id.as_str().into(),
                room: "room".into(),
                folder_id: format!("f{at}").into(),
                text,
            }));
        }
        if rng.below(2) == 0 {
            ctx.batch_set_dyn(&rows).expect("batch");
        } else {
            // The partition can be about to be told of the first.
            for row in rows {
                ctx.set_dyn(row).expect("set");
            }
        }
        ctx.settle();
        let expected = readable(place, &notes);
        let arrived = std::mem::take(&mut *frames.lock().expect("frames"));
        for (id, text) in arrived {
            match text {
                Some(text)
                    if expected.get(&id) != Some(&text) && between.get(&id) != Some(&text) =>
                {
                    return Err(format!("step {step}: got {text}"));
                }
                Some(text) => drop(held.insert(id, text)),
                None => drop(held.remove(&id)),
            }
        }
        if held != expected {
            return Err(format!("step {step}: holds {held:?}, not {expected:?}"));
        }
    }
    drop(guard);
    Ok(())
}

#[test]
fn a_partition_tells_a_reader_only_what_it_may_read_by_then() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |value| value.parse().expect("a number"))
    };
    let histories = number("ROW_RIGHTS_HISTORIES", 200);
    let start = number("ROW_RIGHTS_SEED", 1);
    println!("histories {histories}, first seed {start}");
    for seed in start..start + histories {
        if let Err(error) = history(seed) {
            panic!("ROW_RIGHTS_SEED={seed} ROW_RIGHTS_HISTORIES=1: {error}");
        }
    }
}

/// A shared row names the partition of a note. One step gives that row
/// another partition and moves the note's folder, so the note is taken out of
/// one partition and placed in the other with other rights. Each partition
/// tells its reader the note only as the reader may read it there.
#[test]
fn a_row_that_is_moved_to_another_partition_is_told_only_as_it_may_be_read() {
    let schema = PartitionSchema::new()
        .lifecycle::<RpRoom>()
        .route::<RpNote>(&["RpSeat"], |root, note| {
            let seat = root.registry.get("RpSeat")?.get_value(&note.room)?;
            let seat = seat.as_any().downcast_ref::<RpSeat>()?;
            Some(PartitionKey::new(seat.room.clone()))
        });
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    for n in 0..2 {
        let id = format!("p{n}").into();
        ctx.set(&RpProject { id }).expect("project");
    }
    for room in ["here", "there"] {
        ctx.set(&RpRoom { id: room.into() }).expect("room");
    }
    ctx.settle();
    let open = |room: &str| {
        let partition = ctx.partition(&PartitionKey::new(room)).expect("partition");
        let reader = context(&partition, "r", &BTreeSet::from(["p0".to_owned()]));
        (partition, reader)
    };
    let (first, second) = (open("here"), open("there"));
    let (here, _here) = watch(&first.0, &first.1);
    let (there, _there) = watch(&second.0, &second.1);
    // The seat is in `room`, and the note's folder is under project `p`. The
    // reader may read what is under `p0`.
    let shared = |room: Option<&str>, p: usize| {
        let mut rows: Vec<Arc<dyn AnyItem>> = vec![Arc::new(folder(0, p))];
        if let Some(room) = room {
            rows.push(Arc::new(RpSeat {
                id: "s".into(),
                room: room.into(),
            }));
        }
        ctx.batch_set_dyn(&rows).expect("shared rows");
        ctx.settle();
    };
    let write = |text: &str| {
        ctx.set(&RpNote {
            id: "n".into(),
            room: "s".into(),
            folder_id: "f0".into(),
            text: text.into(),
        })
        .expect("note");
        ctx.settle();
    };
    let told = |frames: &Frames| std::mem::take(&mut *frames.lock().expect("frames"));
    let shown = |text: &str| vec![("n".to_owned(), Some(text.to_owned()))];
    let gone = vec![("n".to_owned(), None)];
    shared(Some("here"), 0);
    write("first");
    assert_eq!((told(&here), told(&there)), (shown("first"), vec![]));
    for round in 0..40 {
        shared(Some("there"), 1);
        assert_eq!((told(&here), told(&there)), (gone.clone(), vec![]));
        let text = format!("there-{round}");
        write(&text);
        assert_eq!((told(&here), told(&there)), (vec![], vec![]));
        shared(None, 0);
        assert_eq!((told(&here), told(&there)), (vec![], shown(&text)));
        shared(Some("here"), 1);
        assert_eq!((told(&here), told(&there)), (vec![], gone.clone()));
        let text = format!("here-{round}");
        write(&text);
        assert_eq!((told(&here), told(&there)), (vec![], vec![]));
        shared(None, 0);
        assert_eq!((told(&here), told(&there)), (shown(&text), vec![]));
    }
}

/// Rights that change while a partition opens or closes. Every text says
/// whether the reader may read it at any time after it was written.
#[test]
fn a_partition_that_opens_or_closes_tells_no_hidden_row() {
    let schema = PartitionSchema::new().lifecycle::<RpRoom>();
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    for n in 0..2 {
        let id = format!("p{n}").into();
        ctx.set(&RpProject { id }).expect("project");
    }
    let note = |id: &str, folder: usize, text: String| -> Arc<dyn AnyItem> {
        Arc::new(RpNote {
            id: id.into(),
            room: "room".into(),
            folder_id: format!("f{folder}").into(),
            text,
        })
    };
    let room = RpRoom { id: "room".into() };
    let mut seen = 0;
    for round in 0..300 {
        // The room opens, and the reader comes, right after f0 became
        // hidden and f1 became readable.
        let rows: [Arc<dyn AnyItem>; 2] = [Arc::new(folder(0, 1)), Arc::new(folder(1, 0))];
        ctx.batch_set_dyn(&rows).expect("folders");
        ctx.set(&room).expect("open");
        let partition = ctx
            .partition(&PartitionKey::new("room"))
            .expect("partition");
        let reader = context(&partition, "r", &BTreeSet::from(["p0".to_owned()]));
        let early = (round % 2 == 0).then(|| watch(&partition, &reader));
        let rows = [
            note("n0", 0, format!("hidden-{round}")),
            note("n1", 1, format!("open-{round}")),
        ];
        ctx.batch_set_dyn(&rows).expect("notes");
        let (frames, guard) = early.unwrap_or_else(|| watch(&partition, &reader));
        ctx.settle();
        // The room closes right after f1 became hidden and was written to.
        ctx.set(&folder(1, 1)).expect("folder");
        ctx.set_dyn(note("n1", 1, format!("hidden-too-{round}")))
            .expect("note");
        ctx.del(&room).expect("close");
        ctx.settle();
        let frames = frames.lock().expect("frames").clone();
        drop(guard);
        let texts: Vec<_> = frames.iter().filter_map(|(_, text)| text.clone()).collect();
        assert!(
            texts.iter().all(|text| text.starts_with("open-")),
            "{round}: {frames:?}"
        );
        seen += usize::from(texts.contains(&format!("open-{round}")));
    }
    assert_eq!(seen, 300);
}

/// A step of a partition puts two notes into its store, and no batch is
/// open around it. Whoever is told of the first note finds the second one
/// there. A step tells nothing before it is whole, in a partition too.
#[test]
fn a_step_of_a_partition_tells_nothing_before_it_is_whole() {
    let schema = PartitionSchema::new().lifecycle::<RpRoom>();
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    ctx.set(&RpRoom { id: "room".into() }).expect("room");
    ctx.settle();
    let partition = ctx
        .partition(&PartitionKey::new("room"))
        .expect("partition");
    let notes = partition.registry.get_or_create("RpNote");
    let whole = Arc::new(Mutex::new(Vec::new()));
    let (told, there) = (whole.clone(), notes.clone());
    let _guard = notes.subscribe_diffs(move |diff| {
        if !matches!(diff, MapDiff::Initial { .. }) {
            let second = there.get_value(&Arc::from("n1"));
            told.lock().expect("told").push(second.is_some());
        }
    });
    let note = |id: &str| -> Arc<dyn AnyItem> {
        Arc::new(RpNote {
            id: id.into(),
            room: "room".into(),
            folder_id: "f0".into(),
            text: id.into(),
        })
    };
    let (first, second) = (note("n0"), note("n1"));
    partition.registry.step(["RpNote"], || {
        drop(notes.insert(first.id(), first.clone()));
        drop(notes.insert(second.id(), second.clone()));
    });
    ctx.settle();
    let told = whole.lock().expect("told").clone();
    assert!(
        !told.is_empty() && told.iter().all(|whole| *whole),
        "{told:?}"
    );
}

/// A row that leaves one partition and comes to another is a step in each. A
/// read that crosses one of them is made again.
#[test]
fn a_row_that_leaves_and_comes_is_a_step_in_each_partition() {
    let schema = PartitionSchema::new()
        .lifecycle::<RpRoom>()
        .route::<RpNote>(&["RpSeat"], |root, note| {
            let seat = root.registry.get("RpSeat")?.get_value(&note.room)?;
            let seat = seat.as_any().downcast_ref::<RpSeat>()?;
            Some(PartitionKey::new(seat.room.clone()))
        });
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    for room in ["here", "there"] {
        ctx.set(&RpRoom { id: room.into() }).expect("room");
    }
    let sit = |room: &str| {
        ctx.set(&RpSeat {
            id: "s".into(),
            room: room.into(),
        })
        .expect("seat");
        ctx.settle();
    };
    let steps = |write: &dyn Fn()| {
        let before = ctx.registry.begun();
        write();
        ctx.settle();
        ctx.registry.begun() - before
    };
    sit("here");
    let one = steps(&|| {
        ctx.set(&RpNote {
            id: "n".into(),
            room: "s".into(),
            folder_id: "f0".into(),
            text: "n".into(),
        })
        .expect("note");
    });
    assert!(one > 0);
    // Nobody's rights depend on the seat itself.
    assert_eq!(steps(&|| sit("there")), 2 * one);
}

/// The notes that `reader` is given of `partition` when it asks now.
fn asked(partition: &MykoServerContext, reader: &ReportContext) -> Vec<String> {
    partition.in_domain(|| {
        let rows = reader.query_map_untyped(GetAllRpNotes {}).snapshot();
        let mut ids: Vec<_> = rows.iter().map(|(id, _)| id.to_string()).collect();
        ids.sort();
        ids
    })
}

/// A room with the notes `a` and `b` in it, both in folder 0, and a reader who
/// may read what is in folder 0. Folder 1 is out of reach.
fn room() -> (
    MykoServer,
    MykoServerContext,
    MykoServerContext,
    ReportContext,
) {
    let schema = PartitionSchema::new().lifecycle::<RpRoom>();
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    for n in 0..2 {
        let id = format!("p{n}").into();
        ctx.set(&RpProject { id }).expect("project");
        ctx.set(&folder(n, n)).expect("folder");
    }
    ctx.set(&RpRoom { id: "room".into() }).expect("room");
    ctx.settle();
    for id in ["a", "b"] {
        ctx.set(&note(id, 0)).expect("note");
    }
    ctx.settle();
    let partition = ctx
        .partition(&PartitionKey::new("room"))
        .expect("partition");
    let reader = context(&partition, "r", &BTreeSet::from(["p0".to_owned()]));
    (server, ctx, partition, reader)
}

fn note(id: &str, folder: usize) -> RpNote {
    RpNote {
        id: id.into(),
        room: "room".into(),
        folder_id: format!("f{folder}").into(),
        text: String::new(),
    }
}

const SOON: Duration = Duration::from_secs(20);

/// How often an answer to [`RpBuilt`] was built.
static BUILT: AtomicUsize = AtomicUsize::new(0);

/// All notes, by a build of its own.
#[myko::myko_query(RpNote)]
pub struct RpBuilt {}
impl QueryHandler for RpBuilt {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        BUILT.fetch_add(1, Ordering::SeqCst);
        let notes = ctx.query_context.registry().get_or_create("RpNote");
        Some((*notes).clone().select(|_| true))
    }
}

/// With nothing on its way, all who ask a partition the same have one answer,
/// also after a change of its rows or of the shared ones.
#[test]
fn an_open_answer_of_a_partition_is_shared_while_nothing_is_on_its_way() {
    let (_server, ctx, partition, reader) = room();
    let ask = || partition.in_domain(|| reader.query_map_untyped(RpBuilt {}));
    let first = ask();
    ctx.set(&note("a", 1)).expect("note");
    ctx.settle();
    let second = ask();
    ctx.set(&folder(1, 0)).expect("folder");
    ctx.settle();
    let third = ask();
    assert_eq!(BUILT.load(Ordering::SeqCst), 1);
    for answer in [first, second, third] {
        assert_eq!(answer.snapshot().len(), 2);
    }
}

/// The open answers of a partition are behind while it delivers something
/// else, though nothing is on its way at the shared rows. Who asks for the
/// same is not given one of them, from outside and from within the delivery.
#[test]
fn an_answer_of_a_partition_that_is_behind_is_given_to_nobody_else() {
    let (_server, ctx, partition, reader) = room();
    let held = partition.in_domain(|| reader.query_map_untyped(GetAllRpNotes {}));
    assert_eq!(asked(&partition, &reader), ["a", "b"]);
    // Comes to a note `busy`, stays there and asks within the delivery.
    let (reached, at) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let (inside, who) = (partition.clone(), reader.clone());
    let notes = partition.registry.get_or_create("RpNote");
    let _busy = notes.subscribe_diffs(move |diff| {
        if matches!(diff, MapDiff::Insert { key, .. } if &**key == "busy") {
            let _ = reached.send(Vec::new());
            let _ = wait.lock().expect("wait").recv_timeout(SOON * 3);
            let _ = reached.send(asked(&inside, &who));
        }
    });
    std::thread::scope(|scope| {
        // As who opens an answer there delivers what others wrote: in a batch
        // of the partition alone, so that the shared rows stay idle.
        scope.spawn(|| {
            partition.in_domain(Domain::current).batch(|| {
                let busy: Arc<dyn AnyItem> = Arc::new(note("busy", 1));
                drop(notes.insert(busy.id(), busy));
            });
        });
        at.recv_timeout(SOON).expect("the delivery");
        let go = go;
        ctx.set(&note("a", 1)).expect("note");
        let behind = held.contains_key(&Arc::from("a"));
        assert!(behind, "the change was delivered");
        assert_eq!(asked(&partition, &reader), ["b"]);
        ctx.set(&note("b", 1)).expect("note");
        go.send(()).expect("go");
        let within = at.recv_timeout(SOON).expect("the answer");
        assert!(within.is_empty(), "{within:?}");
    });
    ctx.settle();
    assert!(held.snapshot().is_empty());
    assert!(asked(&partition, &reader).is_empty());
}

/// A shared change is handed to a partition, which has not come to it yet and
/// delivers nothing. Its open answers are behind all the same.
#[test]
fn an_answer_of_a_partition_that_has_a_change_to_take_up_is_behind() {
    let (_server, ctx, partition, reader) = room();
    let held = partition.in_domain(|| reader.query_map_untyped(GetAllRpNotes {}));
    let (reached, at) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let domain = partition.in_domain(Domain::current);
    domain.hand_off(move || {
        let _ = reached.send(());
        let _ = wait.recv_timeout(SOON * 3);
    });
    at.recv_timeout(SOON).expect("the partition");
    ctx.set(&folder(0, 1)).expect("folder");
    let behind = held.contains_key(&Arc::from("a"));
    assert!(behind, "the change was delivered");
    assert!(asked(&partition, &reader).is_empty());
    go.send(()).expect("go");
    ctx.settle();
    assert!(held.snapshot().is_empty());
}
