//! A disk that hangs. Nobody is told what a kill can take back, nobody else
//! stops, and all that says so says the same.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use common::{
    caller::Caller,
    held::{LIMIT, Release, note, open},
    note::DeleteStoreNotes,
};
use myko::server::{NotStored, Operation};
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, Credentials, Principal, PrincipalKind,
};
use myko_node_store::{FLUSH_TIMEOUT_ENV, StoreOptions};
use myko_permissions::{
    CredentialScopeMode, MemoryPermissionStorage, OperatorPrincipal, PermissionAuthenticator,
    PermissionPrincipalKind, Permissions, bootstrap,
};
use myko_server::{DurableStore as _, MykoServer};

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(300);

/// A command that found nothing to delete says so only once nothing can bring
/// the row back.
#[test]
fn a_delete_that_is_tried_again_while_the_disk_hangs_does_not_say_that_it_is_done() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(1)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hangs-delete", options);
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let server = MykoServer::builder()
        .with_bind_addr(address)
        .with_store(store.clone())
        .build();
    store.persister().persist(note("n0")).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.spawn(async move { server.run().await });
    let caller = Caller::connect(address);
    let delete = DeleteStoreNotes {
        ids: vec!["n0".into()],
    };
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    for _ in 0..2 {
        let error = caller.call(&delete)(LIMIT).unwrap().unwrap_err();
        assert!(error.contains("not known to be on the disk"), "{error}");
        assert_eq!(control.ids(), ["n0"], "a kill now brings the row back");
    }
    drop(release);
    assert_eq!(caller.call(&delete)(LIMIT), Some(Ok(())));
    assert_eq!(control.ids(), ["n0", "n0"]);
    store.close().unwrap();
    runtime.shutdown_background();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// Says that whoever asks is the user their token names.
struct Named;

impl Authenticator for Named {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<AuthenticatedIdentity, AuthError>> + Send + '_>,
    > {
        Box::pin(async move {
            Ok(AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: "test".into(),
                    subject: credentials.bearer.unwrap_or_default(),
                    kind: PrincipalKind::User,
                },
                client_id: None,
                scopes: vec![],
                delegation: vec![],
                claims: serde_json::Value::Null,
                expires_at: SystemTime::now() + Duration::from_mins(5),
            })
        })
    }

    fn validate_identity(&self, _: &AuthenticatedIdentity) -> Result<(), AuthError> {
        Ok(())
    }
}

#[test]
fn users_who_sign_in_while_the_disk_hangs_wait_and_stop_nobody_else() {
    let (store, control, path) = open("hangs-sign-in", StoreOptions::default());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let permissions = Permissions::from_entities(CredentialScopeMode::LocalGrants);
    permissions.attach(Arc::new(server.ctx())).unwrap();
    let seed = MemoryPermissionStorage::new();
    let admin = OperatorPrincipal {
        issuer: "test".into(),
        subject: "admin".into(),
        kind: PermissionPrincipalKind::User,
        name: "admin".into(),
    };
    bootstrap(&seed, admin, "test", "first administrator").unwrap();
    assert!(permissions.import_from(&seed).unwrap());
    let signs_in = Arc::new(
        PermissionAuthenticator::new(Arc::new(Named), permissions.clone()).with_user_discovery(),
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let beats = Arc::new(AtomicU64::new(0));
    let beating = Arc::clone(&beats);
    runtime.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            beating.fetch_add(1, Ordering::Relaxed);
        }
    });
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let (told, answers) = flume::unbounded();
    let sign_in = |name: &str| {
        let (signs_in, told, name) = (Arc::clone(&signs_in), told.clone(), name.to_owned());
        runtime.spawn(async move {
            let credentials = Credentials {
                bearer: Some(name.clone()),
                ..Credentials::default()
            };
            let answer = signs_in.authenticate(credentials).await;
            told.send((name, answer.is_ok())).unwrap();
        });
    };
    for name in ["n1", "n2", "n3", "n4"] {
        sign_in(name);
    }
    assert!(answers.recv_timeout(Duration::from_secs(2)).is_err());
    // Whoever is known already, and whose record is on the disk, needs no
    // record. What they may do can rest on one that is not, so they wait too.
    sign_in("admin");
    assert!(answers.recv_timeout(QUIET).is_err());
    // The permissions answer everybody else.
    let reads = common::held::spawn(move || permissions.snapshot().map(|found| found.is_some()));
    assert_eq!(reads.recv_timeout(LIMIT).unwrap(), Ok(true));
    let before = beats.load(Ordering::Relaxed);
    std::thread::sleep(QUIET);
    assert!(beats.load(Ordering::Relaxed) > before, "the server stopped");
    drop(release);
    let mut signed_in: Vec<_> = (0..5)
        .map(|_| answers.recv_timeout(LIMIT).unwrap())
        .collect();
    signed_in.sort();
    let names = ["admin", "n1", "n2", "n3", "n4"];
    assert_eq!(signed_in, names.map(|name| (name.to_owned(), true)));
    runtime.shutdown_background();
    drop(server);
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// The first command that meets a disk that hangs has nobody behind it who
/// would show that something waits.
#[test]
fn one_command_on_a_disk_that_hangs_has_the_health_and_its_error_say_so() {
    let limit = Duration::from_millis(600);
    let options = StoreOptions {
        flush_limit: Some(limit),
        stall_limit: Some(limit),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hangs-one", options);
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| persister.persist(note("n1")).unwrap());
    let answer = unstored.wait();
    let failure = store.status().failure;
    let Err(NotStored::Unknown(why)) = answer else {
        panic!("{answer:?}");
    };
    assert!(why.contains(FLUSH_TIMEOUT_ENV), "{why}");
    assert!(why.contains("nothing reached the disk"), "{why}");
    assert!(!why.contains("another command"), "{why}");
    assert!(failure.is_some(), "the health says that all is well");
    assert!(persister.health().stalled().is_some());
    drop(release);
    store.flush().unwrap();
    assert_eq!(store.status().failure, None);
    store.close().unwrap();
    drop((store, persister));
    std::fs::remove_dir_all(&path).unwrap();
}
