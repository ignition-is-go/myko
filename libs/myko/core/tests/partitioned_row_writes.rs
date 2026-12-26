//! A row-checked write to a partitioned row is atomic with the shared writes
//! that change the row's ancestry: a check and the write's admission are one
//! step, so a concurrent move cannot slip between them.

#![allow(clippy::expect_used, clippy::panic)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

pub use myko::*;
use myko::{
    auth::{
        Access, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
        Capability, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef, RoleKey,
        SubjectRef, Who,
    },
    prelude::{AnyItem, Eventable, MEvent, MEventType},
    server::{
        HandlerRegistry, MutationValidatorRegistration, MykoServerContext, MykoServerRuntime,
        PartitionSchema, PersistError, ProposedState, RelationshipManager, WriteAuthority,
        persister::PersisterRouter,
    },
    store::StoreRegistry,
};
use parking_lot::Mutex;
use uuid::Uuid;

pub mod project {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct PrwProject {
        pub name: String,
    }
}
pub mod folder {
    use super::project::{PrwProject, PrwProjectId};
    use myko::prelude::*;
    /// Shared. Moving a folder moves every scene in it.
    #[myko_item]
    pub struct PrwFolder {
        #[belongs_to(PrwProject)]
        pub project_id: PrwProjectId,
    }
}
pub mod room {
    use myko::prelude::*;
    /// Shared. Setting a room opens the partition named by its id.
    #[myko_item]
    pub struct PrwRoom {}
}
pub mod scene {
    use std::sync::Arc;

    use super::folder::{PrwFolder, PrwFolderId};
    use myko::prelude::*;
    /// Partitioned by its room, secured through its shared folder.
    #[myko_item]
    pub struct PrwScene {
        #[myko_partition_key]
        pub room: Arc<str>,
        #[belongs_to(PrwFolder)]
        pub folder_id: PrwFolderId,
        pub name: String,
    }
}
use folder::PrwFolder;
use project::PrwProject;
use room::PrwRoom;
use scene::PrwScene;

/// Holds alice's scene write between its row check and its admission.
struct Pause {
    armed: AtomicBool,
    checked: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<Option<mpsc::Receiver<()>>>,
}

static PAUSE: Pause = Pause {
    armed: AtomicBool::new(false),
    checked: Mutex::new(None),
    release: Mutex::new(None),
};

#[allow(clippy::unnecessary_wraps, reason = "the validator signature")]
fn pause_after_check(_: &ProposedState<'_>, _: bool) -> Result<(), String> {
    if PAUSE.armed.swap(false, Ordering::SeqCst) {
        let checked = PAUSE.checked.lock().take();
        if let Some(checked) = checked {
            checked.send(()).expect("test waits for the check");
        }
        let release = PAUSE.release.lock().take().expect("release channel");
        release.recv().expect("test releases the write");
    }
    Ok(())
}

myko::inventory::submit! {
    MutationValidatorRegistration {
        validate_reversal_deletes: false,
        entity_types: &[PrwScene::ENTITY_NAME_STATIC],
        validate: pause_after_check,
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
        let subject = identity?.principal.subject.clone();
        let editor = RoleKey("editor".into());
        let allow = [
            PrwProject::ENTITY_NAME_STATIC,
            PrwFolder::ENTITY_NAME_STATIC,
            PrwScene::ENTITY_NAME_STATIC,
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
                    entity_type: PrwProject::ENTITY_NAME_STATIC,
                    id: "a".into(),
                },
                SubjectRef::Principal(subject.into()),
                Capability::new(allow),
            )],
        ))
    }
}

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

fn unpartitioned() -> MykoServerContext {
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
}

fn root() -> MykoServerContext {
    unpartitioned().with_partitions(PartitionSchema::new().lifecycle::<PrwRoom>())
}

fn scene(name: &str) -> Arc<dyn AnyItem> {
    Arc::new(PrwScene {
        id: "s".into(),
        room: "r".into(),
        folder_id: "f".into(),
        name: name.into(),
    })
}

#[test]
fn a_shared_move_never_lands_between_a_partitioned_rows_check_and_its_write() {
    move_during_a_checked_write(MykoServerContext::set);
}

#[test]
fn a_move_by_another_node_waits_for_the_check_as_well() {
    move_during_a_checked_write(|root, folder| {
        let row = MEvent::from_item(folder, MEventType::SET, "another-node");
        root.peer_rows().show(&[row], |_, _| false).map(|_| ())
    });
}

fn move_during_a_checked_write(
    write: fn(&MykoServerContext, &PrwFolder) -> Result<(), PersistError>,
) {
    static SERIAL: Mutex<()> = Mutex::new(());
    let _serial = SERIAL.lock();
    let root = Arc::new(root());
    drop(root.peer_rows());
    for id in ["a", "b"] {
        root.set(&PrwProject {
            id: id.into(),
            name: id.into(),
        })
        .expect("project");
    }
    root.set(&PrwRoom { id: "r".into() }).expect("room");
    root.set(&PrwFolder {
        id: "f".into(),
        project_id: "a".into(),
    })
    .expect("folder in a");
    root.apply_item_event_batch_as(&alice(), vec![(MEventType::SET, scene("first"))])
        .expect("alice writes her scene in a");
    root.settle();

    let (checked_tx, checked) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    *PAUSE.checked.lock() = Some(checked_tx);
    *PAUSE.release.lock() = Some(release_rx);
    PAUSE.armed.store(true, Ordering::SeqCst);

    let written = Arc::new(AtomicBool::new(false));
    let writer = {
        let root = Arc::clone(&root);
        let written = Arc::clone(&written);
        std::thread::spawn(move || {
            let result =
                root.apply_item_event_batch_as(&alice(), vec![(MEventType::SET, scene("second"))]);
            written.store(true, Ordering::SeqCst);
            result
        })
    };
    checked
        .recv_timeout(Duration::from_secs(10))
        .expect("alice's write passed its row check");

    let mover = {
        let root = Arc::clone(&root);
        let written = Arc::clone(&written);
        std::thread::spawn(move || {
            let moved = PrwFolder {
                id: "f".into(),
                project_id: "b".into(),
            };
            write(&root, &moved).expect("system moves the folder to b");
            written.load(Ordering::SeqCst)
        })
    };
    let asked = Instant::now();
    while !mover.is_finished() && asked.elapsed() < Duration::from_millis(500) {
        std::thread::yield_now();
    }
    release.send(()).expect("release alice's write");

    writer
        .join()
        .expect("writer thread")
        .expect("alice's write was checked in a");
    assert!(
        mover.join().expect("mover thread"),
        "the move to b waited for alice's checked write, so it never landed in b"
    );
}

#[test]
fn exports_check_the_caller_and_refuse_a_root_only_view_of_partition_data() {
    use myko::{
        hyphae::{Gettable, Materialize},
        report::{ExportEntityTree, ReportContext, ReportHandler},
        request::{RequestCacheScope, RequestContext},
    };
    let server = Arc::new(root());
    for id in ["a", "b"] {
        server
            .set(&PrwProject {
                id: id.into(),
                name: id.into(),
            })
            .expect("project");
    }
    let WriteAuthority::Caller(session) = alice() else {
        panic!("external authority")
    };
    let request = RequestContext::from_client("export".into(), "client".into(), server.host_id)
        .with_auth(Some(session));
    let context = ReportContext::new(Arc::new(request), server);
    let export = |id: &str| ExportEntityTree {
        root_type: PrwProject::ENTITY_NAME_STATIC.into(),
        root_id: id.into(),
        as_of: None,
    };
    assert_eq!(
        ExportEntityTree::request_cache_scope(),
        RequestCacheScope::PerClient
    );
    let refused = export("a")
        .try_export(&context, &[])
        .expect_err("partition data unavailable");
    assert!(
        refused.to_string().contains("requires a partition"),
        "{refused}"
    );

    let plain = Arc::new(unpartitioned());
    for id in ["a", "b"] {
        plain
            .set(&PrwProject {
                id: id.into(),
                name: id.into(),
            })
            .expect("project");
    }
    plain
        .set(&PrwFolder {
            id: "f".into(),
            project_id: "a".into(),
        })
        .expect("folder");
    let context = ReportContext::new(context.req, plain.clone());
    assert_eq!(
        export("a")
            .try_export(&context, &[])
            .expect("readable tree")
            .len(),
        2
    );
    let error = |id: &str| {
        export(id)
            .try_export(&context, &[])
            .expect_err("unavailable")
            .to_string()
    };
    assert_eq!(error("b"), error("absent"));
    let denied = export("b").compute(context).materialize().get();
    assert!(denied.entities.is_empty());
    let internal = ReportContext::new(plain.new_server_transaction(), plain);
    assert_eq!(
        export("b")
            .try_export(&internal, &[])
            .expect("internal")
            .len(),
        1
    );
    let historical = ExportEntityTree {
        as_of: Some("2024-01-01T00:00:00Z".into()),
        ..export("a")
    };
    assert!(historical.try_export(&internal, &[]).is_err());
}
