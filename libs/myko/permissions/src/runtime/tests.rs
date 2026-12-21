#![allow(clippy::panic_in_result_fn, reason = "assertions report test failures")]

use super::*;
use crate::{
    OperatorPrincipal, PermissionDocument, bootstrap,
    model::{PermissionEffect, PermissionGrantee, PermissionPrincipalKind, PermissionRule},
};
use myko_auth::{EntityAction, EntityScope};
use std::time::SystemTime;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// A reactive store held where the entity store is between holding a changed
/// policy and moving its revision. Observers of the entity store's policy cell
/// are told in no fixed order, so one of them can read access there.
#[derive(Default)]
struct RevisionLags(Mutex<Option<Arc<PermissionSnapshot>>>);
impl PermissionStorage for RevisionLags {
    fn reactive_revision(&self) -> Option<u64> {
        Some(1)
    }
    fn load(&self) -> PermissionResult<Option<PermissionSnapshot>> {
        Ok(self.load_shared()?.map(|policy| policy.as_ref().clone()))
    }
    fn load_shared(&self) -> PermissionResult<Option<Arc<PermissionSnapshot>>> {
        Ok(self
            .0
            .lock()
            .map_err(|_| PermissionError::Detached)?
            .clone())
    }
    fn compare_and_swap(
        &self,
        _expected: Option<u64>,
        next: &PermissionSnapshot,
    ) -> PermissionResult<()> {
        *self.0.lock().map_err(|_| PermissionError::Detached)? = Some(Arc::new(next.clone()));
        Ok(())
    }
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

/// Commits `edit` of the accepted policy as its next revision, as an
/// administration change does once it is authorized.
fn commit(
    storage: &dyn PermissionStorage,
    edit: impl FnOnce(&mut PermissionDocument),
) -> TestResult {
    let current = storage.load_shared()?.ok_or("no accepted policy")?;
    let mut next = current.as_ref().clone();
    edit(&mut next.document);
    next.authority.revision = current
        .authority
        .revision
        .checked_add(1)
        .ok_or("revision")?;
    next.authority.change_id = uuid::Uuid::new_v4().to_string();
    next.authority.mode = PermissionChangeMode::Administration;
    storage.compare_and_swap(Some(current.authority.revision), &next)?;
    Ok(())
}

/// Once a grant change is accepted, access reads it, even before the policy
/// revision moves.
#[test]
fn access_follows_the_accepted_policy_while_its_revision_lags() -> TestResult {
    let storage = Arc::new(RevisionLags::default());
    bootstrap(
        storage.as_ref(),
        OperatorPrincipal {
            issuer: "fixture".into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "admin".into(),
        },
        "fixture-operator",
        "first administrator",
    )?;
    let permissions = Permissions::new(storage.clone(), CredentialScopeMode::LocalGrants);

    let authority = PermissionAuthorityId::from(AUTHORITY_ID);
    let scope = EntityScope {
        entity_type: PermissionGrant::ENTITY_NAME_STATIC,
        action: EntityAction::Read,
    };
    let binding = PermissionRoleBinding {
        id: "grant-reader/alice".into(),
        authority_id: authority.clone(),
        role_id: "grant-reader".into(),
        grantee: PermissionGrantee::Principal("alice".into()),
    };
    commit(storage.as_ref(), |document| {
        document.principals.push(PermissionPrincipal {
            email: None,
            id: "alice".into(),
            authority_id: authority.clone(),
            issuer: "fixture".into(),
            subject: "alice".into(),
            kind: PermissionPrincipalKind::User,
            enabled: true,
            name: "alice".into(),
        });
        document.roles.push(PermissionRole {
            id: "grant-reader".into(),
            authority_id: authority.clone(),
            name: "grant-reader".into(),
            enabled: true,
            rules: vec![PermissionRule {
                scope: scope.to_string(),
                effect: PermissionEffect::Allow,
            }],
        });
    })?;
    let alice = identity("alice")?;
    assert!(!permissions.access(&alice).may_attempt(scope));

    commit(storage.as_ref(), |document| {
        document.bindings.push(binding.clone());
    })?;
    assert!(permissions.access(&alice).may_attempt(scope));

    commit(storage.as_ref(), |document| {
        document.bindings.retain(|row| row.id != binding.id);
    })?;
    assert!(!permissions.access(&alice).may_attempt(scope));
    Ok(())
}
