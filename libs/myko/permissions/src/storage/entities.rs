//! Permission policy backed by ordinary Myko entities, queries, and mutations.
use super::{PermissionStorage, PolicyCell, storage_error, validate_next};
use crate::{
    PermissionError, PermissionResult,
    model::{
        AUTHORITY_ID, GetAllPermissionAuthoritys, GetAllPermissionGrants, GetAllPermissionGroups,
        GetAllPermissionMemberships, GetAllPermissionOverrides, GetAllPermissionPrincipals,
        GetAllPermissionRoleBindings, GetAllPermissionRoleRules, GetAllPermissionRoles,
        PermissionAuthority, PermissionDocument, PermissionGrant, PermissionGroup,
        PermissionMembership, PermissionOverride, PermissionPrincipal, PermissionRole,
        PermissionRoleBinding, PermissionRoleRule, PermissionSnapshot,
    },
};
use hyphae::{
    Cell, CellImmutable, CellMap, Gettable, JoinExt, MapExt, Materialize, SubscriptionGuard,
    Watchable,
};
use myko::{
    common::with_id::WithId,
    item::{AnyItem, Eventable},
    request::RequestContext,
    server::{CheckedPersistError, MykoServerContext, RevisionGuard},
};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

type Rows<T> = CellMap<Arc<str>, Arc<T>, CellImmutable>;
struct Queries {
    context: Arc<MykoServerContext>,
    _authorities: Rows<PermissionAuthority>,
    principals: Rows<PermissionPrincipal>,
    groups: Rows<PermissionGroup>,
    memberships: Rows<PermissionMembership>,
    roles: Rows<PermissionRole>,
    bindings: Rows<PermissionRoleBinding>,
    overrides: Rows<PermissionOverride>,
    grants: Rows<PermissionGrant>,
    role_rules: Rows<PermissionRoleRule>,
    snapshot: PolicyCell,
    _in_force: Cell<(), CellImmutable>,
    _subscriptions: Vec<SubscriptionGuard>,
}

#[derive(Default)]
pub struct EntityPermissionStorage {
    queries: Mutex<Option<Arc<Queries>>>,
    commit: Mutex<()>,
    revision: Arc<AtomicU64>,
}
fn rows<T: Clone + WithId>(entries: &[(Arc<str>, Arc<T>)]) -> Vec<T> {
    let mut values = entries
        .iter()
        .map(|(_, row)| row.as_ref().clone())
        .collect::<Vec<_>>();
    values.sort_by_key(WithId::id);
    values
}

/// The accepted snapshot for the current entity rows, or none before bootstrap.
fn accepted(
    authorities: &[(Arc<str>, Arc<PermissionAuthority>)],
    mut document: PermissionDocument,
) -> PermissionResult<Option<Arc<PermissionSnapshot>>> {
    let Some((_, authority)) = authorities
        .iter()
        .find(|(id, _)| id.as_ref() == AUTHORITY_ID)
    else {
        if document.principals.is_empty()
            && document.groups.is_empty()
            && document.memberships.is_empty()
            && document.roles.is_empty()
            && document.bindings.is_empty()
            && document.overrides.is_empty()
            && document.grants.is_empty()
            && document.role_rules.is_empty()
        {
            return Ok(None);
        }
        return Err(PermissionError::Invalid(
            "permission entities have no authority record".into(),
        ));
    };
    // Servers sharing a log can each write a principal for one identity; fold
    // them before validation, which would otherwise refuse the whole policy.
    crate::engine::fold_duplicate_principals(&mut document);
    crate::engine::validate(&document, false)?;
    Ok(Some(Arc::new(PermissionSnapshot {
        authority: authority.as_ref().clone(),
        document,
    })))
}

impl PermissionStorage for EntityPermissionStorage {
    fn attach(&self, context: Arc<MykoServerContext>) -> PermissionResult<()> {
        let mut queries = self.queries.lock().map_err(storage_error)?;
        if let Some(existing) = queries.as_ref() {
            return if Arc::ptr_eq(&existing.context.registry, &context.registry) {
                Ok(())
            } else {
                Err(PermissionError::Invalid(
                    "permission queries already attached to another registry".into(),
                ))
            };
        }
        let request = Arc::new(RequestContext::internal(
            "permission-policy".into(),
            context.host_id,
            "permissions",
        ));
        macro_rules! query {
            ($query:ident) => {
                context.query_map_by_str($query {}, request.clone())
            };
        }
        let authorities = query!(GetAllPermissionAuthoritys);
        let principals = query!(GetAllPermissionPrincipals);
        let groups = query!(GetAllPermissionGroups);
        let memberships = query!(GetAllPermissionMemberships);
        let roles = query!(GetAllPermissionRoles);
        let bindings = query!(GetAllPermissionRoleBindings);
        let overrides = query!(GetAllPermissionOverrides);
        let grants = query!(GetAllPermissionGrants);
        let role_rules = query!(GetAllPermissionRoleRules);
        let snapshot = authorities
            .entries()
            .materialize()
            .join(principals.entries().materialize())
            .materialize()
            .join(groups.entries().materialize())
            .materialize()
            .join(memberships.entries().materialize())
            .materialize()
            .join(roles.entries().materialize())
            .materialize()
            .join(bindings.entries().materialize())
            .materialize()
            .join(overrides.entries().materialize())
            .materialize()
            .join(grants.entries().materialize())
            .materialize()
            .join(role_rules.entries().materialize())
            .materialize()
            .map(
                |(
                    (
                        (
                            (((((authorities, principals), groups), memberships), roles), bindings),
                            overrides,
                        ),
                        grants,
                    ),
                    role_rules,
                )| {
                    let document = PermissionDocument {
                        principals: rows(principals),
                        groups: rows(groups),
                        memberships: rows(memberships),
                        roles: rows(roles),
                        bindings: rows(bindings),
                        overrides: rows(overrides),
                        grants: rows(grants),
                        role_rules: rows(role_rules),
                    };
                    accepted(authorities, document)
                },
            )
            .materialize();
        // The revision moves only once `snapshot` holds the changed policy. A
        // caller that reads the new revision and then the policy must read the
        // new policy, or it keeps the old answer under the new revision until
        // the next change. The row maps' diffs arrive before the joined policy
        // is rebuilt, so they cannot move it.
        let revision = self.revision.clone();
        let subscriptions = vec![snapshot.subscribe(move |_| {
            revision.fetch_add(1, Ordering::AcqRel);
        })];
        let in_force = snapshot.clone().map(|_| ()).materialize();
        context.registry.judge_after(&in_force);
        *queries = Some(Arc::new(Queries {
            _in_force: in_force,
            context,
            _authorities: authorities,
            principals,
            groups,
            memberships,
            roles,
            bindings,
            overrides,
            grants,
            role_rules,
            snapshot,
            _subscriptions: subscriptions,
        }));
        drop(queries);
        Ok(())
    }
    fn reactive_revision(&self) -> Option<u64> {
        Some(self.revision.load(Ordering::Acquire))
    }
    fn watch(&self) -> Option<PolicyCell> {
        let queries = self.queries.lock().ok()?.clone()?;
        Some(queries.snapshot.clone())
    }
    fn load(&self) -> PermissionResult<Option<PermissionSnapshot>> {
        self.load_shared()
            .map(|snapshot| snapshot.map(|value| value.as_ref().clone()))
    }
    fn load_shared(&self) -> PermissionResult<Option<Arc<PermissionSnapshot>>> {
        let queries = self
            .queries
            .lock()
            .map_err(storage_error)?
            .clone()
            .ok_or(PermissionError::Detached)?;
        queries.snapshot.get()
    }
    fn compare_and_swap(
        &self,
        expected: Option<u64>,
        next: &PermissionSnapshot,
    ) -> PermissionResult<()> {
        let _commit = self.commit.lock().map_err(storage_error)?;
        let queries = self
            .queries
            .lock()
            .map_err(storage_error)?
            .clone()
            .ok_or(PermissionError::Detached)?;
        let current = queries.snapshot.get()?;
        if current.as_deref() == Some(next) {
            return Ok(());
        }
        validate_next(expected, current.as_deref(), next)?;
        // The authority row carries no record: each one is written as its own
        // row, and only when this edit changed it.
        let mut upserts: Vec<Arc<dyn AnyItem>> = vec![Arc::new(next.authority.clone())];
        let mut deletes: Vec<Arc<dyn AnyItem>> = Vec::new();
        macro_rules! changes {
            ($field:ident) => {
                let mut kept = HashSet::with_capacity(next.document.$field.len());
                for row in &next.document.$field {
                    let id = row.id();
                    if queries.$field.get_value(&id).as_deref() != Some(row) {
                        upserts.push(Arc::new(row.clone()));
                    }
                    kept.insert(id);
                }
                for row in queries.$field.items_snapshot() {
                    if !kept.contains(&row.id()) {
                        deletes.push(row);
                    }
                }
            };
        }
        changes!(principals);
        changes!(groups);
        changes!(memberships);
        changes!(roles);
        changes!(bindings);
        changes!(overrides);
        changes!(grants);
        changes!(role_rules);
        // One mutation batch keeps reactive observers on the final state. It is written to the
        // shared log first, and only if the authority row there still has `expected`, so two
        // hosts editing at one revision cannot both succeed, and success means committed.
        // Every edit moves the authority row, so the revision an edit was checked against
        // stands for every record the check read.
        queries
            .context
            .replace_batch_any_checked(
                upserts,
                deletes,
                &RevisionGuard {
                    entity_type: PermissionAuthority::ENTITY_NAME_STATIC.into(),
                    item_id: AUTHORITY_ID.into(),
                    expected,
                },
            )
            .map_err(|error| match error {
                CheckedPersistError::Conflict { actual } => {
                    PermissionError::Conflict { expected, actual }
                }
                CheckedPersistError::Failed(error) => storage_error(error),
            })
    }
}
