//! Explicit broad authenticated access for applications adopting finer grants in stages.
use crate::scopes::{EntityAction, EntityScope, PermissionCatalog};
use crate::{AuthError, AuthenticatedIdentity, AuthorizationRequest, Authorizer};
use std::{collections::BTreeMap, fmt, sync::Arc};

/// Allows every authenticated operation and explicitly public anonymous operations.
///
/// This policy intentionally does not enforce role grants or credential scopes.
/// Select it explicitly, or use it as a fallback outside a protected policy boundary.
pub struct AuthenticatedAccess;
impl Authorizer for AuthenticatedAccess {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn authorize_anonymous(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        match request {
            // Transport dispatch independently validates outstanding command ownership.
            AuthorizationRequest::CommandResult { .. } => Ok(()),
            _ => crate::public_access::authorize(request),
        }
    }
    fn inspects_proposed_events(&self) -> bool {
        false
    }
}

// Row-level access: Who x Capability, joined over a row's Content.
//
// A row action is allowed iff walking the row's ancestry, nearest first, finds a
// verdict for one of the caller's subjects that allows it. Pure: no registry
// lookups beyond the permission catalog, no storage, no async.

/// Stable id of a role, opaque to this crate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleKey(pub Arc<str>);

impl RoleKey {
    /// The built-in role every caller holds without it being listed in [`Who::roles`].
    pub const EVERYONE: &'static str = "@everyone";

    #[must_use]
    pub fn everyone() -> Self {
        Self(Arc::from(Self::EVERYONE))
    }
}

/// Who is asking, after resolution against the permission data.
/// The roles are the only grouping; there is no group concept.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Who {
    pub principal: Arc<str>,
    /// Enabled roles. `@everyone` is implicit and need not be listed.
    pub roles: Arc<[RoleKey]>,
}

/// Subject as named by stored data, before it is matched to a caller.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SubjectRef {
    Principal(Arc<str>),
    Role(RoleKey),
}

/// One side of an overwrite as seen by one caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Subject {
    /// A per-user overwrite. Decisive over every role (Discord member overwrite).
    Principal,
    /// Index into the caller's role list (`@everyone` included).
    Role(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
    Unset,
}

/// Actions per entity type: explicit allows and explicit denies. Anything not
/// mentioned is `Unset` and defers to the next node up the ancestry.
///
/// Lookups follow the catalog's type inheritance: `allow Project:read` answers
/// `Scene:read` unless `Scene:read` is itself mentioned.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Capability {
    allow: Box<[EntityScope]>,
    deny: Box<[EntityScope]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityError {
    Contradiction(EntityScope),
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Contradiction(scope) => write!(f, "scope {scope} is both allowed and denied"),
        }
    }
}

impl std::error::Error for CapabilityError {}

impl Capability {
    /// # Errors
    /// Returns [`CapabilityError::Contradiction`] when a scope is both allowed and denied.
    pub fn new(
        mut allow: Vec<EntityScope>,
        mut deny: Vec<EntityScope>,
    ) -> Result<Self, CapabilityError> {
        allow.sort_unstable();
        allow.dedup();
        deny.sort_unstable();
        deny.dedup();
        if let Some(scope) = allow.iter().find(|s| deny.binary_search(s).is_ok()) {
            return Err(CapabilityError::Contradiction(*scope));
        }
        Ok(Self {
            allow: allow.into(),
            deny: deny.into(),
        })
    }

    #[must_use]
    pub fn verdict(&self, scope: EntityScope) -> Verdict {
        self.verdict_in(PermissionCatalog::registered(), scope)
    }

    /// Breadth-first up the type hierarchy; the nearest level with an explicit
    /// decision answers, and a deny at that level beats an allow.
    fn verdict_in(&self, catalog: &PermissionCatalog, scope: EntityScope) -> Verdict {
        let mut level = vec![scope.entity_type];
        let mut visited = std::collections::BTreeSet::new();
        while !level.is_empty() {
            let mut next = Vec::new();
            let (mut allowed, mut denied) = (false, false);
            for entity_type in level {
                if !visited.insert(entity_type) {
                    continue;
                }
                let candidate = EntityScope {
                    entity_type,
                    action: scope.action,
                };
                if self.deny.binary_search(&candidate).is_ok() {
                    denied = true;
                } else if self.allow.binary_search(&candidate).is_ok() {
                    allowed = true;
                } else {
                    next.extend_from_slice(catalog.parents(entity_type));
                }
            }
            if denied {
                return Verdict::Deny;
            }
            if allowed {
                return Verdict::Allow;
            }
            level = next;
        }
        Verdict::Unset
    }
}

/// A securable row: something an overwrite can be attached to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceRef {
    pub entity_type: &'static str,
    pub id: Arc<str>,
}

/// One chain of securable ancestors, nearest first. `Root` is implicit at the
/// end of every path and is where role-global permissions live.
pub type AncestryPath = Arc<[ResourceRef]>;

/// Where a row sits in the securable tree. Identity-free: computed once per
/// row and shared by every caller.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Content {
    /// The entity type has no securable type above it. Only Root applies.
    Unprotected,
    /// One path per parent chain that reaches a securable node. Empty = orphan
    /// row of a protected type: only Root applies.
    Under(Arc<[AncestryPath]>),
}

/// Who x Capability, pre-joined for one caller. Immutable.
#[derive(Debug)]
pub struct Access {
    who: Who,
    /// Root-level capability per subject.
    root: Vec<(Subject, Capability)>,
    /// Only overwrites that name this caller's principal or one of its roles.
    nodes: BTreeMap<ResourceRef, Vec<(Subject, Capability)>>,
    /// The caller's role list with `@everyone` appended; `Subject::Role` indexes it.
    role_count: usize,
}

impl Access {
    /// The only constructor for a real caller. `root` and `overwrites` may
    /// name other subjects; they are dropped here.
    pub fn compile(
        who: Who,
        root: impl IntoIterator<Item = (SubjectRef, Capability)>,
        overwrites: impl IntoIterator<Item = (ResourceRef, SubjectRef, Capability)>,
    ) -> Arc<Self> {
        let mut roles: Vec<RoleKey> = who.roles.to_vec();
        roles.push(RoleKey::everyone());
        roles.sort_unstable();
        roles.dedup();
        let subject = |named: &SubjectRef| match named {
            SubjectRef::Principal(p) => (*p == who.principal).then_some(Subject::Principal),
            SubjectRef::Role(r) => roles.binary_search(r).ok().map(Subject::Role),
        };
        let root = root
            .into_iter()
            .filter_map(|(named, cap)| Some((subject(&named)?, cap)))
            .collect();
        let mut nodes = BTreeMap::<_, Vec<_>>::new();
        for (node, named, cap) in overwrites {
            if let Some(s) = subject(&named) {
                nodes.entry(node).or_default().push((s, cap));
            }
        }
        Arc::new(Self {
            role_count: roles.len(),
            who,
            root,
            nodes,
        })
    }

    #[must_use]
    pub const fn who(&self) -> &Who {
        &self.who
    }

    /// Is there any content on which this caller could be allowed `scope`?
    ///
    /// A path's suffix starting at the node that decided an allow decides the
    /// same way, so checking Root alone and each single overwritten node is exact.
    #[must_use]
    pub fn may_attempt(&self, scope: EntityScope) -> bool {
        let catalog = PermissionCatalog::registered();
        self.path_allows(catalog, scope, &[])
            || self
                .nodes
                .keys()
                .any(|node| self.path_allows(catalog, scope, std::slice::from_ref(node)))
    }

    /// The row decision. Read needs any path to allow; write and delete need every path.
    #[must_use]
    pub fn allows(&self, scope: EntityScope, content: &Content) -> bool {
        self.allows_in(PermissionCatalog::registered(), scope, content)
    }

    fn allows_in(
        &self,
        catalog: &PermissionCatalog,
        scope: EntityScope,
        content: &Content,
    ) -> bool {
        let paths = match content {
            Content::Under(paths) if !paths.is_empty() => paths,
            _ => return self.path_allows(catalog, scope, &[]),
        };
        let mut each = paths.iter().map(|p| self.path_allows(catalog, scope, p));
        match scope.action {
            EntityAction::Read => each.any(|allowed| allowed),
            EntityAction::Write | EntityAction::Delete => each.all(|allowed| allowed),
        }
    }

    /// Per path, nearest node first, then Root:
    ///   1. the first Principal verdict that is not Unset decides the path;
    ///   2. otherwise each role takes its own nearest non-Unset verdict; any
    ///      Allow allows the path (allow beats deny across roles, as in Discord);
    ///   3. otherwise the path denies.
    fn path_allows(
        &self,
        catalog: &PermissionCatalog,
        scope: EntityScope,
        path: &[ResourceRef],
    ) -> bool {
        let levels = path
            .iter()
            .filter_map(|node| self.nodes.get(node))
            .chain(std::iter::once(&self.root));
        let mut roles = vec![Verdict::Unset; self.role_count];
        let mut principal = Verdict::Unset;
        for level in levels {
            for (subject, cap) in level {
                match subject {
                    Subject::Principal if principal == Verdict::Unset => {
                        principal = cap.verdict_in(catalog, scope);
                    }
                    Subject::Role(i) => {
                        if let Some(slot) = roles.get_mut(*i).filter(|v| **v == Verdict::Unset) {
                            *slot = cap.verdict_in(catalog, scope);
                        }
                    }
                    Subject::Principal => {}
                }
            }
            if principal != Verdict::Unset {
                return principal == Verdict::Allow;
            }
        }
        roles.contains(&Verdict::Allow)
    }
}

#[cfg(test)]
#[path = "access/tests.rs"]
mod tests;
