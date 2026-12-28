//! A write into a partition, the thread of that partition and a holder of the
//! access gate never wait for each other.
//!
//! Each case stops the thread of a partition with a job of its own, queues
//! behind it what a shared removal derives there, and then starts the writers
//! that used to end in a ring of waits. A case that is not through by its time
//! limit fails. Its threads are left as they are.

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
        HandlerRegistry, MykoServerContext, MykoServerRuntime, PartitionKey, PartitionSchema,
        PersistError, RelationshipManager, WriteAuthority, persister::PersisterRouter,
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
use cue::GoCue;
use folder::GoFolder;
use note::GoNote;
use project::GoProject;
use room::GoRoom;
use scene::GoScene;

thread_local! {
    /// Told once when this thread asks which room a row goes to.
    static ROUTES: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
    /// Told once when this thread asks what its caller may write.
    static ASKS: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
}

fn tell(hook: &'static std::thread::LocalKey<RefCell<Option<mpsc::Sender<()>>>>) {
    if let Some(told) = hook.with(|hook| hook.borrow_mut().take()) {
        told.send(()).expect("the test listens");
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
            history_replay: None,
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
        .unwrap_or_else(|_| panic!("{who} waits for ever"))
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
