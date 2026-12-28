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
        PermissionRole, PermissionRoleId, PermissionSnapshot, derived_principal_id,
    },
};
use myko_auth::RoleKey;
use std::collections::BTreeSet;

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

impl Permissions {
    /// Set what `subject` is allowed on `resource` to exactly `allow`; an empty
    /// set removes the grant. The grant's id derives from the row and subject.
    ///
    /// The call waits for the permission lock and retries when another writer
    /// wins. A call that changes nothing writes nothing; a repeat after the
    /// grant was changed or revoked in the meantime sets it again. The edit
    /// passes the same validation, unknown-scope and lockout checks as a
    /// caller's, and is recorded as
    /// `Operator { identity: "host: <reason>" }`. The call returns once the
    /// change is stored, or inside a command at once, which is then answered
    /// after that.
    ///
    /// A [`HostGrantSubject::User`] with no principal record is recorded in the
    /// same edit, and so is the `@everyone` role for [`HostGrantSubject::Everyone`].
    /// Neither is recorded for a removal.
    ///
    /// # Errors
    /// Invalid input, a missing role or principal, a change that would leave no
    /// administrator, or storage failure. A conflicting writer causes a retry,
    /// never an error.
    pub fn set_grant_as_host(
        &self,
        resource: &PermissionResource,
        subject: &HostGrantSubject,
        allow: &[String],
        reason: &str,
    ) -> PermissionResult<PermissionChangeResult> {
        crate::storage::once_stored(self.context().as_deref(), || {
            self.set_host_grant(resource, subject, allow, reason)
        })
    }

    fn set_host_grant(
        &self,
        resource: &PermissionResource,
        subject: &HostGrantSubject,
        allow: &[String],
        reason: &str,
    ) -> PermissionResult<PermissionChangeResult> {
        if reason.trim().is_empty() || reason.chars().any(char::is_control) {
            return Err(PermissionError::Invalid("invalid host grant reason".into()));
        }
        let mut wanted = Vec::with_capacity(allow.len());
        for scope in allow {
            if !wanted.contains(scope) {
                wanted.push(scope.clone());
            }
        }
        let gate = self
            .0
            .gate
            .take_or(0, std::sync::Mutex::lock)
            .map_err(|_| PermissionError::Detached)?;
        super::exclusively(gate, || {
            self.set_host_grant_gated(resource, subject, &wanted, reason)
        })
    }

    fn set_host_grant_gated(
        &self,
        resource: &PermissionResource,
        subject: &HostGrantSubject,
        wanted: &[String],
        reason: &str,
    ) -> PermissionResult<PermissionChangeResult> {
        // Each conflict means another writer committed, so retrying always makes progress.
        loop {
            self.refresh_locked()?;
            let current = self.effective()?;
            let revision = current.authority.revision;
            let stored = (revision != 0).then_some(revision);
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
                        wanted.clone_into(&mut grant.allow);
                    }
                }
                (None, false) => {
                    document.principals.extend(resolved.principal);
                    document.roles.extend(resolved.role);
                    document.grants.push(PermissionGrant {
                        id: PermissionGrant::id_for(resource, &resolved.subject),
                        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                        resource: resource.clone(),
                        subject: resolved.subject,
                        allow: wanted.to_vec(),
                    });
                }
            }
            if document == current.document {
                return Ok(PermissionChangeResult {
                    revision,
                    change_id: current.authority.change_id.clone(),
                });
            }
            engine::validate_edit(&current.document, &document)?;
            if engine::locks_out(
                stored.map(|_| &current.document),
                &document,
                self.superadmin_email().is_some(),
            ) {
                return Err(PermissionError::LockedOut);
            }
            let next = PermissionSnapshot {
                authority: PermissionAuthority {
                    id: PermissionAuthorityId::from(AUTHORITY_ID),
                    revision: revision.checked_add(1).ok_or_else(|| {
                        PermissionError::Invalid("permission revision exhausted".into())
                    })?,
                    change_id: uuid::Uuid::new_v4().to_string(),
                    actor: PermissionAuditActor::Operator {
                        identity: format!("host: {reason}"),
                    },
                    reason: reason.into(),
                    mode: PermissionChangeMode::Administration,
                },
                document,
            };
            match self.0.storage.compare_and_swap(stored, &next) {
                Ok(()) => {
                    let result = PermissionChangeResult {
                        revision: next.authority.revision,
                        change_id: next.authority.change_id.clone(),
                    };
                    self.publish(Some(next))?;
                    return Ok(result);
                }
                // On a shared log the winning edit may not have reached this host yet.
                Err(PermissionError::Conflict { .. }) => std::thread::yield_now(),
                Err(error) => {
                    self.fail(error.clone());
                    return Err(error);
                }
            }
        }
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
