//! Host-side grant writes: one subject's scopes on one row, set exactly.
//! Origin: PULS-29 part myko-host-grants, from PULS-16's lab prototype.
#![allow(clippy::panic_in_result_fn, clippy::indexing_slicing)]

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    core::capability::EventPublishing,
    request::RequestContext,
    server::MykoServerContext,
};
use myko_auth::{
    AuthSession, AuthenticatedIdentity, Principal, PrincipalKind, RoleKey, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, ApplyPermissionGrantChanges, CredentialScopeMode,
    HostGrantSubject, HostGrantUser, MemoryPermissionStorage, OperatorPrincipal,
    PermissionAuditActor, PermissionAuthorityId, PermissionChange, PermissionError,
    PermissionGrant, PermissionGrantChange, PermissionGrantSubject, PermissionPrincipal,
    PermissionPrincipalId, PermissionPrincipalKind, PermissionResource, Permissions, bootstrap,
    derived_principal_id, grant_id,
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

fn fixture() -> TestResult<Fixture> {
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
    let server = Arc::new(MykoServer::builder().build());
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
    permissions.attach(context.clone())?;
    assert!(permissions.import_from(&seed)?);
    let authorizer = Arc::new(ScopedAuthorizer::new(permissions.clone()));
    let f = Fixture {
        _server: server,
        context,
        permissions,
        authorizer,
    };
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
        .map_or(0, |snapshot| snapshot.revision)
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
        snapshot.actor,
        PermissionAuditActor::Operator {
            identity: "host: creator grant".into()
        }
    );
    assert_eq!(snapshot.reason, REASON);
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
    let f = fixture()?;
    admin_grants(
        &f,
        vec![principal_grant(
            "admin-chosen",
            "n3",
            "maker",
            &["HgFolder:read"],
        )],
    )?;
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

#[test]
fn h5_a_grant_past_the_ten_thousand_record_cap_is_refused() -> TestResult {
    let f = fixture()?;
    let doc = document(&f)?;
    let used = doc.principals.len() + doc.bindings.len() + doc.roles.len() + doc.grants.len();
    let mut next = 0usize;
    let mut left = 10_000 - used;
    while left > 0 {
        let take = left.min(1000);
        let batch = (0..take)
            .map(|_| {
                next += 1;
                principal_grant(
                    &format!("g{next}"),
                    &format!("f{next}"),
                    "maker",
                    &["HgFolder:read"],
                )
            })
            .collect();
        admin_grants(&f, batch)?;
        left -= take;
    }
    let before = revision(&f);
    let refused = grant_host(&f, "one-too-many", &user("maker"), &read_write());
    assert_eq!(
        refused,
        Err(PermissionError::Invalid(
            "permission document exceeds 10000 records and rules".into()
        ))
    );
    assert_eq!(revision(&f), before);
    // Removing under the cap still works, so a full policy can be pruned.
    grant_host(&f, "f1", &user("maker"), &[])?;
    assert_eq!(revision(&f), before + 1);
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
fn h7_grant_ids_are_stable_and_distinct_per_row_and_subject() {
    let maker = PermissionGrantSubject::Principal("maker".into());
    let id = grant_id(&row("x"), &maker);
    assert_eq!(id, grant_id(&row("x"), &maker));
    assert_ne!(id, grant_id(&row("y"), &maker));
    assert_ne!(
        id,
        grant_id(
            &row("x"),
            &PermissionGrantSubject::Principal("other".into())
        )
    );
    assert_ne!(
        id,
        grant_id(&row("x"), &PermissionGrantSubject::Role("maker".into()))
    );
    let split_a = PermissionResource {
        entity_type: "ab".into(),
        id: "c".into(),
    };
    let split_b = PermissionResource {
        entity_type: "a".into(),
        id: "bc".into(),
    };
    assert_ne!(grant_id(&split_a, &maker), grant_id(&split_b, &maker));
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
fn reading_one_row_returns_only_its_grants_in_id_order() -> TestResult {
    let f = fixture()?;
    grant_host(&f, "r1", &user("maker"), &read_write())?;
    grant_host(
        &f,
        "r1",
        &HostGrantSubject::Everyone,
        &scopes(&["HgFolder:read"]),
    )?;
    grant_host(&f, "r2", &user("maker"), &read_write())?;
    let grants = f.permissions.grants_on(&row("r1"))?;
    assert_eq!(grants.len(), 2);
    assert!(grants.iter().all(|grant| grant.resource == row("r1")));
    let ids: Vec<_> = grants.iter().map(|grant| grant.id.to_string()).collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted);
    assert!(f.permissions.grants_on(&row("none"))?.is_empty());
    Ok(())
}
