#![allow(deprecated)]
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::MykoServerContext,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, OperationKind,
    Principal, PrincipalKind, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, CredentialScopeMode, MemoryPermissionStorage,
    OperatorPrincipal, PermissionAuditActor, PermissionAuthority, PermissionAuthorityId,
    PermissionChange, PermissionChangeMode, PermissionChangeResult, PermissionEffect,
    PermissionError, PermissionGrant, PermissionGrantSubject, PermissionGrantee, PermissionGroup,
    PermissionGroupId, PermissionMembership, PermissionMembershipId, PermissionPrincipal,
    PermissionPrincipalId, PermissionPrincipalKind, PermissionResource, PermissionRole,
    PermissionRoleBinding, PermissionRule, PermissionSnapshot, PermissionStorage, Permissions,
    SUPERADMIN_ROLE_ID, UpsertPermissionRole, bootstrap, recover, replace_as_operator,
};
use myko_server::MykoServer;
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod application_entity {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct PermissionTestThing {
        pub name: String,
    }
}

struct Fixture {
    _server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    storage: Arc<MemoryPermissionStorage>,
    permissions: Arc<Permissions>,
    authorizer: Arc<ScopedAuthorizer>,
}

fn identity(subject: &str) -> TestResult<AuthenticatedIdentity> {
    Ok(AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "fixture".into(),
            subject: subject.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(1))
            .ok_or("expiry")?,
    })
}

fn operator_principal(subject: &str) -> OperatorPrincipal {
    OperatorPrincipal {
        issuer: "fixture".into(),
        subject: subject.into(),
        kind: PermissionPrincipalKind::User,
        name: subject.into(),
    }
}

fn fixture(bootstrapped: bool) -> TestResult<Fixture> {
    let storage = Arc::new(MemoryPermissionStorage::new());
    if bootstrapped {
        bootstrap(
            storage.as_ref(),
            operator_principal("admin-a"),
            "fixture-operator",
            "first administrator",
        )?;
    }
    let server = Arc::new(MykoServer::builder().build());
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::new(
        storage.clone(),
        CredentialScopeMode::LocalGrants,
    ));
    permissions.attach(context.clone())?;
    let authorizer = Arc::new(ScopedAuthorizer::new(permissions.clone()));
    Ok(Fixture {
        _server: server,
        context,
        storage,
        permissions,
        authorizer,
    })
}

fn command_context(
    fixture: &Fixture,
    subject: &str,
    operation: &str,
) -> TestResult<CommandContext> {
    let session = AuthSession::new(identity(subject)?, fixture.authorizer.clone());
    let request = RequestContext::from_client(
        "fixture-tx".into(),
        "fixture-client".into(),
        fixture.context.host_id,
    )
    .with_auth(Some(session));
    Ok(CommandContext::new(
        operation.into(),
        Arc::new(request),
        fixture.context.clone(),
    ))
}

fn apply(
    fixture: &Fixture,
    subject: &str,
    revision: u64,
    changes: Vec<PermissionChange>,
) -> TestResult<PermissionChangeResult> {
    let context = command_context(fixture, subject, "ApplyPermissionChanges")?;
    Ok(ApplyPermissionChanges {
        expected_revision: revision,
        changes,
        reason: "integration edit".into(),
    }
    .execute(context)
    .map_err(|error| std::io::Error::other(error.message))?)
}

fn accepted(fixture: &Fixture) -> TestResult<PermissionSnapshot> {
    fixture
        .storage
        .load()?
        .ok_or_else(|| "snapshot missing".into())
}

fn principal(fixture: &Fixture, subject: &str) -> TestResult<PermissionPrincipal> {
    accepted(fixture)?
        .document
        .principals
        .into_iter()
        .find(|principal| principal.subject == subject)
        .ok_or_else(|| "principal missing".into())
}

#[test]
fn empty_store_never_bootstraps_or_opens_administration_implicitly() -> TestResult {
    let fixture = fixture(false)?;
    let request = AuthorizationRequest::Discover {
        kind: OperationKind::Command,
        operation: "ApplyPermissionChanges",
    };
    assert_eq!(
        fixture.authorizer.authorize(&identity("admin-a")?, request),
        Err(AuthError::Forbidden)
    );
    assert!(fixture.storage.load()?.is_none());
    assert!(fixture.permissions.snapshot()?.is_none());
    assert!(
        fixture
            .context
            .registry
            .get_or_create(PermissionPrincipal::ENTITY_NAME_STATIC)
            .snapshot()
            .is_empty()
    );
    assert!(apply(&fixture, "admin-a", 0, vec![]).is_err());
    assert!(fixture.storage.load()?.is_none());
    Ok(())
}

#[test]
fn last_superadmin_cannot_be_disabled_or_unbound() -> TestResult {
    let fixture = fixture(true)?;
    let before = accepted(&fixture)?;
    let mut admin = principal(&fixture, "admin-a")?;
    admin.enabled = false;
    let binding = before.document.bindings.first().ok_or("binding")?.clone();
    let changes = [
        PermissionChange::UpsertPrincipal(admin),
        PermissionChange::DeleteRoleBinding(binding.id),
    ];
    for change in changes {
        let error = apply(&fixture, "admin-a", 1, vec![change])
            .err()
            .ok_or("lockout edit unexpectedly succeeded")?;
        assert!(
            error
                .to_string()
                .contains("last effective permissions administrator")
        );
        assert_eq!(accepted(&fixture)?, before);
        let visible = fixture
            .context
            .registry
            .get_or_create(PermissionPrincipal::ENTITY_NAME_STATIC)
            .snapshot();
        assert_eq!(visible.len(), 1);
        assert!(visible.iter().all(|(_, item)| {
            item.as_any()
                .downcast_ref::<PermissionPrincipal>()
                .is_some_and(|principal| principal.enabled)
        }));
    }
    Ok(())
}

#[test]
fn a_superadmin_bound_only_through_a_group_does_not_count() -> TestResult {
    let fixture = fixture(true)?;
    let before = accepted(&fixture)?;
    let admin = principal(&fixture, "admin-a")?;
    let group = PermissionGroup {
        id: PermissionGroupId::from("administrators"),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        name: "Administrators".into(),
        enabled: true,
    };
    let membership = PermissionMembership {
        id: PermissionMembershipId::from("admin-membership"),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        principal_id: admin.id,
        group_id: group.id.clone(),
    };
    let mut binding = before.document.bindings.first().ok_or("binding")?.clone();
    binding.grantee = PermissionGrantee::Group(group.id.clone());
    let error = apply(
        &fixture,
        "admin-a",
        1,
        vec![
            PermissionChange::UpsertGroup(group),
            PermissionChange::UpsertMembership(membership),
            PermissionChange::UpsertRoleBinding(binding),
        ],
    )
    .err()
    .ok_or("group binding kept the policy administered")?;
    assert!(
        error
            .to_string()
            .contains("last effective permissions administrator")
    );
    assert_eq!(accepted(&fixture)?, before);
    Ok(())
}

#[test]
fn accepted_role_changes_update_reactive_rows_and_revoke_old_sessions() -> TestResult {
    let fixture = fixture(true)?;
    let old_session = AuthSession::new(identity("reader")?, fixture.authorizer.clone());
    let read = AuthorizationRequest::Discover {
        kind: OperationKind::Query,
        operation: "GetAllPermissionTestThings",
    };
    assert_eq!(old_session.authorize(read), Err(AuthError::Forbidden));
    let store = fixture
        .context
        .registry
        .get_or_create(PermissionRole::ENTITY_NAME_STATIC);
    let observed = store.clone();
    let saw_grant = Arc::new(AtomicBool::new(false));
    let observed_flag = saw_grant.clone();
    let _guard = store.subscribe_diffs(move |_| {
        let granted = observed.snapshot().iter().any(|(_, item)| {
            item.as_any()
                .downcast_ref::<PermissionRole>()
                .is_some_and(|role| {
                    role.rules
                        .iter()
                        .any(|rule| rule.scope == "PermissionTestThing:read")
                })
        });
        observed_flag.store(granted, Ordering::SeqCst);
    });
    assert!(!saw_grant.load(Ordering::SeqCst));
    let reader = PermissionPrincipal {
        email: None,
        id: "reader".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        issuer: "fixture".into(),
        subject: "reader".into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: "Reader".into(),
    };
    let role = PermissionRole {
        id: "readers".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        name: "Readers".into(),
        enabled: true,
        rules: vec![PermissionRule {
            scope: "PermissionTestThing:read".into(),
            effect: PermissionEffect::Allow,
        }],
    };
    let binding = PermissionRoleBinding {
        id: "reader-binding".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        role_id: role.id.clone(),
        grantee: PermissionGrantee::Principal(reader.id.clone()),
    };
    let result = apply(
        &fixture,
        "admin-a",
        1,
        vec![
            PermissionChange::UpsertPrincipal(reader),
            PermissionChange::UpsertRole(role),
            PermissionChange::UpsertRoleBinding(binding),
        ],
    )?;
    assert_eq!(result.revision, 2);
    assert!(saw_grant.load(Ordering::SeqCst));
    assert_eq!(old_session.check(), Err(AuthError::Revoked));
    let new_session = AuthSession::new(identity("reader")?, fixture.authorizer.clone());
    assert_eq!(new_session.authorize(read), Ok(()));
    assert_eq!(
        accepted(&fixture)?.authority.actor,
        PermissionAuditActor::Principal {
            issuer: "fixture".into(),
            subject: "admin-a".into()
        }
    );
    Ok(())
}

#[test]
fn normal_command_handlers_reauthorize_in_process_and_reject_missing_identity() -> TestResult {
    let fixture = fixture(true)?;
    let before = accepted(&fixture)?;
    let role = PermissionRole {
        id: "operators".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        name: "Operators".into(),
        enabled: true,
        rules: vec![],
    };
    let outsider = command_context(&fixture, "outsider", "UpsertPermissionRole")?;
    assert!(
        UpsertPermissionRole {
            expected_revision: 1,
            role: role.clone(),
            reason: "unauthorized rename".into()
        }
        .execute(outsider)
        .is_err()
    );
    let request = Arc::new(RequestContext::internal(
        "internal".into(),
        fixture.context.host_id,
        "fixture",
    ));
    let internal = CommandContext::new(
        "UpsertPermissionRole".into(),
        request,
        fixture.context.clone(),
    );
    assert!(
        UpsertPermissionRole {
            expected_revision: 1,
            role,
            reason: "missing caller".into()
        }
        .execute(internal)
        .is_err()
    );
    assert_eq!(accepted(&fixture)?, before);
    Ok(())
}

#[test]
fn concurrent_administrators_cannot_both_disable_themselves() -> TestResult {
    let fixture = fixture(true)?;
    recover(
        fixture.storage.as_ref(),
        operator_principal("admin-b"),
        "fixture-operator",
        "add second administrator",
    )?;
    fixture.permissions.refresh()?;
    let mut admin_a = principal(&fixture, "admin-a")?;
    let mut admin_b = principal(&fixture, "admin-b")?;
    admin_a.enabled = false;
    admin_b.enabled = false;
    let context_a = command_context(&fixture, "admin-a", "ApplyPermissionChanges")?;
    let context_b = command_context(&fixture, "admin-b", "ApplyPermissionChanges")?;
    let barrier = Arc::new(Barrier::new(2));
    let gate_a = barrier.clone();
    let first = std::thread::spawn(move || {
        gate_a.wait();
        ApplyPermissionChanges {
            expected_revision: 2,
            changes: vec![PermissionChange::UpsertPrincipal(admin_a)],
            reason: "retire admin a".into(),
        }
        .execute(context_a)
    });
    let second = std::thread::spawn(move || {
        barrier.wait();
        ApplyPermissionChanges {
            expected_revision: 2,
            changes: vec![PermissionChange::UpsertPrincipal(admin_b)],
            reason: "retire admin b".into(),
        }
        .execute(context_b)
    });
    let first = first.join().map_err(|_| "first command panicked")?;
    let second = second.join().map_err(|_| "second command panicked")?;
    assert_eq!(
        [first.is_ok(), second.is_ok()]
            .into_iter()
            .filter(|succeeded| *succeeded)
            .count(),
        1
    );
    let state = accepted(&fixture)?;
    assert_eq!(state.authority.revision, 3);
    assert_eq!(
        state
            .document
            .principals
            .iter()
            .filter(|principal| principal.enabled)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn operator_recovery_restores_access_after_deliberate_lockout_without_application_credentials()
-> TestResult {
    let fixture = fixture(true)?;
    let mut document = accepted(&fixture)?.document;
    for principal in &mut document.principals {
        principal.enabled = false;
    }
    assert_eq!(
        replace_as_operator(
            fixture.storage.as_ref(),
            1,
            document.clone(),
            "fixture-operator",
            "intentional lockout",
            false
        ),
        Err(PermissionError::LockedOut)
    );
    replace_as_operator(
        fixture.storage.as_ref(),
        1,
        document,
        "fixture-operator",
        "intentional lockout",
        true,
    )?;
    fixture.permissions.refresh()?;
    let read = AuthorizationRequest::Discover {
        kind: OperationKind::Query,
        operation: "GetAllPermissionPrincipals",
    };
    assert_eq!(
        fixture.authorizer.authorize(&identity("admin-a")?, read),
        Err(AuthError::Forbidden)
    );
    recover(
        fixture.storage.as_ref(),
        operator_principal("replacement-admin"),
        "fixture-operator",
        "repair lost access",
    )?;
    fixture.permissions.refresh()?;
    assert_eq!(
        fixture
            .authorizer
            .authorize(&identity("replacement-admin")?, read),
        Ok(())
    );
    assert_eq!(accepted(&fixture)?.authority.revision, 3);
    assert_eq!(
        accepted(&fixture)?.authority.mode,
        PermissionChangeMode::Recovery
    );
    assert_eq!(
        accepted(&fixture)?.authority.actor,
        PermissionAuditActor::Operator {
            identity: "fixture-operator".into()
        }
    );
    assert!(
        bootstrap(
            fixture.storage.as_ref(),
            operator_principal("another"),
            "fixture-operator",
            "duplicate bootstrap"
        )
        .is_err()
    );
    assert_eq!(accepted(&fixture)?.authority.revision, 3);
    Ok(())
}

#[test]
fn operator_changes_are_observed_without_refresh_and_recovery_reuses_its_role() -> TestResult {
    let fixture = fixture(false)?;
    let read = AuthorizationRequest::Discover {
        kind: OperationKind::Query,
        operation: "GetAllPermissionPrincipals",
    };
    let admin = identity("admin-a")?;
    assert_eq!(
        fixture.authorizer.authorize(&admin, read),
        Err(AuthError::Forbidden)
    );
    bootstrap(
        fixture.storage.as_ref(),
        operator_principal("admin-a"),
        "fixture-operator",
        "bootstrap live runtime",
    )?;
    await_revision(&fixture, 1)?;
    assert_eq!(fixture.authorizer.authorize(&admin, read), Ok(()));
    let old_session = AuthSession::new(admin.clone(), fixture.authorizer.clone());
    let mut locked = accepted(&fixture)?.document;
    for principal in &mut locked.principals {
        principal.enabled = false;
    }
    replace_as_operator(
        fixture.storage.as_ref(),
        1,
        locked,
        "fixture-operator",
        "deliberate live lockout",
        true,
    )?;
    await_revision(&fixture, 2)?;
    assert_eq!(old_session.check(), Err(AuthError::Revoked));
    assert_eq!(
        fixture.authorizer.authorize(&admin, read),
        Err(AuthError::Forbidden)
    );
    recover(
        fixture.storage.as_ref(),
        operator_principal("admin-a"),
        "fixture-operator",
        "restore live runtime",
    )?;
    await_revision(&fixture, 3)?;
    assert_eq!(fixture.authorizer.authorize(&admin, read), Ok(()));
    let role_count = accepted(&fixture)?.document.roles.len();
    let role_ids: Vec<_> = accepted(&fixture)?
        .document
        .roles
        .into_iter()
        .map(|role| role.id)
        .collect();
    recover(
        fixture.storage.as_ref(),
        operator_principal("admin-a"),
        "fixture-operator",
        "repeat recovery",
    )?;
    await_revision(&fixture, 4)?;
    let current = accepted(&fixture)?;
    assert_eq!(current.document.roles.len(), role_count);
    assert_eq!(
        current
            .document
            .roles
            .iter()
            .map(|role| role.id.clone())
            .collect::<Vec<_>>(),
        role_ids
    );
    assert_eq!(
        fixture
            .context
            .registry
            .get_or_create(PermissionRole::ENTITY_NAME_STATIC)
            .snapshot()
            .len(),
        role_count
    );
    assert_eq!(fixture.authorizer.authorize(&admin, read), Ok(()));
    Ok(())
}

/// Principals recorded before IDs were derived from issuer and subject keep
/// the random ID they were given. Recovering one must reuse that ID, so the
/// grants that name it still reach the restored administrator.
#[test]
fn recovery_keeps_a_principal_recorded_before_ids_were_derived() -> TestResult {
    let fixture = fixture(true)?;
    let current = accepted(&fixture)?;
    let recorded = PermissionPrincipalId::from(uuid::Uuid::new_v4().to_string());
    let mut document = current.document;
    document.principals.push(PermissionPrincipal {
        email: None,
        id: recorded.clone(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        issuer: "fixture".into(),
        subject: "admin-b".into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: "admin-b".into(),
    });
    document.grants.push(PermissionGrant {
        id: "admin-b-reads-thing".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        resource: PermissionResource {
            entity_type: "PermissionTestThing".into(),
            id: "thing".into(),
        },
        subject: PermissionGrantSubject::Principal(recorded.clone()),
        allow: vec!["PermissionTestThing:read".into()],
    });
    replace_as_operator(
        fixture.storage.as_ref(),
        current.authority.revision,
        document,
        "fixture-operator",
        "record admin b",
        false,
    )?;

    recover(
        fixture.storage.as_ref(),
        operator_principal("admin-b"),
        "fixture-operator",
        "restore admin b",
    )?;

    let recovered = accepted(&fixture)?.document;
    let admin_b = recovered
        .principals
        .iter()
        .filter(|principal| principal.subject == "admin-b")
        .map(|principal| &principal.id)
        .collect::<Vec<_>>();
    assert_eq!(
        admin_b,
        vec![&recorded],
        "recovery adds no second principal"
    );
    assert!(recovered.bindings.iter().any(|binding| {
        binding.role_id.as_ref() == SUPERADMIN_ROLE_ID
            && binding.grantee == PermissionGrantee::Principal(recorded.clone())
    }));
    assert!(
        recovered
            .grants
            .iter()
            .any(|grant| grant.subject == PermissionGrantSubject::Principal(recorded.clone())),
        "the principal's grant still names it"
    );
    Ok(())
}

fn await_revision(fixture: &Fixture, revision: u64) -> TestResult {
    let started = Instant::now();
    loop {
        let projected = fixture
            .context
            .registry
            .get_or_create(PermissionAuthority::ENTITY_NAME_STATIC)
            .snapshot();
        let projected_revision = projected.iter().any(|(_, item)| {
            item.as_any()
                .downcast_ref::<PermissionAuthority>()
                .is_some_and(|authority| authority.revision == revision)
        });
        if fixture
            .permissions
            .snapshot()?
            .is_some_and(|snapshot| snapshot.authority.revision == revision)
            && projected_revision
        {
            return Ok(());
        }
        if started.elapsed() >= Duration::from_secs(3) {
            return Err(format!("observer did not publish revision {revision}").into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn role_with(id: &str, scope: &str) -> PermissionRole {
    PermissionRole {
        id: id.into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        name: id.into(),
        enabled: true,
        rules: vec![PermissionRule {
            scope: scope.into(),
            effect: PermissionEffect::Allow,
        }],
    }
}

#[test]
fn rules_for_a_type_the_app_no_longer_registers_do_not_block_edits() -> TestResult {
    let fixture = fixture(true)?;
    let mut document = accepted(&fixture)?.document;
    document
        .roles
        .push(role_with("legacy", "RemovedThing:read"));
    replace_as_operator(
        fixture.storage.as_ref(),
        1,
        document,
        "fixture-operator",
        "policy from an older app",
        false,
    )?;
    fixture.permissions.refresh()?;

    let result = apply(
        &fixture,
        "admin-a",
        2,
        vec![PermissionChange::UpsertRole(role_with(
            "readers",
            "PermissionTestThing:read",
        ))],
    )?;
    assert_eq!(result.revision, 3);
    assert!(
        accepted(&fixture)?
            .document
            .roles
            .iter()
            .any(|role| role.id.as_ref() == "legacy"),
        "the stale rule is kept"
    );

    let refused = apply(
        &fixture,
        "admin-a",
        3,
        vec![PermissionChange::UpsertRole(role_with(
            "typo",
            "NoSuchThing:read",
        ))],
    );
    assert!(
        refused.is_err_and(|error| error
            .to_string()
            .contains("unknown permission scope: NoSuchThing:read")),
        "a new unknown scope is still refused"
    );
    Ok(())
}
