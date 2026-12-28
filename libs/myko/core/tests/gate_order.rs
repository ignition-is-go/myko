//! A write into a partition, the thread of that partition and a holder of the
//! access gate never wait for each other.
//!
//! The first cases stop the thread of a partition with a job of its own, queue
//! behind it what a shared removal derives there, and then start the writers
//! that used to end in a ring of waits. A case that is not through by its time
//! limit fails. Its threads are left as they are.
//!
//! The cases with one thread walk a path that took two places in the other
//! order than `store/order.rs` has them. Nothing waits there. A debug build
//! stops them by its check of the order, on the first run.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::similar_names
)]

use std::{
    cell::RefCell,
    sync::{Arc, mpsc},
    time::{Duration, SystemTime},
};

pub use myko::*;
use myko::{
    auth::{
        Access, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
        Capability, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef, RoleKey,
        SubjectRef, Who,
    },
    prelude::{AnyItem, Eventable, MEventType},
    server::{
        CommittedHistoryEvent, HandlerRegistry, HistoryEntityKey, HistoryPage,
        HistoryReplayProvider, MutationValidatorRegistration, MykoServerContext, MykoServerRuntime,
        PartitionKey, PartitionSchema, PersistError, ProposedState, RelationshipManager,
        WriteAuthority, persister::PersisterRouter,
    },
    store::StoreRegistry,
};
use parking_lot::Mutex;
use uuid::Uuid;

pub mod project {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct GoProject {}
}
pub mod folder {
    use super::project::{GoProject, GoProjectId};
    use myko::prelude::*;
    /// Shared. Removing a folder removes every scene in it.
    #[myko_item]
    pub struct GoFolder {
        #[belongs_to(GoProject)]
        pub project_id: GoProjectId,
    }
}
pub mod room {
    use super::project::{GoProject, GoProjectId};
    use myko::prelude::*;
    /// Shared. Setting a room opens the partition named by its id.
    #[myko_item]
    pub struct GoRoom {
        #[belongs_to(GoProject)]
        pub project_id: GoProjectId,
    }
}
pub mod scene {
    use std::sync::Arc;

    use super::folder::{GoFolder, GoFolderId};
    use myko::prelude::*;
    /// In a room, secured through its shared folder.
    #[myko_item]
    pub struct GoScene {
        pub room: Arc<str>,
        #[belongs_to(GoFolder)]
        pub folder_id: GoFolderId,
        pub name: String,
    }
}
pub mod note {
    use std::sync::Arc;

    use myko::prelude::*;
    /// In a room, and nothing that anybody's rights rest on.
    #[myko_item]
    pub struct GoNote {
        pub room: Arc<str>,
        pub text: String,
    }
}
pub mod cue {
    use std::sync::Arc;

    use super::folder::{GoFolder, GoFolderId};
    use myko::prelude::*;
    /// Routed to the room it names, and secured through its shared folder.
    #[myko_item]
    pub struct GoCue {
        pub room: Arc<str>,
        #[belongs_to(GoFolder)]
        pub folder_id: GoFolderId,
    }
}
pub mod book {
    use std::sync::Arc;

    use super::cue::{GoCue, GoCueId};
    use myko::prelude::*;
    /// In a room, under a routed row, and secured through it.
    #[myko_item]
    pub struct GoBook {
        pub room: Arc<str>,
        #[belongs_to(GoCue)]
        pub cue_id: GoCueId,
    }
}
pub mod mark {
    use std::sync::Arc;

    use super::{
        folder::{GoFolder, GoFolderId},
        note::{GoNote, GoNoteId},
    };
    use myko::prelude::*;
    /// In a room, on a note, and secured through its shared folder. Removing
    /// the note removes it.
    #[myko_item]
    pub struct GoMark {
        pub room: Arc<str>,
        #[belongs_to(GoNote)]
        pub note_id: GoNoteId,
        #[belongs_to(GoFolder)]
        pub folder_id: GoFolderId,
    }
}
pub mod tag {
    use myko::prelude::*;
    /// Shared, and nothing that anybody's rights rest on.
    #[myko_item]
    pub struct GoTag {}
}
pub mod bin {
    use super::{
        project::{GoProject, GoProjectId},
        tag::{GoTag, GoTagId},
    };
    use myko::prelude::*;
    /// Shared, secured through its project. Removing its tag removes it.
    #[myko_item]
    pub struct GoBin {
        #[belongs_to(GoProject)]
        pub project_id: GoProjectId,
        #[belongs_to(GoTag)]
        pub tag_id: GoTagId,
    }
}
use bin::GoBin;
use book::GoBook;
use cue::GoCue;
use folder::GoFolder;
use mark::GoMark;
use note::GoNote;
use project::GoProject;
use room::GoRoom;
use scene::GoScene;
use tag::GoTag;

thread_local! {
    /// Told once when this thread asks which room a row goes to.
    static ROUTES: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
    /// Told once when this thread asks what its caller may write.
    static ASKS: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
}

fn tell(hook: &'static std::thread::LocalKey<RefCell<Option<mpsc::Sender<()>>>>) {
    if let Some(told) = hook.with(|hook| hook.borrow_mut().take()) {
        // Not every case listens to every hook.
        let _unheard = told.send(());
    }
}

thread_local! {
    /// Told when this thread checks the write of a note or a cue, which then
    /// waits to be let go.
    static CHECKS: RefCell<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> =
        const { RefCell::new(None) };
}

/// Stops a write where it has been let into its room and has neither written
/// its event nor derived anything yet.
#[allow(clippy::unnecessary_wraps, reason = "the validator signature")]
fn pause_in_check(_: &ProposedState<'_>, _: bool) -> Result<(), String> {
    if let Some((checks, goes_on)) = CHECKS.with(|hook| hook.borrow_mut().take()) {
        checks.send(()).expect("the test listens");
        // Goes on when the test lets it, or when the test is gone.
        let _gone = goes_on.recv();
    }
    Ok(())
}

myko::inventory::submit! {
    MutationValidatorRegistration {
        validate_reversal_deletes: false,
        entity_types: &[GoNote::ENTITY_NAME_STATIC, GoCue::ENTITY_NAME_STATIC],
        validate: pause_in_check,
    }
}

/// A history that holds nothing. A server that has one takes the transaction
/// gate for every write.
struct NoHistory(myko::hyphae::Cell<Option<Arc<CommittedHistoryEvent>>, myko::hyphae::CellMutable>);
impl HistoryReplayProvider for NoHistory {
    fn committed_history_event(
        &self,
    ) -> myko::hyphae::Cell<Option<Arc<CommittedHistoryEvent>>, myko::hyphae::CellImmutable> {
        self.0.clone().lock()
    }

    fn entity_history_page(
        &self,
        _: &HistoryEntityKey,
        _: &myko::wire::QueryWindow,
    ) -> Result<HistoryPage, String> {
        Err("this history holds nothing".into())
    }

    fn replay_to_store(&self, _: &str, _: &HandlerRegistry) -> Result<Arc<StoreRegistry>, String> {
        Err("this history holds nothing".into())
    }
}

/// alice edits project `a` and nothing else.
struct Policy;
impl Authorizer for Policy {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        tell(&ASKS);
        let subject = identity?.principal.subject.clone();
        let editor = RoleKey("editor".into());
        let allow = [
            GoProject::ENTITY_NAME_STATIC,
            GoFolder::ENTITY_NAME_STATIC,
            GoRoom::ENTITY_NAME_STATIC,
            GoScene::ENTITY_NAME_STATIC,
            GoCue::ENTITY_NAME_STATIC,
            GoBook::ENTITY_NAME_STATIC,
            GoMark::ENTITY_NAME_STATIC,
            GoBin::ENTITY_NAME_STATIC,
        ]
        .into_iter()
        .flat_map(|entity_type| {
            [
                EntityAction::Read,
                EntityAction::Write,
                EntityAction::Delete,
            ]
            .into_iter()
            .map(move |action| EntityScope {
                entity_type,
                action,
            })
        })
        .collect();
        Some(Access::compile(
            Who {
                principal: subject.clone().into(),
                roles: Arc::from([editor.clone()]),
            },
            [(SubjectRef::Role(editor), Capability::default())],
            [(
                ResourceRef {
                    entity_type: GoProject::ENTITY_NAME_STATIC,
                    id: "a".into(),
                },
                SubjectRef::Principal(subject.into()),
                Capability::new(allow),
            )],
        ))
    }
}

/// A caller whose writes of protected rows are checked, and so hold the gate
/// alone.
fn alice() -> WriteAuthority {
    WriteAuthority::Caller(AuthSession::new(
        AuthenticatedIdentity {
            user_id: None,
            principal: Principal {
                issuer: "test".into(),
                kind: PrincipalKind::User,
                subject: "alice".into(),
            },
            client_id: None,
            scopes: vec![],
            delegation: vec![],
            claims: serde_json::Value::Null,
            expires_at: SystemTime::now()
                .checked_add(Duration::from_secs(300))
                .expect("expiry"),
        },
        Arc::new(Policy),
    ))
}

fn root() -> MykoServerContext {
    root_with(None)
}

fn root_with(history: Option<Arc<dyn HistoryReplayProvider>>) -> MykoServerContext {
    let schema = PartitionSchema::new()
        .lifecycle::<GoRoom>()
        .partition_by::<GoScene>(|scene| {
            tell(&ROUTES);
            PartitionKey::new(scene.room.clone())
        })
        .partition_by::<GoNote>(|note| {
            tell(&ROUTES);
            PartitionKey::new(note.room.clone())
        })
        .partition_by::<GoBook>(|book| {
            tell(&ROUTES);
            PartitionKey::new(book.room.clone())
        })
        .partition_by::<GoMark>(|mark| PartitionKey::new(mark.room.clone()))
        .route::<GoCue>(&[], |_, cue| {
            tell(&ROUTES);
            Some(PartitionKey::new(cue.room.clone()))
        });
    MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(PersisterRouter::default()),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: history,
        },
    )
    .with_partitions(schema)
}

fn scene(id: &str, folder: &str) -> GoScene {
    GoScene {
        id: id.into(),
        room: "r".into(),
        folder_id: folder.into(),
        name: id.into(),
    }
}

/// A write by alice, which is checked.
fn checked(
    root: &MykoServerContext,
    change: MEventType,
    row: Arc<dyn AnyItem>,
) -> Result<(), PersistError> {
    root.apply_item_event_batch_as(&alice(), vec![(change, row)])
        .map(drop)
}

fn limit() -> Duration {
    let seconds = std::env::var("GATE_ORDER_LIMIT_SECS")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(20);
    Duration::from_secs(seconds)
}

/// How long a thread gets to go from the last thing it told to the lock it
/// then waits for.
const REACHES: Duration = Duration::from_millis(300);

/// A server whose room `r` has a removal waiting behind a job that the test
/// lets go.
struct Stopped {
    root: Arc<MykoServerContext>,
    let_go: mpsc::Sender<()>,
}

/// Room `r` with a scene in each of two folders. Its thread is stopped, and
/// behind that waits the removal of the scene of the folder that was just
/// removed. That removal takes the gate shared when it runs.
fn stopped() -> Stopped {
    let root = Arc::new(root());
    root.set(&GoProject { id: "a".into() }).expect("project");
    let room = GoRoom {
        id: "r".into(),
        project_id: "a".into(),
    };
    root.set(&room).expect("room");
    for id in ["kept", "removed"] {
        let folder = GoFolder {
            id: id.into(),
            project_id: "a".into(),
        };
        root.set(&folder).expect("folder");
        root.set(&scene(id, id)).expect("scene");
    }
    root.settle();
    let (stops, stopped) = mpsc::channel();
    let (let_go, goes_on) = mpsc::channel::<()>();
    let room = root
        .partition(&PartitionKey::new("r"))
        .expect("the room is open");
    room.domain().hand_off(move || {
        stops.send(()).expect("the test listens");
        // Goes on when the test lets it, or when the test is gone.
        let _gone = goes_on.recv();
    });
    stopped.recv_timeout(limit()).expect("the room's thread");
    root.del(&GoFolder {
        id: "removed".into(),
        project_id: "a".into(),
    })
    .expect("the folder goes");
    Stopped { root, let_go }
}

type Done = mpsc::Receiver<Result<(), PersistError>>;

/// Runs `write` on a thread of its own. The first receiver hears when that
/// thread asks for the room of a row, the second when it asks what its caller
/// may write, the third how the write ended.
fn start(
    write: impl FnOnce() -> Result<(), PersistError> + Send + 'static,
) -> (mpsc::Receiver<()>, mpsc::Receiver<()>, Done) {
    let (routes, routed) = mpsc::channel();
    let (asks, asked) = mpsc::channel();
    let (ends, done) = mpsc::channel();
    std::thread::spawn(move || {
        ROUTES.with(|hook| *hook.borrow_mut() = Some(routes));
        ASKS.with(|hook| *hook.borrow_mut() = Some(asks));
        drop(ends.send(write()));
    });
    (routed, asked, done)
}

fn through(done: &Done, who: &str) -> Result<(), PersistError> {
    done.recv_timeout(limit())
        .unwrap_or_else(|ended| match ended {
            mpsc::RecvTimeoutError::Timeout => panic!("{who} waits for ever"),
            mpsc::RecvTimeoutError::Disconnected => panic!("{who} panicked, see above"),
        })
}

static SERIAL: Mutex<()> = Mutex::new(());

/// A checked write holds the gate alone. It must not wait for the thread of
/// the room while that thread has a derived write to make.
#[test]
fn a_checked_write_does_not_wait_for_the_room_that_waits_for_the_gate() {
    let _serial = SERIAL.lock();
    let Stopped { root, let_go } = stopped();
    let writer = Arc::clone(&root);
    let (routed, _asked, done) =
        start(move || checked(&writer, MEventType::SET, Arc::new(scene("kept", "kept"))));
    routed.recv_timeout(limit()).expect("alice writes");
    let_go.send(()).expect("the room's thread");
    through(&done, "the checked write").expect("alice may write her scene");
    root.settle();
}

/// A routed row is admitted under the gate and applied by the queue of its
/// room. Its writer must not wait for that queue's turn while it holds the
/// gate.
#[test]
fn a_checked_write_of_a_routed_row_does_not_wait_for_the_room() {
    let _serial = SERIAL.lock();
    let Stopped { root, let_go } = stopped();
    let writer = Arc::clone(&root);
    let (routed, _asked, done) = start(move || {
        let cue = GoCue {
            id: "c".into(),
            room: "r".into(),
            folder_id: "kept".into(),
        };
        checked(&writer, MEventType::SET, Arc::new(cue))
    });
    routed.recv_timeout(limit()).expect("alice writes");
    let_go.send(()).expect("the room's thread");
    through(&done, "the checked write").expect("alice may write her cue");
    root.settle();
}

/// The queue of the room runs when the gate is given back, and that is before
/// the write returns: the caller reads its own row at once.
#[test]
fn a_checked_write_of_a_routed_row_is_there_when_the_call_returns() {
    let _serial = SERIAL.lock();
    let Stopped { root, let_go } = stopped();
    let_go.send(()).expect("the room's thread");
    root.settle();
    let cue = GoCue {
        id: "c".into(),
        room: "r".into(),
        folder_id: "kept".into(),
    };
    checked(&root, MEventType::SET, Arc::new(cue)).expect("alice may write her cue");
    let room = root
        .partition(&PartitionKey::new("r"))
        .expect("the room is open");
    let written = room
        .registry
        .get_or_create(GoCue::ENTITY_NAME_STATIC)
        .get_value(&Arc::from("c"));
    assert!(written.is_some(), "the cue is in its room");
    root.settle();
}

/// A write that changes what a check reads holds the gate shared. A holder
/// that wants it alone then keeps every new shared holder out, the thread of
/// the room too.
#[test]
fn a_write_the_room_and_one_who_wants_the_gate_alone_do_not_wait_in_a_ring() {
    let _serial = SERIAL.lock();
    let Stopped { root, let_go } = stopped();
    let writer = Arc::clone(&root);
    let (routed, _, written) = start(move || writer.set(&scene("kept", "kept")));
    routed.recv_timeout(limit()).expect("a scene is written");
    std::thread::sleep(REACHES);
    let adder = Arc::clone(&root);
    let (_, asked, alone) = start(move || {
        let folder = GoFolder {
            id: "new".into(),
            project_id: "a".into(),
        };
        checked(&adder, MEventType::SET, Arc::new(folder))
    });
    asked.recv_timeout(limit()).expect("alice writes");
    std::thread::sleep(REACHES);
    let_go.send(()).expect("the room's thread");
    through(&written, "the write of the scene").expect("the scene is written");
    through(&alone, "the checked write").expect("alice may add a folder");
    root.settle();
}

/// A write keeps its room from closing. It must not wait for the thread of
/// the room meanwhile: a close can hold the gate while it waits for the write.
#[test]
fn a_write_that_keeps_a_room_open_does_not_wait_for_the_room() {
    let _serial = SERIAL.lock();
    let Stopped { root, let_go } = stopped();
    let writer = Arc::clone(&root);
    let (routed, _, written) = start(move || {
        writer.set(&GoNote {
            id: "n".into(),
            room: "r".into(),
            text: "n".into(),
        })
    });
    routed.recv_timeout(limit()).expect("a note is written");
    std::thread::sleep(REACHES);
    let closer = Arc::clone(&root);
    let (_, asked, closed) = start(move || {
        let room = GoRoom {
            id: "r".into(),
            project_id: "a".into(),
        };
        checked(&closer, MEventType::DEL, Arc::new(room))
    });
    asked.recv_timeout(limit()).expect("alice removes the room");
    std::thread::sleep(REACHES);
    let_go.send(()).expect("the room's thread");
    // The note came first or the close did, so it is written or refused.
    drop(through(&written, "the write of the note"));
    through(&closed, "the removal of the room").expect("alice may remove her room");
}

/// Room `r` of project `a` with the folder `kept`, and nothing on its way.
fn quiet(root: &MykoServerContext) {
    root.set(&GoProject { id: "a".into() }).expect("project");
    let room = GoRoom {
        id: "r".into(),
        project_id: "a".into(),
    };
    root.set(&room).expect("room");
    let folder = GoFolder {
        id: "kept".into(),
        project_id: "a".into(),
    };
    root.set(&folder).expect("folder");
    root.settle();
}

fn cue(id: &str) -> GoCue {
    GoCue {
        id: id.into(),
        room: "r".into(),
        folder_id: "kept".into(),
    }
}

/// Alice sets a routed row with three rows of the room under it and removes
/// it again. The rows under it are gone when the call is over.
fn a_cue_comes_and_goes(root: &MykoServerContext, id: &str) -> Result<(), PersistError> {
    checked(root, MEventType::SET, Arc::new(cue(id)))?;
    for nth in 0..3 {
        let book = GoBook {
            id: format!("{id}-{nth}").as_str().into(),
            room: "r".into(),
            cue_id: id.into(),
        };
        checked(root, MEventType::SET, Arc::new(book))?;
    }
    checked(root, MEventType::DEL, Arc::new(cue(id)))?;
    let room = root
        .partition(&PartitionKey::new("r"))
        .expect("the room is open");
    let books = room.registry.get_or_create(GoBook::ENTITY_NAME_STATIC);
    let left = books
        .keys_snapshot()
        .into_iter()
        .filter(|book| book.starts_with(id))
        .count();
    assert_eq!(left, 0, "the rows under a cue go with it");
    Ok(())
}

/// A routed row is applied by the queue of its room once the gate is given
/// back. What its removal derives there wants the gate, so the queue takes the
/// gate before the gate of the room.
#[test]
fn what_a_routed_row_takes_along_takes_the_gate_before_its_room() {
    let _serial = SERIAL.lock();
    let root = root();
    quiet(&root);
    a_cue_comes_and_goes(&root, "c").expect("alice may write her cue");
    root.settle();
}

/// The same beside two writers that hold the gate alone in the same room.
#[test]
fn a_routed_row_goes_with_what_is_under_it_beside_checked_writers() {
    let _serial = SERIAL.lock();
    let root = Arc::new(root());
    quiet(&root);
    let rounds = 200;
    let remover = Arc::clone(&root);
    let (_, _, removed) = start(move || {
        (0..rounds).try_for_each(|round| a_cue_comes_and_goes(&remover, &format!("c{round}")))
    });
    let writers: Vec<_> = ["w0", "w1"]
        .into_iter()
        .map(|id| {
            let writer = Arc::clone(&root);
            let (_, _, written) = start(move || {
                (0..rounds).try_for_each(|_| {
                    checked(&writer, MEventType::SET, Arc::new(scene(id, "kept")))
                })
            });
            written
        })
        .collect();
    through(&removed, "the removal of the cues").expect("alice may remove her cues");
    for written in &writers {
        through(written, "a checked write").expect("alice may write her scene");
    }
    root.settle();
}

/// A write that no check reads can derive one that a check reads. It takes
/// the gate before it is let into its room, and not when it derives.
#[test]
fn a_removal_in_a_room_takes_the_gate_before_what_it_derives_wants_it() {
    let _serial = SERIAL.lock();
    let root = root();
    quiet(&root);
    let note = GoNote {
        id: "n".into(),
        room: "r".into(),
        text: "n".into(),
    };
    root.set(&note).expect("note");
    let mark = GoMark {
        id: "m".into(),
        room: "r".into(),
        note_id: "n".into(),
        folder_id: "kept".into(),
    };
    root.set(&mark).expect("mark");
    root.settle();
    root.del(&note).expect("the note goes");
    root.settle();
}

/// The same with two threads: the removal is let into its room, and a close
/// of the room holds the gate and waits for every write that the room let in.
#[test]
fn a_write_that_derives_a_guarded_one_and_a_close_do_not_wait_for_each_other() {
    let _serial = SERIAL.lock();
    let root = Arc::new(root());
    quiet(&root);
    let room = GoRoom {
        id: "r".into(),
        project_id: "a".into(),
    };
    let note = GoNote {
        id: "n".into(),
        room: "r".into(),
        text: "n".into(),
    };
    root.set(&note).expect("note");
    let mark = GoMark {
        id: "m".into(),
        room: "r".into(),
        note_id: "n".into(),
        folder_id: "kept".into(),
    };
    root.set(&mark).expect("mark");
    root.settle();

    let (checks, checked_note) = mpsc::channel();
    let (let_go, goes_on) = mpsc::channel();
    let writer = Arc::clone(&root);
    let (_, _, removed) = start(move || {
        CHECKS.with(|hook| *hook.borrow_mut() = Some((checks, goes_on)));
        writer.del(&note)
    });
    checked_note
        .recv_timeout(limit())
        .expect("the note is let in");
    let closer = Arc::clone(&root);
    let (_, asked, closed) = start(move || checked(&closer, MEventType::DEL, Arc::new(room)));
    asked.recv_timeout(limit()).expect("alice removes the room");
    std::thread::sleep(REACHES);
    let_go.send(()).expect("the write of the note");
    through(&removed, "the removal of the note").expect("the note goes");
    through(&closed, "the removal of the room").expect("alice may remove her room");
}

/// A shared removal that no check reads can derive one that a check reads.
/// With a history every write takes the transaction gate, so this one takes
/// the access gate before it and not when it derives. An undo holds the
/// access gate alone and then wants the transaction gate.
#[test]
fn a_shared_removal_takes_the_gate_before_what_it_derives_wants_it() {
    let _serial = SERIAL.lock();
    let history = Arc::new(NoHistory(myko::hyphae::Cell::new(None)));
    let root = root_with(Some(history));
    quiet(&root);
    let tag = GoTag { id: "t".into() };
    root.set(&tag).expect("tag");
    let bin = GoBin {
        id: "b".into(),
        project_id: "a".into(),
        tag_id: "t".into(),
    };
    root.set(&bin).expect("bin");
    root.del(&tag).expect("the tag goes");
    let bins = root.registry.get_or_create(GoBin::ENTITY_NAME_STATIC);
    assert!(
        bins.get_value(&Arc::from("b")).is_none(),
        "the bin went too"
    );
    root.settle();
}

/// A routed row is admitted under the gate and applied by its room after the
/// gate is given back. Its event is written by then, so a check that gets the
/// gate in between reads the row as it was admitted.
#[test]
fn a_check_reads_a_routed_row_as_it_was_admitted() {
    let _serial = SERIAL.lock();
    let root = Arc::new(root());
    quiet(&root);
    root.set(&GoProject { id: "b".into() }).expect("project");
    let foreign = GoFolder {
        id: "foreign".into(),
        project_id: "b".into(),
    };
    root.set(&foreign).expect("folder");
    root.set(&cue("c")).expect("cue");
    root.settle();

    let (checks, checked_cue) = mpsc::channel();
    let (let_go, goes_on) = mpsc::channel();
    let mover = Arc::clone(&root);
    let (_, _, moved) = start(move || {
        CHECKS.with(|hook| *hook.borrow_mut() = Some((checks, goes_on)));
        mover.set(&GoCue {
            id: "c".into(),
            room: "r".into(),
            folder_id: "foreign".into(),
        })
    });
    checked_cue
        .recv_timeout(limit())
        .expect("the move holds the gate");
    let writer = Arc::clone(&root);
    let (routed, _, written) = start(move || {
        let book = GoBook {
            id: "b".into(),
            room: "r".into(),
            cue_id: "c".into(),
        };
        checked(&writer, MEventType::SET, Arc::new(book))
    });
    routed.recv_timeout(limit()).expect("alice writes");
    std::thread::sleep(REACHES);
    let_go.send(()).expect("the move");
    through(&moved, "the move of the cue").expect("the cue moves");
    let written = through(&written, "the write under the cue");
    assert!(
        written.is_err(),
        "the cue left the folder of alice before she wrote under it"
    );
    root.settle();
}
