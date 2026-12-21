//! A log written by 7.12 or earlier, when every authority row also carried the whole
//! policy in a `document` field beside the per-record rows.
//!
//! Intent: such a log loads with no manual step, its rows are the policy
//! whatever the embedded copy says, and the next edit writes an authority row
//! without the copy.
#![allow(clippy::panic_in_result_fn)]

mod support;

use std::sync::{Arc, Mutex, PoisonError};

use myko::{
    event::{MEvent, MEventType},
    item::Eventable,
    server::persister::{PersistError, Persister},
};
use myko_auth::{AuthenticatedIdentity, ScopedAuthorizer};
use myko_permissions::{
    AUTHORITY_ID, AdminEmail, PermissionAuditActor, PermissionAuthority, PermissionAuthorityId,
    PermissionChangeMode, PermissionDocument, PermissionGrantee, PermissionPrincipal,
    PermissionPrincipalKind, PermissionRole, PermissionRoleBinding, SUPERADMIN_ROLE_ID,
    derived_principal_id,
};
use myko_server::MykoServer;
use support::{Host, ISSUER, OWNER, TestResult, identity, role, subject};

const WRITER: &str = "host-on-7.12";

#[derive(Default)]
struct Log(Mutex<Vec<MEvent>>);
impl Log {
    fn events(&self) -> Vec<MEvent> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
struct Writer(Arc<Log>);
impl Persister for Writer {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        Ok(())
    }
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}

fn stored_role(id: &str) -> PermissionRole {
    PermissionRole {
        id: id.into(),
        authority_id: authority(),
        name: id.into(),
        enabled: true,
        rules: vec![],
    }
}

/// The owner as administrator, and one role.
fn policy() -> PermissionDocument {
    let owner = derived_principal_id(ISSUER, &subject(OWNER));
    PermissionDocument {
        principals: vec![PermissionPrincipal {
            id: owner.clone(),
            authority_id: authority(),
            issuer: ISSUER.into(),
            subject: subject(OWNER),
            kind: PermissionPrincipalKind::User,
            enabled: true,
            name: "Owner".into(),
            email: None,
        }],
        roles: vec![stored_role("kept")],
        bindings: vec![PermissionRoleBinding {
            id: "owner-administers".into(),
            authority_id: authority(),
            role_id: SUPERADMIN_ROLE_ID.into(),
            grantee: PermissionGrantee::Principal(owner),
        }],
        ..PermissionDocument::default()
    }
}

/// The authority row as 7.12 wrote it: today's row with the policy embedded.
fn authority_embedding(revision: u64, embedded: &PermissionDocument) -> TestResult<MEvent> {
    let mut item = serde_json::to_value(PermissionAuthority {
        id: authority(),
        revision,
        change_id: "written-by-7.12".into(),
        actor: PermissionAuditActor::Operator {
            identity: "deployment-admin".into(),
        },
        reason: "first administrator".into(),
        mode: PermissionChangeMode::Bootstrap,
    })?;
    item.as_object_mut()
        .ok_or("an authority row is an object")?
        .insert("document".into(), serde_json::to_value(embedded)?);
    Ok(MEvent::set_from_value(
        PermissionAuthority::ENTITY_NAME_STATIC,
        item,
        WRITER,
    ))
}

fn rows(document: &PermissionDocument) -> Vec<MEvent> {
    fn set(row: &impl Eventable) -> MEvent {
        MEvent::from_item(row, MEventType::SET, WRITER)
    }
    document
        .principals
        .iter()
        .map(set)
        .chain(document.roles.iter().map(set))
        .chain(document.bindings.iter().map(set))
        .collect()
}

/// A host started on `stored`, writing to `log`.
fn start(stored: Vec<MEvent>, log: &Arc<Log>) -> TestResult<Host> {
    let server = Arc::new(
        MykoServer::builder()
            .with_default_persister(Arc::new(Writer(log.clone())))
            .build(),
    );
    server.hydrate_snapshot(stored)?;
    Host::attach(0, server)
}

fn loaded(host: &Host) -> TestResult<PermissionDocument> {
    Ok(host
        .permissions
        .snapshot()?
        .ok_or("the stored policy loads")?
        .document
        .clone())
}

#[test]
fn a_log_with_the_embedded_policy_loads_and_the_next_edit_drops_the_copy() -> TestResult {
    let stored = policy();
    let mut log_before = rows(&stored);
    log_before.push(authority_embedding(4, &stored)?);
    let log = Arc::new(Log::default());
    let host = start(log_before.clone(), &log)?;

    assert_eq!(host.revision()?, 4);
    assert_eq!(loaded(&host)?, stored);

    host.administer(OWNER, vec![role("added-after-upgrade")])?;
    let written = log.events();
    let authority_row = written
        .iter()
        .find(|event| event.item_type.as_ref() == PermissionAuthority::ENTITY_NAME_STATIC)
        .ok_or("the edit wrote an authority row")?;
    assert_eq!(authority_row.item.get("revision"), Some(&5.into()));
    assert_eq!(
        authority_row.item.get("document"),
        None,
        "the row written after the upgrade carries no policy"
    );
    assert_eq!(written.len(), 2, "the new role and the authority row");

    // A restart reads the old rows and the new ones together.
    let after = loaded(&host)?;
    log_before.extend(written);
    let restarted = start(log_before, &Arc::new(Log::default()))?;
    assert_eq!(restarted.revision()?, 5);
    assert_eq!(loaded(&restarted)?, after);
    assert_eq!(after.roles.len(), 2);
    Ok(())
}

#[test]
fn the_rows_are_the_policy_when_the_embedded_copy_disagrees() -> TestResult {
    let stored = policy();
    let mut embedded = stored.clone();
    embedded.roles = vec![stored_role("only-in-the-copy")];
    embedded.bindings.clear();
    let mut events = rows(&stored);
    events.push(authority_embedding(4, &embedded)?);

    let host = start(events, &Arc::new(Log::default()))?;

    assert_eq!(loaded(&host)?, stored);
    host.administer(OWNER, vec![role("still-administered")])?;
    Ok(())
}

fn administers(host: &Host, identity: &AuthenticatedIdentity) -> bool {
    use myko_auth::{AuthorizationRequest, Authorizer, OperationKind};
    ScopedAuthorizer::new(Arc::new(host.permissions.clone()))
        .authorize(
            identity,
            AuthorizationRequest::Discover {
                kind: OperationKind::Command,
                operation: "ApplyPermissionChanges",
            },
        )
        .is_ok()
}

/// No release wrote this: entity storage has written each record's row since
/// its first version. The copy is not a second source, so the policy is the
/// authority alone and nobody it once named gets in through it.
#[test]
fn an_embedded_copy_with_no_rows_grants_nothing() -> TestResult {
    let host = start(
        vec![authority_embedding(4, &policy())?],
        &Arc::new(Log::default()),
    )?;

    assert_eq!(host.revision()?, 4);
    assert_eq!(loaded(&host)?, PermissionDocument::default());
    assert!(!administers(&host, &identity(OWNER)));

    // The configured superadmin is the way back in, as on any policy with no administrator.
    host.permissions
        .set_superadmin_email(Some(AdminEmail::new("root@example.com")?));
    assert!(administers(&host, &identity("root")));
    host.administer("root", vec![role("restored")])?;
    assert_eq!(host.revision()?, 5);
    Ok(())
}
