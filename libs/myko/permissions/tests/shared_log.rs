//! Two hosts that edit permissions through one shared log.
//!
//! Intent: an edit two hosts make at one revision is accepted on one host only,
//! an acknowledged edit is in the log, and one row and subject have one grant
//! whichever host adds it.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::{
        CheckedPersistError, EventRecord, MykoServerContext, PersistError, Persister, RevisionGuard,
    },
    wire::{MEvent, MEventType},
};
use myko_auth::{
    AuthSession, AuthenticatedIdentity, PermissionCatalog, Principal, PrincipalKind,
    ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, ApplyPermissionGrantChanges, CredentialScopeMode,
    MemoryPermissionStorage, OperatorPrincipal, PermissionAuthority, PermissionAuthorityId,
    PermissionChange, PermissionChangeResult, PermissionEffect, PermissionGrant,
    PermissionGrantChange, PermissionGrantSubject, PermissionGrantee, PermissionPrincipal,
    PermissionPrincipalId, PermissionPrincipalKind, PermissionResource, PermissionRole,
    PermissionRoleBinding, PermissionRule, PermissionSnapshot, Permissions, SUPERADMIN_ROLE_ID,
    bootstrap,
};
use myko_server::MykoServer;
use serde_json::Value;

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct SharedLogProject {
        pub name: String,
    }
}
use project::SharedLogProject;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// What every host's database holds: rows in commit order, and the check
/// Postgres makes before it inserts a guarded batch.
#[derive(Default)]
struct Log {
    rows: Mutex<Vec<EventRecord>>,
}

impl Log {
    fn newest_revision(&self, entity_type: &str, item_id: &str) -> Option<u64> {
        let rows = self
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rows.iter()
            .rev()
            .find(|row| {
                row.event.item_type.as_ref() == entity_type
                    && row.event.item.get("id").and_then(Value::as_str) == Some(item_id)
            })
            .filter(|row| row.event.change_type == MEventType::SET)
            .and_then(|row| row.event.item.get("revision").and_then(Value::as_u64))
    }
}

struct LogPersister(Arc<Log>);

impl Persister for LogPersister {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(EventRecord {
                event,
                provenance: None,
            });
        Ok(())
    }

    fn tails_own_rows(&self) -> bool {
        true
    }

    fn persist_checked(
        &self,
        records: Vec<EventRecord>,
        guard: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        let mut rows = self
            .0
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let actual = rows
            .iter()
            .rev()
            .find(|row| {
                row.event.item_type == guard.entity_type
                    && row.event.item.get("id").and_then(Value::as_str)
                        == Some(guard.item_id.as_ref())
            })
            .filter(|row| row.event.change_type == MEventType::SET)
            .and_then(|row| row.event.item.get("revision").and_then(Value::as_u64));
        if actual != guard.expected {
            return Err(CheckedPersistError::Conflict { actual });
        }
        rows.extend(records);
        drop(rows);
        Ok(())
    }
}

struct Host {
    _server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    permissions: Arc<Permissions>,
    authorizer: Arc<ScopedAuthorizer>,
    cursor: usize,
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

fn host(log: &Arc<Log>) -> TestResult<Host> {
    let server = Arc::new(
        MykoServer::builder()
            .with_default_persister(Arc::new(LogPersister(log.clone())))
            .build(),
    );
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
    permissions.attach(context.clone())?;
    let authorizer = Arc::new(ScopedAuthorizer::new(permissions.clone()));
    Ok(Host {
        _server: server,
        context,
        permissions,
        authorizer,
        cursor: 0,
    })
}

/// Apply what the other hosts wrote since this host last looked, as a tail
/// does, and what this host wrote too.
fn tail(host: &mut Host, log: &Log) {
    let rows = log
        .rows
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for row in rows.iter().skip(host.cursor) {
        host.context.apply_logged(&row.event);
    }
    host.cursor = rows.len();
}

fn two_hosts(log: &Arc<Log>) -> TestResult<(Host, Host)> {
    let mut first = host(log)?;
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
    assert!(first.permissions.import_from(&seed)?);
    tail(&mut first, log);
    let mut second = host(log)?;
    tail(&mut second, log);
    Ok((first, second))
}

fn accepted(host: &Host) -> TestResult<Arc<PermissionSnapshot>> {
    host.permissions
        .snapshot()?
        .ok_or_else(|| "snapshot missing".into())
}

fn run(
    host: &Host,
    command_id: &str,
    execute: impl FnOnce(CommandContext) -> Result<PermissionChangeResult, CommandError>,
) -> Result<PermissionChangeResult, String> {
    let session = AuthSession::new(
        identity("admin").map_err(|error| error.to_string())?,
        host.authorizer.clone(),
    );
    let request = RequestContext::from_client(
        "fixture-tx".into(),
        "fixture-client".into(),
        host.context.host_id,
    )
    .with_auth(Some(session));
    execute(CommandContext::new(
        command_id.into(),
        Arc::new(request),
        host.context.clone(),
    ))
    .map_err(|error| error.message)
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}

fn role(id: &str) -> PermissionChange {
    PermissionChange::UpsertRole(PermissionRole {
        id: id.into(),
        authority_id: authority(),
        name: id.into(),
        enabled: true,
        rules: vec![PermissionRule {
            scope: PermissionCatalog::registered()
                .scopes()
                .next()
                .map(|scope| scope.to_string())
                .unwrap_or_default(),
            effect: PermissionEffect::Allow,
        }],
    })
}

fn apply_at(
    host: &Host,
    expected_revision: u64,
    changes: Vec<PermissionChange>,
) -> Result<PermissionChangeResult, String> {
    run(host, "ApplyPermissionChanges", |context| {
        ApplyPermissionChanges {
            expected_revision,
            changes,
            reason: "shared log fixture".into(),
        }
        .execute(context)
    })
}

#[test]
fn two_hosts_editing_at_one_revision_cannot_both_succeed() -> TestResult {
    let log = Arc::new(Log::default());
    let (mut a, mut b) = two_hosts(&log)?;
    let start = accepted(&a)?.authority.revision;
    assert_eq!(accepted(&b)?.authority.revision, start);

    let won = apply_at(&a, start, vec![role("from-a")])?;
    let lost = apply_at(&b, start, vec![role("from-b")]);
    assert_eq!(won.revision, start + 1);
    let message = lost
        .err()
        .ok_or("the second edit at one revision is refused")?;
    assert!(message.contains("revision conflict"), "{message}");
    assert_eq!(
        log.newest_revision(PermissionAuthority::ENTITY_NAME_STATIC, AUTHORITY_ID),
        Some(start + 1),
        "only the accepted edit is in the log"
    );
    assert_eq!(
        accepted(&b)?.authority.revision,
        start,
        "the refused edit was not applied on the host that made it"
    );
    assert!(
        b.permissions.snapshot().is_ok(),
        "a lost race does not take the host's policy down"
    );

    tail(&mut b, &log);
    tail(&mut a, &log);
    let retry = apply_at(&b, start + 1, vec![role("from-b")])?;
    tail(&mut a, &log);
    tail(&mut b, &log);
    assert_eq!(retry.revision, start + 2);
    assert_eq!(accepted(&a)?.document, accepted(&b)?.document);
    assert!(
        accepted(&a)?
            .document
            .roles
            .iter()
            .any(|role| role.name == "from-a")
    );
    assert!(
        accepted(&a)?
            .document
            .roles
            .iter()
            .any(|role| role.name == "from-b")
    );
    Ok(())
}

#[test]
fn an_acknowledged_edit_is_in_the_log_when_the_command_returns() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, _) = two_hosts(&log)?;
    let start = accepted(&a)?.authority.revision;
    apply_at(&a, start, vec![role("durable")])?;
    assert_eq!(
        log.newest_revision(PermissionAuthority::ENTITY_NAME_STATIC, AUTHORITY_ID),
        Some(start + 1)
    );
    let logged_role = log
        .rows
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|row| row.event.item.get("name").and_then(Value::as_str) == Some("durable"));
    assert!(
        logged_role,
        "the changed row is in the log with its authority row"
    );
    Ok(())
}

/// The rows every host has written, as `(entity type, change)`.
fn logged(log: &Log) -> Vec<(String, MEventType)> {
    log.rows
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|row| (row.event.item_type.to_string(), row.event.change_type))
        .collect()
}

#[test]
fn an_edit_logs_the_changed_rows_and_an_authority_row_without_the_policy() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, _) = two_hosts(&log)?;
    let start = accepted(&a)?.authority.revision;
    let before = logged(&log).len();
    apply_at(&a, start, vec![role("one-row")])?;

    let rows = log
        .rows
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .skip(before)
        .map(|row| row.event.clone())
        .collect::<Vec<_>>();
    let [first, second] = rows.as_slice() else {
        return Err(format!("one edit of one role wrote {} rows", rows.len()).into());
    };
    let (authority_row, role_row) =
        if first.item_type.as_ref() == PermissionAuthority::ENTITY_NAME_STATIC {
            (first, second)
        } else {
            (second, first)
        };
    assert_eq!(
        role_row.item_type.as_ref(),
        PermissionRole::ENTITY_NAME_STATIC
    );
    assert_eq!(
        first.tx, second.tx,
        "the edit and its revision are one transaction"
    );
    let mut fields = authority_row
        .item
        .as_object()
        .ok_or("the authority row is an object")?
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    fields.sort_unstable();
    assert_eq!(
        fields,
        ["actor", "changeId", "id", "mode", "reason", "revision"],
        "the authority row holds what the policy has one of, and no record"
    );
    Ok(())
}

/// Two administrators, each removed on another host at one revision. Each
/// host's own check finds the other administrator still bound.
#[test]
fn two_hosts_cannot_remove_the_last_two_administrators_between_them() -> TestResult {
    let log = Arc::new(Log::default());
    let (mut a, mut b) = two_hosts(&log)?;
    let start = accepted(&a)?.authority.revision;
    apply_at(
        &a,
        start,
        vec![
            PermissionChange::UpsertPrincipal(PermissionPrincipal {
                id: "second".into(),
                authority_id: authority(),
                issuer: "fixture".into(),
                subject: "second".into(),
                kind: PermissionPrincipalKind::User,
                enabled: true,
                name: "second".into(),
                email: None,
            }),
            PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
                id: "second-administers".into(),
                authority_id: authority(),
                role_id: SUPERADMIN_ROLE_ID.into(),
                grantee: PermissionGrantee::Principal("second".into()),
            }),
        ],
    )?;
    tail(&mut a, &log);
    tail(&mut b, &log);
    let both = start + 1;
    let first_binding = accepted(&a)?
        .document
        .bindings
        .iter()
        .find(|binding| binding.id.as_ref() != "second-administers")
        .map(|binding| binding.id.clone())
        .ok_or("the bootstrap administrator is bound")?;

    apply_at(
        &a,
        both,
        vec![PermissionChange::DeleteRoleBinding(
            "second-administers".into(),
        )],
    )?;
    let written = logged(&log);
    let lost = apply_at(
        &b,
        both,
        vec![PermissionChange::DeleteRoleBinding(first_binding.clone())],
    );
    let message = lost.err().ok_or("the second removal is refused")?;
    assert!(message.contains("revision conflict"), "{message}");
    assert_eq!(
        logged(&log),
        written,
        "the refused edit wrote no row, not even its binding's delete"
    );

    tail(&mut a, &log);
    tail(&mut b, &log);
    let retried = apply_at(
        &b,
        both + 1,
        vec![PermissionChange::DeleteRoleBinding(first_binding)],
    );
    let message = retried
        .err()
        .ok_or("removing the last administrator is refused")?;
    assert!(message.contains("administrator"), "{message}");
    assert_eq!(logged(&log), written, "the refused retry wrote no row");
    for host in [&a, &b] {
        let policy = accepted(host)?;
        assert_eq!(policy.authority.revision, both + 1);
        assert_eq!(
            policy
                .document
                .bindings
                .iter()
                .filter(|binding| binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
                .count(),
            1,
            "one administrator is still bound on every host"
        );
    }
    Ok(())
}

use myko_auth::EntityAction as Action;

fn project_grant(id: &str, allow: &[Action]) -> PermissionGrantChange {
    PermissionGrantChange::Upsert(PermissionGrant {
        id: id.into(),
        authority_id: authority(),
        resource: PermissionResource {
            entity_type: SharedLogProject::ENTITY_NAME_STATIC.into(),
            id: "p1".into(),
        },
        subject: PermissionGrantSubject::Principal(PermissionPrincipalId::from("alice")),
        allow: allow
            .iter()
            .map(|action| {
                myko_auth::EntityScope {
                    entity_type: SharedLogProject::ENTITY_NAME_STATIC,
                    action: *action,
                }
                .to_string()
            })
            .collect(),
    })
}

fn grants_at(
    host: &Host,
    expected_revision: u64,
    changes: Vec<PermissionGrantChange>,
) -> Result<PermissionChangeResult, String> {
    run(host, "ApplyPermissionGrantChanges", |context| {
        ApplyPermissionGrantChanges {
            expected_revision,
            changes,
            reason: "shared log fixture".into(),
        }
        .execute(context)
    })
}

#[test]
fn grants_two_hosts_add_for_one_row_and_subject_are_one_row() -> TestResult {
    let log = Arc::new(Log::default());
    let (mut a, mut b) = two_hosts(&log)?;
    let alice = PermissionChange::UpsertPrincipal(PermissionPrincipal {
        email: None,
        id: "alice".into(),
        authority_id: authority(),
        issuer: "fixture".into(),
        subject: "alice".into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: "alice".into(),
    });
    let start = accepted(&a)?.authority.revision;
    apply_at(&a, start, vec![alice])?;
    tail(&mut b, &log);
    tail(&mut a, &log);
    let revision = accepted(&a)?.authority.revision;

    // Each host's client names its own random id, as an editor would.
    grants_at(
        &a,
        revision,
        vec![project_grant("random-a", &[Action::Read])],
    )?;
    tail(&mut b, &log);
    grants_at(
        &b,
        revision + 1,
        vec![project_grant("random-b", &[Action::Read, Action::Write])],
    )?;
    tail(&mut a, &log);
    tail(&mut b, &log);

    let grants = accepted(&a)?.document.grants.clone();
    assert_eq!(grants.len(), 1, "{grants:?}");
    assert_eq!(
        grants.first().map(|grant| grant.id.clone()),
        Some(PermissionGrant::id_for(
            &PermissionResource {
                entity_type: SharedLogProject::ENTITY_NAME_STATIC.into(),
                id: "p1".into(),
            },
            &PermissionGrantSubject::Principal(PermissionPrincipalId::from("alice")),
        ))
    );
    assert_eq!(accepted(&b)?.document, accepted(&a)?.document);
    Ok(())
}
