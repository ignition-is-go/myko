//! Who may do what, while the disk hangs: signing in, and a permission that
//! was just given or taken.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    net::TcpListener,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use common::{
    caller::Caller,
    held::{Control, LIMIT, Release, open},
    note::DeleteStoreNotes,
};
use myko::{
    command::{CommandContext, CommandHandler as _},
    request::RequestContext,
    server::Operation,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, Authenticator, Credentials, Principal,
    PrincipalKind, ScopedAuthorizer,
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, CredentialScopeMode, MemoryPermissionStorage,
    OperatorPrincipal, PermissionAuthenticator, PermissionAuthorityId, PermissionChange,
    PermissionGrantee, PermissionPrincipal, PermissionPrincipalKind, PermissionRoleBinding,
    Permissions, bootstrap,
};
use myko_server::MykoServer;

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(300);

/// Says that whoever asks is the user their token names.
struct Named;

impl Authenticator for Named {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<AuthenticatedIdentity, AuthError>> + Send + '_>>
    {
        Box::pin(async move { Ok(identity(&credentials.bearer.unwrap_or_default())) })
    }

    fn validate_identity(&self, _: &AuthenticatedIdentity) -> Result<(), AuthError> {
        Ok(())
    }
}

fn identity(name: &str) -> AuthenticatedIdentity {
    AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "test".into(),
            subject: name.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: serde_json::Value::Null,
        expires_at: SystemTime::now() + Duration::from_mins(5),
    }
}

/// A server whose permissions are rows of its store. "admin" may do all.
struct Hosted {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: PathBuf,
    server: MykoServer,
    permissions: Permissions,
    address: std::net::SocketAddr,
}

impl Hosted {
    fn open(name: &str) -> Self {
        let (store, control, path) = open(name, StoreOptions::default());
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let permissions = Permissions::from_entities(CredentialScopeMode::LocalGrants);
        let provider = permissions
            .auth_provider(Arc::new(Named))
            .with_live_permissions()
            .build();
        let server = MykoServer::builder()
            .with_bind_addr(address)
            .with_store(store.clone())
            .with_auth_provider(Arc::new(provider))
            .build();
        server.load_store().unwrap();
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
        // The policy is a cell. When another test of this process has its wave
        // running, that one brings the cell up to date, a moment later.
        let deadline = std::time::Instant::now() + LIMIT;
        while permissions.snapshot().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "no policy");
            std::thread::sleep(Duration::from_millis(1));
        }
        Self {
            store,
            control,
            path,
            server,
            permissions,
            address,
        }
    }
}

#[test]
fn users_who_sign_in_while_the_disk_hangs_wait_and_stop_nobody_else() {
    let Hosted {
        store,
        control,
        path,
        server,
        permissions,
        ..
    } = Hosted::open("hangs-sign-in");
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
    let enter = |name: &str| {
        let (signs_in, told, name) = (Arc::clone(&signs_in), told.clone(), name.to_owned());
        runtime.spawn(async move {
            let credentials = Credentials {
                bearer: Some(name.clone()),
            };
            let answer = signs_in.authenticate(credentials).await;
            told.send((name, answer.is_ok())).unwrap();
        });
    };
    for name in ["n1", "n2", "n3", "n4"] {
        enter(name);
    }
    assert!(answers.recv_timeout(Duration::from_secs(2)).is_err());
    // Whoever is known already, and whose record is on the disk, needs no
    // record. What they may do can rest on one that is not, so they wait too.
    enter("admin");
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

/// A caller may do something because of a permission that a kill takes back,
/// and may not because of one that a kill gives back.
#[test]
fn an_answer_that_rests_on_a_permission_just_given_or_taken_waits_for_it() {
    let Hosted {
        store,
        control,
        path,
        server,
        permissions,
        address,
    } = Hosted::open("hangs-permission");
    let context = Arc::new(server.ctx());
    // The administrator makes a change, and nobody waits for its answer.
    let administer = |change| {
        let authorizer = Arc::new(ScopedAuthorizer::new(Arc::new(permissions.clone())));
        let request = RequestContext::from_client("tx".into(), "client".into(), context.host_id)
            .with_auth(Some(AuthSession::new(identity("admin"), authorizer)));
        let change = ApplyPermissionChanges {
            expected_revision: permissions.snapshot().unwrap().unwrap().authority.revision,
            changes: vec![change],
            reason: "test".into(),
        };
        let command = CommandContext::new(
            "ApplyPermissionChanges".into(),
            Arc::new(request),
            context.clone(),
        );
        let (changed, _) = Operation::run(|| change.execute(command));
        changed.unwrap();
    };
    administer(PermissionChange::UpsertPrincipal(PermissionPrincipal {
        email: None,
        id: "u1".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        issuer: "test".into(),
        subject: "u1".into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: "u1".into(),
    }));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.spawn(async move { server.run().await });
    let caller = Caller::connect_as(address, Some("u1"));
    let ask = || {
        caller.call(&DeleteStoreNotes {
            ids: vec!["nothing".into()],
        })
    };
    let hold = |hold| control.set(|disk| disk.hold = hold);
    // With an answer the row of the connection is written too.
    assert!(ask()(LIMIT).unwrap().is_err());
    store.flush().unwrap();

    let release = Release(Arc::clone(&control));
    hold(true);
    assert!(ask()(LIMIT).unwrap().is_err(), "nothing waits");
    let binding = PermissionRoleBinding {
        id: "b1".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        role_id: "superadmin".into(),
        grantee: PermissionGrantee::Principal("u1".into()),
    };
    administer(PermissionChange::UpsertRoleBinding(binding));
    let given = ask();
    assert_eq!(given(QUIET), None);
    hold(false);
    assert_eq!(given(LIMIT), Some(Ok(())));
    store.flush().unwrap();

    hold(true);
    assert_eq!(ask()(LIMIT), Some(Ok(())), "nothing waits");
    administer(PermissionChange::DeleteRoleBinding("b1".into()));
    let taken = ask();
    assert_eq!(taken(QUIET), None);
    drop(release);
    let error = taken(LIMIT).unwrap().unwrap_err();
    assert!(!error.contains("the disk"), "{error}");
    store.close().unwrap();
    runtime.shutdown_background();
    drop((store, context, permissions));
    std::fs::remove_dir_all(&path).unwrap();
}
