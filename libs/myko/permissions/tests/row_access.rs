//! Roles, grants and compiled row access, end to end through administration.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::MykoServerContext,
};
use myko_auth::{
    Access, AccessPolicy, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest,
    Content, EntityAction, EntityScope, OperationKind, PermissionCatalog, Principal, PrincipalKind,
    ResourceRef, RoleKey, ScopePolicy, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, ApplyPermissionGrantChanges, CredentialScopeMode,
    MemoryPermissionStorage, OperatorPrincipal, PermissionAuthorityId, PermissionChange,
    PermissionChangeResult, PermissionEffect, PermissionGrant, PermissionGrantChange,
    PermissionGrantSubject, PermissionGrantee, PermissionPrincipal, PermissionPrincipalId,
    PermissionPrincipalKind, PermissionResource, PermissionRole, PermissionRoleBinding,
    PermissionRule, PermissionSnapshot, Permissions, bootstrap,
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
pub mod scene {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    use super::project::{RowAccessProject, RowAccessProjectId};

    /// Inherits `RowAccessProject` scopes through the catalog.
    #[myko::myko_item]
    pub struct RowAccessScene {
        #[belongs_to(RowAccessProject)]
        pub project_id: RowAccessProjectId,
    }
}
use project::RowAccessProject;
use scene::RowAccessScene;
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
        // Every scope, so `TokenScopes` fixtures can still administer.
        scopes: PermissionCatalog::registered()
            .scopes()
            .map(|scope| scope.to_string())
            .collect(),
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(1))
            .ok_or("expiry")?,
    })
}

/// `entities` selects the reactive entity store, whose revision moves on query diffs.
fn fixture(entities: bool) -> TestResult<Fixture> {
    fixture_in(entities, CredentialScopeMode::LocalGrants)
}

fn fixture_in(entities: bool, mode: CredentialScopeMode) -> TestResult<Fixture> {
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
        Permissions::from_entities(mode)
    } else {
        Permissions::new(Arc::new(seed.clone()), mode)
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

fn accepted(fixture: &Fixture) -> TestResult<Arc<PermissionSnapshot>> {
    fixture
        .permissions
        .snapshot()?
        .ok_or_else(|| "snapshot missing".into())
}

fn apply(fixture: &Fixture, changes: Vec<PermissionChange>) -> TestResult {
    let expected_revision = accepted(fixture)?.authority.revision;
    run(fixture, "ApplyPermissionChanges", |context| {
        ApplyPermissionChanges {
            expected_revision,
            changes,
            reason: "row access fixture".into(),
        }
        .execute(context)
    })
}

fn apply_grants(fixture: &Fixture, changes: Vec<PermissionGrantChange>) -> TestResult {
    let expected_revision = accepted(fixture)?.authority.revision;
    run(fixture, "ApplyPermissionGrantChanges", |context| {
        ApplyPermissionGrantChanges {
            expected_revision,
            changes,
            reason: "row access fixture".into(),
        }
        .execute(context)
    })
}

fn run(
    fixture: &Fixture,
    command_id: &str,
    execute: impl FnOnce(CommandContext) -> Result<PermissionChangeResult, CommandError>,
) -> TestResult {
    let session = AuthSession::new(identity("admin")?, fixture.authorizer.clone());
    let request = RequestContext::from_client(
        "fixture-tx".into(),
        "fixture-client".into(),
        fixture.context.host_id,
    )
    .with_auth(Some(session));
    let context = CommandContext::new(
        command_id.into(),
        Arc::new(request),
        fixture.context.clone(),
    );
    execute(context).map_err(|error| std::io::Error::other(error.message))?;
    Ok(())
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}

fn user(subject: &str) -> PermissionChange {
    PermissionChange::UpsertPrincipal(PermissionPrincipal {
        email: None,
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

fn grant(
    resource: PermissionResource,
    subject: PermissionGrantSubject,
    allow: &[String],
) -> PermissionGrantChange {
    PermissionGrantChange::Upsert(PermissionGrant {
        id: format!("{}/{}/{subject:?}", resource.entity_type, resource.id).into(),
        authority_id: authority(),
        resource,
        subject,
        allow: allow.to_vec(),
    })
}

fn member(principal: &str) -> PermissionGrantSubject {
    PermissionGrantSubject::Principal(PermissionPrincipalId::from(principal))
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

/// Issue #173: alice and bob hold the same role, which grants no source at
/// the type level. Each is granted sources on their own project, and one
/// source is shared by both projects.
fn issue_173(fixture: &Fixture) -> TestResult {
    let scopes = source_scopes();
    apply(
        fixture,
        vec![
            user("alice"),
            user("bob"),
            user("carol"),
            role(EDITOR, &[]),
            assign(EDITOR, "alice"),
            assign(EDITOR, "bob"),
            assign(EDITOR, "carol"),
        ],
    )?;
    apply_grants(
        fixture,
        vec![
            grant(project("a"), member("alice"), &scopes),
            grant(project("b"), member("bob"), &scopes),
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

    // A member of neither project holds nothing.
    assert!(!carol.allows(read, &shared));
    assert!(!carol.may_attempt(read));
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
fn rejects_grants_with_missing_subjects_or_repeated_scopes() -> TestResult {
    let fixture = fixture(false)?;
    issue_173(&fixture)?;
    let scopes = source_scopes();
    assert!(
        apply_grants(
            &fixture,
            vec![grant(project("a"), member("nobody"), &scopes)]
        )
        .is_err()
    );
    assert!(
        apply_grants(
            &fixture,
            vec![grant(
                project("a"),
                member("bob"),
                &[scopes.clone(), scopes].concat()
            )]
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn grant_changes_move_the_entity_revision_and_recompile_access() -> TestResult {
    let fixture = fixture(true)?;
    issue_173(&fixture)?;
    let write = source(EntityAction::Write);
    let shared = under(&["a", "b"]);
    let before = AccessPolicy::revision(fixture.permissions.as_ref());
    let cached = access(&fixture, "alice")?;
    assert!(Arc::ptr_eq(&cached, &access(&fixture, "alice")?));
    assert!(!cached.allows(write, &shared));

    apply_grants(
        &fixture,
        vec![grant(project("b"), member("alice"), &source_scopes())],
    )?;
    assert_ne!(AccessPolicy::revision(fixture.permissions.as_ref()), before);
    assert!(access(&fixture, "alice")?.allows(write, &shared));
    assert!(!access(&fixture, "bob")?.allows(write, &shared));
    Ok(())
}

/// Once a grant change is accepted, every access read sees it, and so does
/// every reader that reads access again only when the policy revision moves,
/// as an open subscription does, while other threads read access during the
/// change. The revision used to move before the policy was rebuilt, so a
/// concurrent read kept the old access under the new revision: a revoked
/// member kept access and a new grant read as none until the next change.
#[test]
fn accepted_grant_changes_reach_concurrent_readers() -> TestResult {
    const READERS: usize = 4;
    const CHANGES: usize = 200;
    let fixture = fixture(true)?;
    issue_173(&fixture)?;
    let write = source(EntityAction::Write);
    let shared = under(&["a", "b"]);
    let PermissionGrantChange::Upsert(row) = grant(project("b"), member("alice"), &source_scopes())
    else {
        return Err("the grant fixture is an upsert".into());
    };
    let stop = Arc::new(AtomicBool::new(false));
    // The revision each reader last settled on and whether alice could write then.
    let settled = Arc::new(Mutex::new(vec![None::<(u64, bool)>; READERS]));
    let readers = (0..READERS)
        .map(|reader| {
            let (permissions, stop, settled) =
                (fixture.permissions.clone(), stop.clone(), settled.clone());
            let alice = identity("alice")?;
            Ok(thread::spawn(move || {
                let shared = under(&["a", "b"]);
                let mut seen = None;
                while !stop.load(Ordering::Acquire) {
                    let revision = AccessPolicy::revision(permissions.as_ref());
                    if seen == Some(revision) {
                        thread::yield_now();
                        continue;
                    }
                    let allowed = permissions.access(&alice).allows(write, &shared);
                    if AccessPolicy::revision(permissions.as_ref()) == revision {
                        seen = Some(revision);
                        if let Some(slot) = settled
                            .lock()
                            .ok()
                            .as_mut()
                            .and_then(|settled| settled.get_mut(reader))
                        {
                            *slot = Some((revision, allowed));
                        }
                    }
                }
            }))
        })
        .collect::<TestResult<Vec<_>>>()?;

    let mut stale = Vec::new();
    for change in 0..CHANGES {
        let granted = change.is_multiple_of(2);
        apply_grants(
            &fixture,
            vec![if granted {
                PermissionGrantChange::Upsert(row.clone())
            } else {
                PermissionGrantChange::Delete(PermissionGrant::id_for(&row.resource, &row.subject))
            }],
        )?;
        if access(&fixture, "alice")?.allows(write, &shared) != granted {
            stale.push((change, "read"));
        }
        let revision = AccessPolicy::revision(fixture.permissions.as_ref());
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(10))
            .ok_or("deadline")?;
        loop {
            let readers = settled.lock().map_err(|_| "a reader panicked")?.clone();
            if readers
                .iter()
                .all(|reader| reader.is_some_and(|(seen, _)| seen >= revision))
            {
                if readers
                    .iter()
                    .flatten()
                    .any(|(_, allowed)| *allowed != granted)
                {
                    stale.push((change, "settled reader"));
                }
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("readers never settled on revision {revision}").into());
            }
            thread::yield_now();
        }
    }
    stop.store(true, Ordering::Release);
    for reader in readers {
        reader.join().map_err(|_| "a reader panicked")?;
    }
    assert!(
        stale.is_empty(),
        "{} stale outcomes over {CHANGES} changes, first {:?}",
        stale.len(),
        stale.first()
    );
    Ok(())
}

/// Under `TokenScopes` the compiled access must grant nothing the operation
/// policy (`SnapshotPolicy`) refuses. Every combination of role rules and
/// token scopes over a parent and a child type is compared, including a
/// token naming only the parent while the rule names only the child.
#[test]
fn token_scopes_grant_no_more_than_the_operation_policy() -> TestResult {
    let fixture = fixture_in(false, CredentialScopeMode::TokenScopes)?;
    let read = |entity_type| EntityScope {
        entity_type,
        action: EntityAction::Read,
    };
    let scopes = [
        read(RowAccessProject::ENTITY_NAME_STATIC),
        read(RowAccessScene::ENTITY_NAME_STATIC),
    ];
    let subsets: Vec<Vec<String>> = (0..4_usize)
        .map(|bits| {
            scopes
                .iter()
                .enumerate()
                .filter(|(i, _)| bits & (1 << i) != 0)
                .map(|(_, scope)| scope.to_string())
                .collect()
        })
        .collect();
    let mut changes = Vec::new();
    for (i, rules) in subsets.iter().enumerate() {
        let (principal, role_id) = (format!("u{i}"), format!("r{i}"));
        changes.extend([
            user(&principal),
            role(&role_id, rules),
            assign(&role_id, &principal),
        ]);
    }
    apply(&fixture, changes)?;

    let request = AuthorizationRequest::Discover {
        kind: OperationKind::Query,
        operation: "fixture",
    };
    let mut granted = 0;
    for i in 0..subsets.len() {
        for token in &subsets {
            let mut caller = identity(&format!("u{i}"))?;
            caller.scopes.clone_from(token);
            let access = fixture.permissions.access(&caller);
            for scope in scopes {
                let operation = PermissionCatalog::registered()
                    .authorize_scope(scope, |candidate| {
                        ScopePolicy::decision(
                            fixture.permissions.as_ref(),
                            &caller,
                            candidate,
                            request,
                        )
                    })
                    .is_ok();
                let row = access.allows(scope, &Content::Unprotected);
                assert_eq!(row, access.may_attempt(scope), "u{i} {token:?} {scope}");
                assert!(
                    !row || operation,
                    "rule set {i}, token {token:?}: {scope} broadened"
                );
                granted += usize::from(row);
            }
        }
    }
    // Project:read in rule and token grants Scene:read by inheritance.
    let mut caller = identity("u1")?;
    caller.scopes = vec![scopes[0].to_string()];
    assert!(
        fixture
            .permissions
            .access(&caller)
            .allows(scopes[1], &Content::Unprotected)
    );
    // Only the child in the rule, only the parent in the token: nothing.
    let mut caller = identity("u2")?;
    caller.scopes = vec![scopes[0].to_string()];
    assert!(
        !fixture
            .permissions
            .access(&caller)
            .allows(scopes[1], &Content::Unprotected)
    );
    assert!(granted > 0);
    Ok(())
}

#[test]
fn anonymous_grant_is_additive_and_revocable_without_exposing_everyone() -> TestResult {
    let f = fixture(true)?;
    let read = source(EntityAction::Read);
    let write = source(EntityAction::Write);
    let guest = || {
        f.permissions
            .row_access(None)
            .ok_or("missing anonymous policy")
    };
    apply(
        &f,
        vec![
            role(RoleKey::ANONYMOUS, &[]),
            role(RoleKey::EVERYONE, &[write.to_string()]),
        ],
    )?;
    let public = grant(
        project("a"),
        PermissionGrantSubject::Role(RoleKey::ANONYMOUS.into()),
        &[read.to_string()],
    );
    let PermissionGrantChange::Upsert(row) = &public else {
        return Err("expected an upsert".into());
    };
    let id = PermissionGrant::id_for(&row.resource, &row.subject);
    assert!(!guest()?.allows(read, &under(&["a"])));
    apply_grants(
        &f,
        vec![
            public,
            grant(
                project("b"),
                PermissionGrantSubject::Role(RoleKey::EVERYONE.into()),
                &[read.to_string()],
            ),
        ],
    )?;
    let access_before = guest()?;
    assert!(access_before.allows(read, &under(&["a"])));
    assert!(!access_before.allows(write, &under(&["a"])));
    assert!(!access_before.allows(read, &under(&["b"])));
    let signed = access(&f, "alice")?;
    assert!(signed.allows(read, &under(&["a"])));
    assert!(signed.allows(read, &under(&["b"])));
    apply_grants(&f, vec![PermissionGrantChange::Delete(id)])?;
    assert!(!guest()?.allows(read, &under(&["a"])));
    assert!(!access(&f, "alice")?.allows(read, &under(&["a"])));
    Ok(())
}

/// The history of rows is given out by one operation for every type, so no
/// grant on a type covers it. The stock policy refuses it to everybody, and
/// an application that serves it says so in a policy of its own.
#[test]
fn the_stock_policy_gives_nobody_the_history_operation() -> TestResult {
    use myko::query::{EntityHistory, QueryIdStatic};

    let fixture = fixture(true)?;
    let scopes: Vec<String> = [EntityAction::Read, EntityAction::Write]
        .map(|action| {
            EntityScope {
                entity_type: RowAccessProject::ENTITY_NAME_STATIC,
                action,
            }
            .to_string()
        })
        .to_vec();
    apply(
        &fixture,
        vec![
            user("alice"),
            user("bob"),
            role(EDITOR, &scopes),
            assign(EDITOR, "bob"),
        ],
    )?;
    apply_grants(
        &fixture,
        vec![grant(project("a"), member("alice"), &scopes)],
    )?;
    let query = EntityHistory::for_entity::<RowAccessScene>("s");
    let arguments = serde_json::to_value(&query)?;
    for subject in ["alice", "bob", "admin"] {
        let session = AuthSession::new(identity(subject)?, fixture.authorizer.clone());
        let asked = session.authorize(AuthorizationRequest::Execute {
            kind: OperationKind::Query,
            operation: EntityHistory::query_id_static().as_ref(),
            arguments: &arguments,
        });
        assert_eq!(asked, Err(AuthError::Forbidden), "{subject}");
    }
    Ok(())
}
