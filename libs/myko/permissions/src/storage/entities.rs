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
use hyphae::{CellImmutable, CellMap, JoinExt, MapExt, Materialize};
use myko::{
    common::with_id::WithId,
    item::{AnyItem, Eventable},
    request::RequestContext,
    server::{CheckedPersistError, MykoServerContext, RevisionGuard},
    store::order::{Ordered, Place},
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock},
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
    /// The policy as the delivered rows make it. It tells that the policy
    /// changed. Who decides by the policy reads [`Self::policy`].
    snapshot: PolicyCell,
    /// The policy that [`Self::policy`] last made, with the policy step of
    /// the stores that it was made from.
    kept: Mutex<Option<(u64, Policy)>>,
}

type Policy = PermissionResult<Option<Arc<PermissionSnapshot>>>;

/// The types whose rows the policy is made of.
const POLICY_TYPES: [&str; 9] = [
    PermissionAuthority::ENTITY_NAME_STATIC,
    PermissionPrincipal::ENTITY_NAME_STATIC,
    PermissionGroup::ENTITY_NAME_STATIC,
    PermissionMembership::ENTITY_NAME_STATIC,
    PermissionRole::ENTITY_NAME_STATIC,
    PermissionRoleBinding::ENTITY_NAME_STATIC,
    PermissionOverride::ENTITY_NAME_STATIC,
    PermissionGrant::ENTITY_NAME_STATIC,
    PermissionRoleRule::ENTITY_NAME_STATIC,
];

impl Queries {
    /// The policy that the stored rows make, between steps.
    ///
    /// A step can store a row and the row that takes the right to read it
    /// away. Its rows are in the stores before any of them is delivered, so
    /// a policy that follows the delivery is behind for a while, and a read
    /// on another thread would judge the new row by the old policy. This one
    /// is never behind the stores.
    fn policy(&self) -> Policy {
        let registry = &self.context.registry;
        let step = registry.policy_step();
        if let Some((at, kept)) = self.kept.lock().map_err(storage_error)?.as_ref()
            && *at == step
        {
            return kept.clone();
        }
        // The lock on what is kept is not held over the read, which can wait
        // for a writer.
        let (stored, at) = registry.whole(|whole| {
            let of = |entity_type| whole.rows(entity_type);
            (POLICY_TYPES.map(of), registry.policy_step())
        });
        let [
            authorities,
            principals,
            groups,
            memberships,
            roles,
            bindings,
            overrides,
            grants,
            role_rules,
        ] = stored;
        let authority = typed::<PermissionAuthority>(&authorities)
            .into_iter()
            .find(|authority| authority.id().as_ref() == AUTHORITY_ID);
        let policy = accepted(
            authority.as_ref(),
            PermissionDocument {
                principals: typed(&principals),
                groups: typed(&groups),
                memberships: typed(&memberships),
                roles: typed(&roles),
                bindings: typed(&bindings),
                overrides: typed(&overrides),
                grants: typed(&grants),
                role_rules: typed(&role_rules),
            },
        );
        let mut kept = self.kept.lock().map_err(storage_error)?;
        match kept.as_ref() {
            // Another thread read later than this one.
            Some((newer, _)) if *newer > at => {}
            _ => *kept = Some((at, policy.clone())),
        }
        drop(kept);
        policy
    }
}

pub struct EntityPermissionStorage {
    queries: Mutex<Option<Arc<Queries>>>,
    commit: Ordered<Mutex<()>>,
    /// Set by `attach`, and read for every revision without a lock.
    registry: OnceLock<Arc<myko::store::StoreRegistry>>,
}

impl Default for EntityPermissionStorage {
    fn default() -> Self {
        Self {
            queries: Mutex::default(),
            commit: Ordered::new(Place::Policy, Mutex::default()),
            registry: OnceLock::default(),
        }
    }
}
fn rows<T: Clone + WithId>(entries: &[(Arc<str>, Arc<T>)]) -> Vec<T> {
    let mut values = entries
        .iter()
        .map(|(_, row)| row.as_ref().clone())
        .collect::<Vec<_>>();
    values.sort_by_key(WithId::id);
    values
}

/// The rows of `stored` that are of type `T`, by id.
fn typed<T: Clone + WithId + 'static>(stored: &[Arc<dyn AnyItem>]) -> Vec<T> {
    let mut values = stored
        .iter()
        .filter_map(|row| row.as_any().downcast_ref::<T>().cloned())
        .collect::<Vec<_>>();
    values.sort_by_key(WithId::id);
    values
}

/// The accepted snapshot for the current entity rows, or none before bootstrap.
fn accepted(
    authority: Option<&PermissionAuthority>,
    mut document: PermissionDocument,
) -> PermissionResult<Option<Arc<PermissionSnapshot>>> {
    let Some(authority) = authority else {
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
        authority: authority.clone(),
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
                    let authority = authorities
                        .iter()
                        .find(|(id, _)| id.as_ref() == AUTHORITY_ID)
                        .map(|(_, authority)| authority.as_ref());
                    accepted(authority, document)
                },
            )
            .materialize();
        // The revision is the count of the steps that stored a row of the
        // policy. It moves when such a step starts, and whoever reads the
        // policy after that reads it from the stores once the step is whole.
        context.registry.policy_made_of(&POLICY_TYPES);
        drop(self.registry.set(context.registry.clone()));
        *queries = Some(Arc::new(Queries {
            kept: Mutex::new(None),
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
        }));
        drop(queries);
        Ok(())
    }
    fn reactive_revision(&self) -> Option<u64> {
        Some(
            self.registry
                .get()
                .map_or(0, |registry| registry.policy_step()),
        )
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
        queries.policy()
    }
    fn compare_and_swap(
        &self,
        expected: Option<u64>,
        next: &PermissionSnapshot,
    ) -> PermissionResult<()> {
        let commit = self.commit.take_or(1, Mutex::lock).map_err(storage_error)?;
        crate::runtime::exclusively(commit, || self.swap(expected, next))
    }
}

impl EntityPermissionStorage {
    /// [`PermissionStorage::compare_and_swap`], one at a time.
    fn swap(&self, expected: Option<u64>, next: &PermissionSnapshot) -> PermissionResult<()> {
        let queries = self
            .queries
            .lock()
            .map_err(storage_error)?
            .clone()
            .ok_or(PermissionError::Detached)?;
        let current = queries.policy()?;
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
