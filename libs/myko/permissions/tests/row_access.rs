//! Roles, overwrites and compiled row access, end to end through administration.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::MykoServerContext,
};
use myko_auth::{
    Access, AccessPolicy, AuthSession, AuthenticatedIdentity, Content, EntityAction, EntityScope,
    Principal, PrincipalKind, ResourceRef, RoleKey, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, CredentialScopeMode, MemoryPermissionStorage,
    OperatorPrincipal, PermissionAuthority, PermissionAuthorityId, PermissionChange,
    PermissionEffect, PermissionGrantee, PermissionOverwrite, PermissionOverwriteSubject,
    PermissionPrincipal, PermissionPrincipalId, PermissionPrincipalKind, PermissionResource,
    PermissionRole, PermissionRoleBinding, PermissionRoleId, PermissionRule, Permissions,
    bootstrap,
};
use myko_server::MykoServer;
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct RowAccessProject {
        pub name: String,
    }
}

pub mod shared_source {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    /// Shared between projects, as in issue #173.
    #[myko::myko_item]
    pub struct RowAccessSource {
        pub name: String,
    }
}
use project::RowAccessProject;
use shared_source::RowAccessSource;

const EDITOR: &str = "editor";

struct Fixture {
    _server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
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

/// `entities` selects the reactive entity store, whose revision moves on query diffs.
fn fixture(entities: bool) -> TestResult<Fixture> {
    let seed = MemoryPermissionStorage::new();
    bootstrap(
        &seed,
        OperatorPrincipal {
            issuer: "fixture".into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "admin".into(),
        },
        "fixture-operator",
        "first administrator",
    )?;
    let server = Arc::new(MykoServer::builder().build());
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(if entities {
        Permissions::from_entities(CredentialScopeMode::LocalGrants)
    } else {
        Permissions::new(Arc::new(seed.clone()), CredentialScopeMode::LocalGrants)
    });
    permissions.attach(context.clone())?;
    if entities {
        assert!(permissions.import_from(&seed)?);
    }
    let authorizer = Arc::new(ScopedAuthorizer::new(permissions.clone()));
    Ok(Fixture {
        _server: server,
        context,
        permissions,
        authorizer,
    })
}

fn accepted(fixture: &Fixture) -> TestResult<Arc<PermissionAuthority>> {
    fixture
        .permissions
        .snapshot()?
        .ok_or_else(|| "snapshot missing".into())
}

fn apply(fixture: &Fixture, changes: Vec<PermissionChange>) -> TestResult {
    let session = AuthSession::new(identity("admin")?, fixture.authorizer.clone());
    let request = RequestContext::from_client(
        "fixture-tx".into(),
        "fixture-client".into(),
        fixture.context.host_id,
    )
    .with_auth(Some(session));
    let context = CommandContext::new(
        "ApplyPermissionChanges".into(),
        Arc::new(request),
        fixture.context.clone(),
    );
    ApplyPermissionChanges {
        expected_revision: accepted(fixture)?.revision,
        changes,
        reason: "row access fixture".into(),
    }
    .execute(context)
    .map_err(|error| std::io::Error::other(error.message))?;
    Ok(())
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}

fn user(subject: &str) -> PermissionChange {
    PermissionChange::UpsertPrincipal(PermissionPrincipal {
        id: subject.into(),
        authority_id: authority(),
        issuer: "fixture".into(),
        subject: subject.into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: subject.into(),
    })
}

fn role(id: &str, scopes: &[String]) -> PermissionChange {
    PermissionChange::UpsertRole(PermissionRole {
        id: id.into(),
        authority_id: authority(),
        name: id.into(),
        enabled: true,
        rules: scopes
            .iter()
            .map(|scope| PermissionRule {
                scope: scope.clone(),
                effect: PermissionEffect::Allow,
            })
            .collect(),
    })
}

fn assign(role: &str, principal: &str) -> PermissionChange {
    PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
        id: format!("{role}/{principal}").into(),
        authority_id: authority(),
        role_id: role.into(),
        grantee: PermissionGrantee::Principal(principal.into()),
    })
}

fn project(id: &str) -> PermissionResource {
    PermissionResource {
        entity_type: RowAccessProject::ENTITY_NAME_STATIC.into(),
        id: id.into(),
    }
}

fn overwrite(
    resource: PermissionResource,
    subject: PermissionOverwriteSubject,
    allow: &[String],
    deny: &[String],
) -> PermissionChange {
    PermissionChange::UpsertOverwrite(PermissionOverwrite {
        id: format!("{}/{}/{subject:?}", resource.entity_type, resource.id).into(),
        authority_id: authority(),
        resource,
        subject,
        allow: allow.to_vec(),
        deny: deny.to_vec(),
    })
}

fn everyone() -> PermissionOverwriteSubject {
    PermissionOverwriteSubject::Role(PermissionRoleId::from(RoleKey::EVERYONE))
}

fn member(principal: &str) -> PermissionOverwriteSubject {
    PermissionOverwriteSubject::Principal(PermissionPrincipalId::from(principal))
}

const fn source(action: EntityAction) -> EntityScope {
    EntityScope {
        entity_type: RowAccessSource::ENTITY_NAME_STATIC,
        action,
    }
}

fn source_scopes() -> Vec<String> {
    [EntityAction::Read, EntityAction::Write]
        .map(|action| source(action).to_string())
        .to_vec()
}

fn under(projects: &[&str]) -> Content {
    Content::Under(
        projects
            .iter()
            .map(|id| {
                Arc::from([ResourceRef {
                    entity_type: RowAccessProject::ENTITY_NAME_STATIC,
                    id: (*id).into(),
                }])
            })
            .collect(),
    )
}

fn access(fixture: &Fixture, subject: &str) -> TestResult<Arc<Access>> {
    Ok(fixture.permissions.access(&identity(subject)?))
}

/// Issue #173: alice and bob hold the same role, which grants sources
/// globally. Projects are private to their members, and one source is shared
/// by both projects.
fn issue_173(fixture: &Fixture) -> TestResult {
    let scopes = source_scopes();
    apply(
        fixture,
        vec![
            user("alice"),
            user("bob"),
            user("carol"),
            role(EDITOR, &scopes),
            role(RoleKey::EVERYONE, &[]),
            assign(EDITOR, "alice"),
            assign(EDITOR, "bob"),
            assign(EDITOR, "carol"),
            overwrite(project("a"), everyone(), &[], &scopes),
            overwrite(project("b"), everyone(), &[], &scopes),
            overwrite(project("a"), member("alice"), &scopes, &[]),
            overwrite(project("b"), member("bob"), &scopes, &[]),
        ],
    )
}

#[test]
fn same_role_users_see_only_their_projects_and_cannot_write_a_shared_source() -> TestResult {
    let fixture = fixture(false)?;
    issue_173(&fixture)?;
    let (alice, bob, carol) = (
        access(&fixture, "alice")?,
        access(&fixture, "bob")?,
        access(&fixture, "carol")?,
    );
    let (read, write) = (source(EntityAction::Read), source(EntityAction::Write));
    let (only_a, only_b, shared) = (under(&["a"]), under(&["b"]), under(&["a", "b"]));

    assert!(alice.who().roles.contains(&RoleKey(EDITOR.into())));
    assert_eq!(alice.who().roles, bob.who().roles);

    assert!(alice.allows(read, &only_a) && alice.allows(write, &only_a));
    assert!(!alice.allows(read, &only_b) && !alice.allows(write, &only_b));
    assert!(bob.allows(read, &only_b) && bob.allows(write, &only_b));
    assert!(!bob.allows(read, &only_a) && !bob.allows(write, &only_a));

    // Read needs one readable parent; write needs every parent.
    assert!(alice.allows(read, &shared) && bob.allows(read, &shared));
    assert!(!alice.allows(write, &shared) && !bob.allows(write, &shared));

    // The role still grants outside any project, and to a member of neither.
    assert!(carol.allows(read, &Content::Unprotected));
    assert!(!carol.allows(read, &shared));
    assert!(carol.may_attempt(read));
    Ok(())
}

#[test]
fn unknown_and_disabled_principals_compile_to_no_access() -> TestResult {
    let fixture = fixture(false)?;
    issue_173(&fixture)?;
    let read = source(EntityAction::Read);
    assert!(!access(&fixture, "mallory")?.may_attempt(read));

    let mut alice = accepted(&fixture)?
        .document
        .principals
        .iter()
        .find(|principal| principal.subject == "alice")
        .ok_or("alice")?
        .clone();
    alice.enabled = false;
    apply(&fixture, vec![PermissionChange::UpsertPrincipal(alice)])?;
    assert!(!access(&fixture, "alice")?.may_attempt(read));
    Ok(())
}

#[test]
fn rejects_overwrites_with_missing_subjects_or_contradictions() -> TestResult {
    let fixture = fixture(false)?;
    issue_173(&fixture)?;
    let scopes = source_scopes();
    assert!(
        apply(
            &fixture,
            vec![overwrite(project("a"), member("nobody"), &scopes, &[])]
        )
        .is_err()
    );
    assert!(
        apply(
            &fixture,
            vec![overwrite(project("a"), member("bob"), &scopes, &scopes)]
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn overwrite_changes_move_the_entity_revision_and_recompile_access() -> TestResult {
    let fixture = fixture(true)?;
    issue_173(&fixture)?;
    let write = source(EntityAction::Write);
    let shared = under(&["a", "b"]);
    let before = AccessPolicy::revision(fixture.permissions.as_ref());
    let cached = access(&fixture, "alice")?;
    assert!(Arc::ptr_eq(&cached, &access(&fixture, "alice")?));
    assert!(!cached.allows(write, &shared));

    apply(
        &fixture,
        vec![overwrite(
            project("b"),
            member("alice"),
            &source_scopes(),
            &[],
        )],
    )?;
    assert_ne!(AccessPolicy::revision(fixture.permissions.as_ref()), before);
    assert!(access(&fixture, "alice")?.allows(write, &shared));
    assert!(!access(&fixture, "bob")?.allows(write, &shared));
    Ok(())
}
