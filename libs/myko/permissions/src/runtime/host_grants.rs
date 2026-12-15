//! Grants written by the host application rather than by a signed-in caller.
//!
//! A host that creates a securable row has to give its creator access before
//! the creator's own write is checked, and no caller holds the permission to do
//! that. These calls are the host's way in: they skip the caller authorization
//! of the admin commands and nothing else.

use super::Permissions;
use crate::{
    engine,
    error::{PermissionError, PermissionResult},
    model::{
        AUTHORITY_ID, PermissionAuditActor, PermissionAuthority, PermissionAuthorityId,
        PermissionChangeMode, PermissionChangeResult, PermissionGrant, PermissionGrantSubject,
        PermissionPrincipal, PermissionPrincipalId, PermissionPrincipalKind, PermissionResource,
        PermissionRole, PermissionRoleId, derived_principal_id,
    },
};
use myko_auth::RoleKey;
use std::collections::BTreeSet;

/// How many times a call re-reads the policy after another writer wins the
/// compare-and-swap before it gives up with [`PermissionError::Busy`].
const ATTEMPTS: usize = 8;
const MAX_REASON_BYTES: usize = 4096;

/// Who a host grant is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostGrantSubject {
    /// Every signed-in caller. The `@everyone` role record is created when a
    /// grant names it, because a grant needs a role record to point at.
    Everyone,
    /// A role that already has a record.
    Role(PermissionRoleId),
    /// A principal that already has a record.
    Principal(PermissionPrincipalId),
    /// A user identified by their token's issuer and subject. A user with no
    /// principal record yet is recorded, enabled and with no other access.
    User(HostGrantUser),
}

/// A signed-in user as the host knows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostGrantUser {
    pub issuer: String,
    pub subject: String,
    /// Verified email, recorded only when the user has no principal record.
    pub email: Option<String>,
    /// Display name, recorded only when the user has no principal record;
    /// the email or the subject stands in when absent.
    pub name: Option<String>,
}

/// The subject a grant row names, and the records it needs to exist.
struct Resolved {
    subject: PermissionGrantSubject,
    principal: Option<PermissionPrincipal>,
    role: Option<PermissionRole>,
}

fn resolve(
    document: &crate::PermissionDocument,
    subject: &HostGrantSubject,
) -> PermissionResult<Resolved> {
    let bare = |subject| Resolved {
        subject,
        principal: None,
        role: None,
    };
    Ok(match subject {
        HostGrantSubject::Role(id) => bare(PermissionGrantSubject::Role(id.clone())),
        HostGrantSubject::Principal(id) => bare(PermissionGrantSubject::Principal(id.clone())),
        HostGrantSubject::Everyone => {
            let id = PermissionRoleId::from(RoleKey::EVERYONE);
            let mut resolved = bare(PermissionGrantSubject::Role(id.clone()));
            if !document.roles.iter().any(|role| role.id == id) {
                resolved.role = Some(PermissionRole {
                    id,
                    authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                    name: RoleKey::EVERYONE.into(),
                    enabled: true,
                    rules: Vec::new(),
                });
            }
            resolved
        }
        HostGrantSubject::User(user) => {
            // A principal recorded before ids were derived keeps its own id.
            if let Some(existing) = document
                .principals
                .iter()
                .find(|row| row.issuer == user.issuer && row.subject == user.subject)
            {
                if existing.kind != PermissionPrincipalKind::User {
                    return Err(PermissionError::Invalid(
                        "host grant names a user, but the principal is not one".into(),
                    ));
                }
                bare(PermissionGrantSubject::Principal(existing.id.clone()))
            } else {
                let id = derived_principal_id(&user.issuer, &user.subject);
                let email = user.email.as_deref().and_then(engine::normalize_email);
                let mut resolved = bare(PermissionGrantSubject::Principal(id.clone()));
                resolved.principal = Some(PermissionPrincipal {
                    id,
                    authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                    issuer: user.issuer.clone(),
                    subject: user.subject.clone(),
                    kind: PermissionPrincipalKind::User,
                    enabled: true,
                    name: user
                        .name
                        .clone()
                        .or_else(|| email.clone())
                        .unwrap_or_else(|| user.subject.clone()),
                    email,
                });
                resolved
            }
        }
    })
}

/// The ID of the grant of one subject on one row.
///
/// It is a UUID v5 of the row and the subject, so hosts that write the same
/// grant at the same time, such as hosts sharing one event log, write one
/// grant rather than two.
#[must_use]
pub fn grant_id(resource: &PermissionResource, subject: &PermissionGrantSubject) -> String {
    const NAMESPACE: uuid::Uuid = uuid::uuid!("6f1d0f3e-5b8a-4c51-9a57-2f9e1c0d7a42");
    let subject = match subject {
        PermissionGrantSubject::Role(id) => format!("role\u{1f}{id}"),
        PermissionGrantSubject::Principal(id) => format!("principal\u{1f}{id}"),
    };
    // Lengths prefix the free text, so no row and subject pair can spell the
    // same name as another.
    let name = format!(
        "{}:{}\u{1f}{}:{}\u{1f}{subject}",
        resource.entity_type.len(),
        resource.entity_type,
        resource.id.len(),
        resource.id
    );
    uuid::Uuid::new_v5(&NAMESPACE, name.as_bytes()).to_string()
}

/// The checks a caller's edit passes, so a host grant cannot leave a policy
/// that an administrator's edit would be refused for.
fn accept(
    before: Option<&crate::PermissionDocument>,
    after: &crate::PermissionDocument,
    superadmin_configured: bool,
) -> PermissionResult<()> {
    engine::validate(after, false)?;
    // A scope the catalog does not know is refused only when this edit
    // introduces it, so a policy that already holds one stays editable.
    let stale = before.map(engine::unknown_scopes).unwrap_or_default();
    if let Some(scope) = engine::unknown_scopes(after).difference(&stale).next() {
        return Err(PermissionError::Invalid(format!(
            "unknown permission scope: {scope}"
        )));
    }
    if engine::locks_out(before, after, superadmin_configured) {
        return Err(PermissionError::LockedOut);
    }
    Ok(())
}

impl Permissions {
    /// Set what `subject` is allowed on `resource` to exactly `allow`; an empty
    /// set removes the grant. The grant's id derives from the row and subject.
    ///
    /// The call waits for the permission lock and retries when another writer
    /// wins. A call that changes nothing writes nothing, so a retry after a
    /// lost response is safe. The edit passes the same validation, unknown-scope,
    /// record-cap and lockout checks as a caller's, and is recorded as
    /// `Operator { identity: "host: <reason>" }`.
    ///
    /// A [`HostGrantSubject::User`] with no principal record is recorded in the
    /// same edit, and so is the `@everyone` role for [`HostGrantSubject::Everyone`].
    /// Neither is recorded for a removal.
    ///
    /// # Errors
    /// Invalid input, a missing role or principal, the record cap, a change that
    /// would leave no administrator, storage failure, or [`PermissionError::Busy`]
    /// after repeated conflicts.
    pub fn set_grant_as_host(
        &self,
        resource: &PermissionResource,
        subject: &HostGrantSubject,
        allow: &[String],
        reason: &str,
    ) -> PermissionResult<PermissionChangeResult> {
        if reason.trim().is_empty()
            || reason.len() > MAX_REASON_BYTES
            || reason.chars().any(char::is_control)
        {
            return Err(PermissionError::Invalid("invalid host grant reason".into()));
        }
        let mut wanted = Vec::with_capacity(allow.len());
        for scope in allow {
            if !wanted.contains(scope) {
                wanted.push(scope.clone());
            }
        }
        let _gate = self.0.gate.lock().map_err(|_| PermissionError::Detached)?;
        for _ in 0..ATTEMPTS {
            self.refresh_locked()?;
            let current = self.effective()?;
            let stored = (current.revision != 0).then_some(current.revision);
            let mut document = current.document.clone();
            let resolved = resolve(&document, subject)?;
            let existing = document
                .grants
                .iter()
                .position(|grant| grant.resource == *resource && grant.subject == resolved.subject);
            match (existing, wanted.is_empty()) {
                (Some(index), true) => {
                    document.grants.remove(index);
                }
                (None, true) => {}
                (Some(index), false) => {
                    if let Some(grant) = document.grants.get_mut(index)
                        && grant.allow.iter().collect::<BTreeSet<_>>()
                            != wanted.iter().collect::<BTreeSet<_>>()
                    {
                        grant.allow.clone_from(&wanted);
                    }
                }
                (None, false) => {
                    document.principals.extend(resolved.principal);
                    document.roles.extend(resolved.role);
                    document.grants.push(PermissionGrant {
                        id: grant_id(resource, &resolved.subject).into(),
                        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                        resource: resource.clone(),
                        subject: resolved.subject,
                        allow: wanted.clone(),
                    });
                }
            }
            if document == current.document {
                return Ok(PermissionChangeResult {
                    revision: current.revision,
                    change_id: current.change_id.clone(),
                });
            }
            accept(
                stored.map(|_| &current.document),
                &document,
                self.superadmin_email().is_some(),
            )?;
            let next = PermissionAuthority {
                id: PermissionAuthorityId::from(AUTHORITY_ID),
                revision: current.revision.checked_add(1).ok_or_else(|| {
                    PermissionError::Invalid("permission revision exhausted".into())
                })?,
                document,
                change_id: uuid::Uuid::new_v4().to_string(),
                actor: PermissionAuditActor::Operator {
                    identity: format!("host: {reason}"),
                },
                reason: reason.into(),
                mode: PermissionChangeMode::Administration,
            };
            match self.0.storage.compare_and_swap(stored, &next) {
                Ok(()) => {
                    let result = PermissionChangeResult {
                        revision: next.revision,
                        change_id: next.change_id.clone(),
                    };
                    self.publish(Some(next))?;
                    return Ok(result);
                }
                Err(PermissionError::Conflict { .. }) => {}
                Err(error) => {
                    self.fail(error.clone());
                    return Err(error);
                }
            }
        }
        Err(PermissionError::Busy)
    }

    /// Every grant on `resource`, ordered by ID. Grants on rows above or below
    /// it are not included.
    ///
    /// # Errors
    /// Returns an error while storage is unavailable or invalid.
    pub fn grants_on(
        &self,
        resource: &PermissionResource,
    ) -> PermissionResult<Vec<PermissionGrant>> {
        let mut grants: Vec<_> = self
            .snapshot()?
            .map(|snapshot| {
                snapshot
                    .document
                    .grants
                    .iter()
                    .filter(|grant| grant.resource == *resource)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        grants.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(grants)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PermissionGrantee, PermissionRoleBinding, SUPERADMIN_ROLE_ID};

    fn administered() -> crate::PermissionDocument {
        let admin = derived_principal_id("issuer", "admin");
        crate::PermissionDocument {
            principals: vec![PermissionPrincipal {
                id: admin.clone(),
                authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                issuer: "issuer".into(),
                subject: "admin".into(),
                kind: PermissionPrincipalKind::User,
                enabled: true,
                name: "admin".into(),
                email: None,
            }],
            bindings: vec![PermissionRoleBinding {
                id: "bind".into(),
                authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                role_id: SUPERADMIN_ROLE_ID.into(),
                grantee: PermissionGrantee::Principal(admin),
            }],
            ..Default::default()
        }
    }

    // A host edit never touches principals or bindings, so the lockout guard
    // cannot be reached through `set_grant_as_host`; this pins that `accept`
    // still applies it if an edit ever could.
    #[test]
    fn accept_refuses_an_edit_that_removes_the_last_administrator() {
        let before = administered();
        let mut after = before.clone();
        after.bindings.clear();
        assert_eq!(
            accept(Some(&before), &after, false),
            Err(PermissionError::LockedOut)
        );
        assert_eq!(accept(Some(&before), &after, true), Ok(()));
    }
}
