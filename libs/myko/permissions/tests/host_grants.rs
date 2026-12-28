//! Host-side grant writes: one subject's scopes on one row, set exactly.
//! Origin: PULS-29 part myko-host-grants, from PULS-16's lab prototype.
#![allow(clippy::panic_in_result_fn, clippy::indexing_slicing)]

use std::{
    sync::{Arc, Mutex, PoisonError, mpsc},
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    core::capability::EventPublishing,
    request::RequestContext,
    server::{
        MykoServerContext, NotStored, Operation, OperationId, PersistError, Persister,
        StoresOperations, WhenStored,
    },
    wire::MEvent,
};
use myko_auth::{
    AuthSession, AuthenticatedIdentity, Principal, PrincipalKind, RoleKey, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, ApplyPermissionGrantChanges, CredentialScopeMode,
    HostGrantSubject, HostGrantUser, MemoryPermissionStorage, OperatorPrincipal,
    PermissionAuditActor, PermissionAuthorityId, PermissionChange, PermissionError,
    PermissionGrant, PermissionGrantChange, PermissionGrantSubject, PermissionPrincipal,
    PermissionPrincipalId, PermissionPrincipalKind, PermissionResource, PermissionSnapshot,
    PermissionStorage, Permissions, bootstrap, derived_principal_id, replace_as_operator,
};
use myko_server::MykoServer;
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod folder {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item(securable)]
    pub struct HgFolder {
        pub name: String,
    }
}
use folder::HgFolder;

const ISSUER: &str = "fixture";
const REASON: &str = "creator grant";

struct Fixture {
    _server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    permissions: Arc<Permissions>,
    authorizer: Arc<ScopedAuthorizer>,
}

fn identity(subject: &str) -> AuthenticatedIdentity {
    AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: ISSUER.into(),
            subject: subject.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(5))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}

fn recorded(subject: &str, id: &str) -> PermissionPrincipal {
    PermissionPrincipal {
        email: None,
        id: id.into(),
        authority_id: authority(),
        issuer: ISSUER.into(),
        subject: subject.into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: subject.into(),
    }
}

fn bootstrapped_seed() -> TestResult<MemoryPermissionStorage> {
    let seed = MemoryPermissionStorage::new();
    bootstrap(
        &seed,
        OperatorPrincipal {
            issuer: ISSUER.into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "admin".into(),
        },
        "fixture-operator",
        "first administrator",
    )?;
    Ok(seed)
}

fn fixture_from(seed: &MemoryPermissionStorage) -> TestResult<Fixture> {
    let server = Arc::new(MykoServer::builder().build());
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
    permissions.attach(context.clone())?;
    assert!(permissions.import_from(seed)?);
    let authorizer = Arc::new(ScopedAuthorizer::new(permissions.clone()));
    Ok(Fixture {
        _server: server,
        context,
        permissions,
        authorizer,
    })
}

fn fixture() -> TestResult<Fixture> {
    let f = fixture_from(&bootstrapped_seed()?)?;
    apply(
        &f,
        vec![PermissionChange::UpsertPrincipal(recorded(
            "maker", "maker",
        ))],
    )?;
    Ok(f)
}

fn caller(f: &Fixture, subject: &str, command: &str) -> CommandContext {
    let session = AuthSession::new(identity(subject), f.authorizer.clone());
    let request =
        RequestContext::from_client("hg-tx".into(), "hg-client".into(), f.context.host_id)
            .with_auth(Some(session));
    CommandContext::new(command.into(), Arc::new(request), f.context.clone())
}

fn revision(f: &Fixture) -> u64 {
    f.permissions
        .snapshot()
        .ok()
        .flatten()
        .map_or(0, |snapshot| snapshot.authority.revision)
}

fn document(f: &Fixture) -> TestResult<myko_permissions::PermissionDocument> {
    Ok(f.permissions
        .snapshot()?
        .ok_or("no policy")?
        .document
        .clone())
}

fn apply(f: &Fixture, changes: Vec<PermissionChange>) -> TestResult {
    ApplyPermissionChanges {
        expected_revision: revision(f),
        changes,
        reason: "fixture".into(),
    }
    .execute(caller(f, "admin", "ApplyPermissionChanges"))
    .map_err(|error| std::io::Error::other(error.message))?;
    Ok(())
}

fn admin_grants(f: &Fixture, grants: Vec<PermissionGrant>) -> Result<u64, String> {
    ApplyPermissionGrantChanges {
        expected_revision: revision(f),
        changes: grants
            .into_iter()
            .map(PermissionGrantChange::Upsert)
            .collect(),
        reason: "fixture".into(),
    }
    .execute(caller(f, "admin", "ApplyPermissionGrantChanges"))
    .map(|result| result.revision)
    .map_err(|error| error.message)
}

fn row(id: &str) -> PermissionResource {
    PermissionResource {
        entity_type: "HgFolder".into(),
        id: id.into(),
    }
}

fn principal_grant(id: &str, row_id: &str, principal: &str, allow: &[&str]) -> PermissionGrant {
    PermissionGrant {
        id: id.into(),
        authority_id: authority(),
        resource: row(row_id),
        subject: PermissionGrantSubject::Principal(PermissionPrincipalId::from(principal)),
        allow: scopes(allow),
    }
}

fn scopes(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

fn read_write() -> Vec<String> {
    scopes(&["HgFolder:read", "HgFolder:write"])
}

fn user(subject: &str) -> HostGrantSubject {
    HostGrantSubject::User(HostGrantUser {
        issuer: ISSUER.into(),
        subject: subject.into(),
        email: None,
        name: None,
    })
}

fn folder(id: &str) -> HgFolder {
    HgFolder {
        id: id.into(),
        name: id.into(),
    }
}

fn grant_host(
    f: &Fixture,
    row_id: &str,
    subject: &HostGrantSubject,
    allow: &[String],
) -> Result<myko_permissions::PermissionChangeResult, PermissionError> {
    f.permissions
        .set_grant_as_host(&row(row_id), subject, allow, REASON)
}

fn can_create(f: &Fixture, subject: &str, id: &str) -> bool {
    caller(f, subject, "CreateFolder")
        .emit_set(&folder(id))
        .is_ok()
}

#[test]
fn h1_a_host_grant_lets_its_user_create_that_row_and_no_other() -> TestResult {
    let f = fixture()?;
    grant_host(&f, "n1", &user("maker"), &read_write())?;
    assert!(can_create(&f, "maker", "n1"));
    assert!(!can_create(&f, "maker", "n2"));
    let snapshot = f.permissions.snapshot()?.ok_or("no policy")?;
    assert_eq!(
        snapshot.authority.actor,
        PermissionAuditActor::Operator {
            identity: "host: creator grant".into()
        }
    );
    assert_eq!(snapshot.authority.reason, REASON);
    Ok(())
}

#[test]
fn h2_a_repeated_call_writes_nothing() -> TestResult {
    let f = fixture()?;
    let first = grant_host(&f, "n1", &user("maker"), &read_write())?;
    let again = grant_host(&f, "n1", &user("maker"), &read_write())?;
    let reordered = grant_host(
        &f,
        "n1",
        &user("maker"),
        &scopes(&["HgFolder:write", "HgFolder:read", "HgFolder:write"]),
    )?;
    assert_eq!(first, again);
    assert_eq!(first, reordered);
    assert_eq!(revision(&f), first.revision);
    assert_eq!(f.permissions.grants_on(&row("n1"))?.len(), 1);
    Ok(())
}

#[test]
fn h3_an_existing_grant_keeps_its_id_and_is_set_to_exactly_the_given_scopes() -> TestResult {
    // An operator write stores the grant id it is given, as a policy written
    // before grant ids were derived from row and subject holds it.
    let seed = bootstrapped_seed()?;
    let current = seed.load()?.ok_or("no policy")?;
    let mut document = current.document.clone();
    document.principals.push(recorded("maker", "maker"));
    document.grants.push(principal_grant(
        "admin-chosen",
        "n3",
        "maker",
        &["HgFolder:read"],
    ));
    replace_as_operator(
        &seed,
        current.authority.revision,
        document,
        "fixture-operator",
        "grant chosen before derived ids",
        false,
    )?;
    let f = fixture_from(&seed)?;
    grant_host(&f, "n3", &user("maker"), &read_write())?;
    let widened = f.permissions.grants_on(&row("n3"))?;
    assert_eq!(widened.len(), 1);
    assert_eq!(widened[0].id.to_string(), "admin-chosen");
    assert_eq!(widened[0].allow, read_write());
    grant_host(&f, "n3", &user("maker"), &scopes(&["HgFolder:read"]))?;
    let narrowed = f.permissions.grants_on(&row("n3"))?;
    assert_eq!(narrowed[0].id.to_string(), "admin-chosen");
    assert_eq!(narrowed[0].allow, scopes(&["HgFolder:read"]));
    assert!(!can_create(&f, "maker", "n3"));
    Ok(())
}

#[test]
fn h4_a_create_lost_after_the_grant_is_completed_by_a_retry() -> TestResult {
    let f = fixture()?;
    let first = grant_host(&f, "n4", &user("maker"), &read_write())?;
    // The row write is lost here; the host repeats both steps.
    let retry = grant_host(&f, "n4", &user("maker"), &read_write())?;
    assert_eq!(retry, first);
    assert!(can_create(&f, "maker", "n4"));
    assert_eq!(f.permissions.grants_on(&row("n4"))?.len(), 1);
    Ok(())
}

#[test]
fn h5_input_a_caller_edit_would_refuse_is_refused_and_changes_nothing() -> TestResult {
    let f = fixture()?;
    let before = revision(&f);
    let ghost = grant_host(
        &f,
        "n5",
        &HostGrantSubject::Principal(PermissionPrincipalId::from("ghost")),
        &read_write(),
    );
    let role = grant_host(
        &f,
        "n5",
        &HostGrantSubject::Role("nobody".into()),
        &read_write(),
    );
    let unknown = grant_host(&f, "n5", &user("maker"), &scopes(&["NoSuchType:read"]));
    let blank = grant_host(&f, "", &user("maker"), &read_write());
    assert!(
        matches!(ghost, Err(PermissionError::Invalid(_))),
        "{ghost:?}"
    );
    assert!(matches!(role, Err(PermissionError::Invalid(_))), "{role:?}");
    assert_eq!(
        unknown,
        Err(PermissionError::Invalid(
            "unknown permission scope: NoSuchType:read".into()
        ))
    );
    assert!(
        matches!(blank, Err(PermissionError::Invalid(_))),
        "{blank:?}"
    );
    let blank_reason =
        f.permissions
            .set_grant_as_host(&row("n5"), &user("maker"), &read_write(), "  ");
    assert!(matches!(blank_reason, Err(PermissionError::Invalid(_))));
    assert_eq!(revision(&f), before);
    Ok(())
}

const PAST_OLD_CAP: usize = 12_000;

fn many_grants(count: usize) -> Vec<PermissionGrant> {
    (0..count)
        .map(|n| {
            principal_grant(
                &format!("g{n}"),
                &format!("f{n}"),
                "maker",
                &["HgFolder:read", "HgFolder:write"],
            )
        })
        .collect()
}

#[test]
fn h5_a_batch_past_ten_thousand_grants_applies_and_authorizes() -> TestResult {
    let f = fixture()?;
    let before = revision(&f);
    let started = std::time::Instant::now();
    let applied = admin_grants(&f, many_grants(PAST_OLD_CAP))?;
    eprintln!(
        "h5: {PAST_OLD_CAP}-grant batch applied in {:?}",
        started.elapsed()
    );
    assert_eq!(applied, before + 1);
    assert!(document(&f)?.grants.len() >= PAST_OLD_CAP);
    let started = std::time::Instant::now();
    grant_host(&f, "one-more", &user("maker"), &read_write())?;
    eprintln!(
        "h5: host grant on a {PAST_OLD_CAP}-grant policy in {:?}",
        started.elapsed()
    );
    let started = std::time::Instant::now();
    assert!(can_create(&f, "maker", &format!("f{}", PAST_OLD_CAP - 1)));
    assert!(can_create(&f, "maker", "one-more"));
    assert!(!can_create(&f, "maker", "ungranted"));
    eprintln!("h5: three access checks in {:?}", started.elapsed());
    Ok(())
}

#[test]
fn h5b_a_stored_policy_past_ten_thousand_records_loads_from_entities() -> TestResult {
    let seed = bootstrapped_seed()?;
    let mut next = seed.load()?.ok_or("no seed policy")?;
    let stored = next.authority.revision;
    next.document.principals.push(recorded("maker", "maker"));
    next.document.grants.extend(many_grants(PAST_OLD_CAP));
    next.authority.revision += 1;
    seed.compare_and_swap(Some(stored), &next)?;
    let started = std::time::Instant::now();
    let f = fixture_from(&seed)?;
    eprintln!(
        "h5b: {PAST_OLD_CAP}-grant policy imported and loaded in {:?}",
        started.elapsed()
    );
    assert!(document(&f)?.grants.len() >= PAST_OLD_CAP);
    assert!(can_create(&f, "maker", "f0"));
    assert!(!can_create(&f, "maker", "ungranted"));
    Ok(())
}

#[test]
fn h6_concurrent_host_grants_all_land() -> TestResult {
    let f = fixture()?;
    std::thread::scope(|scope| {
        for n in 0..8 {
            let permissions = f.permissions.clone();
            scope.spawn(move || {
                permissions
                    .set_grant_as_host(
                        &row(&format!("c{n}")),
                        &user("maker"),
                        &read_write(),
                        REASON,
                    )
                    .map(|_| ())
            });
        }
    });
    for n in 0..8 {
        assert_eq!(
            f.permissions.grants_on(&row(&format!("c{n}")))?.len(),
            1,
            "row c{n}"
        );
    }
    Ok(())
}

#[test]
fn h7_the_stored_grant_id_is_stable_and_distinct_per_row_and_subject() -> TestResult {
    let f = fixture()?;
    let maker = PermissionGrantSubject::Principal(PermissionPrincipalId::from("maker"));
    let everyone = PermissionGrantSubject::Role(RoleKey::EVERYONE.into());
    let stored = |entity: &str,
                  row_id: &str,
                  host: &HostGrantSubject,
                  subject: &PermissionGrantSubject|
     -> TestResult<String> {
        let resource = PermissionResource {
            entity_type: entity.into(),
            id: row_id.into(),
        };
        f.permissions
            .set_grant_as_host(&resource, host, &read_write(), REASON)?;
        f.permissions
            .grants_on(&resource)?
            .into_iter()
            .find(|grant| &grant.subject == subject)
            .map(|grant| grant.id.to_string())
            .ok_or_else(|| "no grant stored".into())
    };
    let host = user("maker");
    let id = stored("HgFolder", "x", &host, &maker)?;
    // Pinned so a changed derivation fails here: hosts and administrator edits
    // both store a new grant for one row and subject under this id.
    assert_eq!(id, "dfc0a9cf-f1b4-598b-a32f-99959a94acd7");
    assert_eq!(id, stored("HgFolder", "x", &host, &maker)?);
    assert_ne!(id, stored("HgFolder", "y", &host, &maker)?);
    assert_ne!(id, stored("HgOther", "x", &host, &maker)?);
    assert_ne!(
        id,
        stored("HgFolder", "x", &HostGrantSubject::Everyone, &everyone)?
    );
    // "ab"+"c" and "a"+"bc" must not collide.
    assert_ne!(
        stored("ab", "c", &host, &maker)?,
        stored("a", "bc", &host, &maker)?
    );
    Ok(())
}

#[test]
fn removal_an_empty_set_removes_the_grant_and_its_access() -> TestResult {
    let f = fixture()?;
    grant_host(&f, "n6", &user("maker"), &read_write())?;
    let removed = grant_host(&f, "n6", &user("maker"), &[])?;
    assert!(f.permissions.grants_on(&row("n6"))?.is_empty());
    assert!(!can_create(&f, "maker", "n6"));
    let again = grant_host(&f, "n6", &user("maker"), &[])?;
    assert_eq!(again, removed);
    assert_eq!(revision(&f), removed.revision);
    Ok(())
}

#[test]
fn removal_for_an_unknown_user_records_nothing() -> TestResult {
    let f = fixture()?;
    let before = revision(&f);
    grant_host(&f, "n6", &user("stranger"), &[])?;
    grant_host(&f, "n6", &HostGrantSubject::Everyone, &[])?;
    assert_eq!(revision(&f), before);
    let doc = document(&f)?;
    assert!(
        doc.principals
            .iter()
            .all(|principal| principal.subject != "stranger")
    );
    assert!(
        doc.roles
            .iter()
            .all(|role| role.id.as_ref() != RoleKey::EVERYONE)
    );
    Ok(())
}

#[test]
fn a_user_with_no_principal_record_is_recorded_under_the_derived_id() -> TestResult {
    let f = fixture()?;
    let subject = HostGrantSubject::User(HostGrantUser {
        issuer: ISSUER.into(),
        subject: "newcomer".into(),
        email: Some(" Ada@Example.COM ".into()),
        name: None,
    });
    grant_host(&f, "n7", &subject, &read_write())?;
    grant_host(&f, "n7", &subject, &read_write())?;
    let doc = document(&f)?;
    let recorded: Vec<_> = doc
        .principals
        .iter()
        .filter(|p| p.subject == "newcomer")
        .collect();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].id, derived_principal_id(ISSUER, "newcomer"));
    assert!(recorded[0].enabled);
    assert_eq!(recorded[0].kind, PermissionPrincipalKind::User);
    assert_eq!(recorded[0].email.as_deref(), Some("Ada@example.com"));
    assert_eq!(recorded[0].name, "Ada@example.com");
    assert!(doc.bindings.iter().all(|binding| binding.grantee
        != myko_permissions::PermissionGrantee::Principal(recorded[0].id.clone())));
    assert!(can_create(&f, "newcomer", "n7"));
    assert!(!can_create(&f, "newcomer", "n8"));
    Ok(())
}

#[test]
fn a_principal_recorded_under_another_id_is_reused_not_duplicated() -> TestResult {
    let f = fixture()?;
    grant_host(&f, "n9", &user("maker"), &read_write())?;
    let doc = document(&f)?;
    assert_eq!(
        doc.principals
            .iter()
            .filter(|p| p.subject == "maker")
            .count(),
        1
    );
    let grants = f.permissions.grants_on(&row("n9"))?;
    assert_eq!(
        grants[0].subject,
        PermissionGrantSubject::Principal(PermissionPrincipalId::from("maker"))
    );
    Ok(())
}

#[test]
fn a_grant_to_everyone_creates_the_role_record_and_reaches_a_stranger() -> TestResult {
    let f = fixture()?;
    assert!(!can_create(&f, "passerby", "n10"));
    grant_host(&f, "n10", &HostGrantSubject::Everyone, &read_write())?;
    grant_host(&f, "n11", &HostGrantSubject::Everyone, &read_write())?;
    let doc = document(&f)?;
    let roles: Vec<_> = doc
        .roles
        .iter()
        .filter(|role| role.id.as_ref() == RoleKey::EVERYONE)
        .collect();
    assert_eq!(roles.len(), 1);
    assert!(roles[0].enabled && roles[0].rules.is_empty());
    assert!(can_create(&f, "passerby", "n10"));
    assert!(!can_create(&f, "passerby", "n12"));
    grant_host(&f, "n10", &HostGrantSubject::Everyone, &[])?;
    assert!(!can_create(&f, "passerby", "n10"));
    Ok(())
}

#[test]
fn reading_one_row_returns_only_its_grants() -> TestResult {
    let f = fixture()?;
    for n in 0..8 {
        grant_host(&f, "r1", &user(&format!("u{n}")), &read_write())?;
    }
    grant_host(
        &f,
        "r1",
        &HostGrantSubject::Everyone,
        &scopes(&["HgFolder:read"]),
    )?;
    grant_host(&f, "r2", &user("maker"), &read_write())?;
    let grants = f.permissions.grants_on(&row("r1"))?;
    assert_eq!(grants.len(), 9);
    assert!(grants.iter().all(|grant| grant.resource == row("r1")));
    assert!(f.permissions.grants_on(&row("none"))?.is_empty());
    Ok(())
}

/// Storage that lets one rival edit land between the host's read and its
/// compare-and-swap, so the host's first attempt is stale.
struct RivalOnce {
    inner: Arc<MemoryPermissionStorage>,
    rival: std::sync::Mutex<Option<PermissionPrincipal>>,
    swaps: std::sync::atomic::AtomicUsize,
}

impl PermissionStorage for RivalOnce {
    fn load(&self) -> myko_permissions::PermissionResult<Option<PermissionSnapshot>> {
        self.inner.load()
    }

    fn compare_and_swap(
        &self,
        expected: Option<u64>,
        next: &PermissionSnapshot,
    ) -> myko_permissions::PermissionResult<()> {
        self.swaps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let rival = self
            .rival
            .lock()
            .map_err(|_| PermissionError::Detached)?
            .take();
        if let Some(principal) = rival {
            let current = self.inner.load()?.ok_or(PermissionError::Detached)?;
            let mut document = current.document.clone();
            document.principals.push(principal);
            replace_as_operator(
                self.inner.as_ref(),
                current.authority.revision,
                document,
                "rival",
                "competing edit",
                false,
            )?;
        }
        self.inner.compare_and_swap(expected, next)
    }
}

#[test]
fn a_stale_swap_is_retried_on_the_reloaded_policy_and_keeps_the_rival_edit() -> TestResult {
    let seed = Arc::new(MemoryPermissionStorage::new());
    bootstrap(
        seed.as_ref(),
        OperatorPrincipal {
            issuer: ISSUER.into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "admin".into(),
        },
        "fixture-operator",
        "first administrator",
    )?;
    let start = seed.load()?.ok_or("no policy")?.authority.revision;
    let storage = Arc::new(RivalOnce {
        inner: seed.clone(),
        rival: std::sync::Mutex::new(Some(recorded("rival", "rival"))),
        swaps: std::sync::atomic::AtomicUsize::new(0),
    });
    let server = MykoServer::builder().build();
    let permissions = Permissions::new(storage.clone(), CredentialScopeMode::LocalGrants);
    permissions.attach(Arc::new(server.ctx()))?;

    let result =
        permissions.set_grant_as_host(&row("s1"), &user("maker"), &read_write(), REASON)?;

    let stored = seed.load()?.ok_or("no policy")?;
    assert_eq!(storage.swaps.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(stored.authority.revision, start + 2);
    assert_eq!(result.revision, stored.authority.revision);
    assert!(
        stored
            .document
            .principals
            .iter()
            .any(|p| p.subject == "rival")
    );
    assert!(
        stored
            .document
            .principals
            .iter()
            .any(|p| p.subject == "maker")
    );
    assert_eq!(stored.document.grants.len(), 1);
    Ok(())
}

#[test]
fn a_policy_with_no_administrator_and_no_superadmin_refuses_the_first_grant() -> TestResult {
    let server = MykoServer::builder().build();
    let storage = Arc::new(MemoryPermissionStorage::new());
    let permissions = Permissions::new(storage.clone(), CredentialScopeMode::LocalGrants);
    permissions.attach(Arc::new(server.ctx()))?;
    assert!(storage.load()?.is_none());

    let refused = permissions.set_grant_as_host(&row("l1"), &user("maker"), &read_write(), REASON);

    assert_eq!(refused, Err(PermissionError::LockedOut));
    assert!(storage.load()?.is_none());
    assert!(permissions.grants_on(&row("l1"))?.is_empty());
    Ok(())
}

#[test]
fn reading_one_row_sorts_and_filters_what_the_store_holds() -> TestResult {
    let seed = Arc::new(MemoryPermissionStorage::new());
    bootstrap(
        seed.as_ref(),
        OperatorPrincipal {
            issuer: ISSUER.into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "admin".into(),
        },
        "fixture-operator",
        "first administrator",
    )?;
    let current = seed.load()?.ok_or("no policy")?;
    let admin = current
        .document
        .principals
        .first()
        .ok_or("no administrator principal")?
        .id
        .clone();
    let mut document = current.document.clone();
    document.principals.push(recorded("second", "second"));
    // Stored in descending id order, with one grant on another row between them.
    document.grants.push(principal_grant(
        "zz",
        "o1",
        admin.as_ref(),
        &["HgFolder:read"],
    ));
    document.grants.push(principal_grant(
        "mm",
        "o2",
        admin.as_ref(),
        &["HgFolder:read"],
    ));
    document
        .grants
        .push(principal_grant("aa", "o1", "second", &["HgFolder:read"]));
    replace_as_operator(
        seed.as_ref(),
        current.authority.revision,
        document,
        "fixture",
        "seed",
        false,
    )?;
    let server = MykoServer::builder().build();
    let permissions = Permissions::new(seed, CredentialScopeMode::LocalGrants);
    permissions.attach(Arc::new(server.ctx()))?;

    let ids: Vec<_> = permissions
        .grants_on(&row("o1"))?
        .iter()
        .map(|grant| grant.id.to_string())
        .collect();

    assert_eq!(ids, ["aa", "zz"]);
    Ok(())
}

/// A store that says what became of an operation when the test tells it to.
struct Slow(Arc<Told>);

#[derive(Default)]
struct Told(Mutex<Option<Vec<WhenStored>>>);

impl Told {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Option<Vec<WhenStored>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl StoresOperations for Told {
    fn ended(&self, _id: OperationId, then: WhenStored) {
        let mut waiting = self.waiting();
        if let Some(waiting) = waiting.as_mut() {
            waiting.push(then);
            return;
        }
        drop(waiting);
        then(Ok(()));
    }

    fn ended_without_a_write(&self, id: OperationId, then: WhenStored) {
        self.ended(id, then);
    }

    fn is_settled(&self) -> bool {
        self.waiting().is_none()
    }
}

impl Persister for Slow {
    fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
        if let Some(operation) = Operation::current() {
            let told: Arc<Told> = Arc::clone(&self.0);
            let store: Arc<dyn StoresOperations> = told;
            operation.join(&store);
        }
        Ok(())
    }
}

#[test]
fn a_host_grant_returns_once_it_is_stored_and_fails_when_it_is_not() -> TestResult {
    let told = Arc::new(Told::default());
    let server = MykoServer::builder()
        .with_default_persister(Arc::new(Slow(Arc::clone(&told))))
        .build();
    let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
    permissions.attach(Arc::new(server.ctx()))?;
    assert!(permissions.import_from(&bootstrapped_seed()?)?);
    *told.waiting() = Some(Vec::new());
    let answers = [
        Ok(()),
        Err(NotStored::Unknown("the disk said nothing".into())),
    ];
    for (row_id, stored) in ["n1", "n2"].into_iter().zip(answers) {
        let (done, result) = mpsc::channel();
        let grants = Arc::clone(&permissions);
        let granting = std::thread::spawn(move || {
            let made =
                grants.set_grant_as_host(&row(row_id), &user("maker"), &read_write(), REASON);
            drop(done.send(made));
        });
        assert!(
            result.recv_timeout(Duration::from_millis(200)).is_err(),
            "it returned before the grant was stored"
        );
        let waiting = told.waiting().as_mut().map(std::mem::take);
        for then in waiting.into_iter().flatten() {
            then(stored.clone());
        }
        let made = result.recv_timeout(Duration::from_secs(20))?;
        assert_eq!(made.is_ok(), stored.is_ok(), "{made:?}");
        assert!(granting.join().is_ok());
    }
    Ok(())
}

/// Runs in a process of its own: a delivery that is stuck is stuck for the
/// whole process.
#[test]
fn a_grant_reaches_a_subscriber_that_grants() -> TestResult {
    const ALONE: &str = "MYKO_GRANT_LOCK_TEST";
    if std::env::var_os(ALONE).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "a_grant_reaches_a_subscriber_that_grants"])
            .env(ALONE, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let began = std::time::Instant::now();
        while child.try_wait()?.is_none() && began.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Does nothing to one that ended.
        drop(child.kill());
        assert!(
            child.wait()?.success(),
            "the second grant waits for the first"
        );
        return Ok(());
    }
    let f = fixture()?;
    let armed = std::sync::atomic::AtomicBool::new(true);
    let (permissions, all) = (f.permissions.clone(), read_write());
    let _guard = f
        .context
        .registry
        .get_or_create("PermissionGrant")
        .subscribe_diffs(move |diff| {
            if !matches!(diff, hyphae::MapDiff::Initial { .. })
                && armed.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let granted =
                    permissions.set_grant_as_host(&row("n2"), &user("maker"), &all, REASON);
                assert!(granted.is_ok());
            }
        });
    grant_host(&f, "n1", &user("maker"), &read_write())?;
    assert!(can_create(&f, "maker", "n1"));
    assert!(can_create(&f, "maker", "n2"));
    Ok(())
}
