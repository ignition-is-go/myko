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
// Allow-only. A row action is allowed iff the caller's subjects hold an allow
// for it at Root or on any securable ancestor along a path. Nothing denies.
// Pure: no registry lookups beyond the permission catalog, no storage, no async.

/// Stable id of a role, opaque to this crate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleKey(pub Arc<str>);

impl RoleKey {
    /// The broadest audience, including callers without an identity.
    pub const ANONYMOUS: &'static str = "@anonymous";

    /// The built-in role implicit for signed-in callers in [`Access::compile`].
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

/// Allowed actions per entity type.
///
/// Lookups follow the catalog's type inheritance: allowing `Project:read`
/// also allows `Scene:read` when `Scene` is a child type of `Project`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Capability {
    allow: Box<[EntityScope]>,
}

impl Capability {
    #[must_use]
    pub fn new(mut allow: Vec<EntityScope>) -> Self {
        allow.sort_unstable();
        allow.dedup();
        Self {
            allow: allow.into(),
        }
    }

    /// Whether `scope`, or the same action on any ancestor type, is allowed.
    #[must_use]
    pub fn allows(&self, scope: EntityScope) -> bool {
        self.allows_in(PermissionCatalog::registered(), scope)
    }

    fn allows_in(&self, catalog: &PermissionCatalog, scope: EntityScope) -> bool {
        let mut pending = vec![scope.entity_type];
        let mut visited = std::collections::BTreeSet::new();
        while let Some(entity_type) = pending.pop() {
            if !visited.insert(entity_type) {
                continue;
            }
            let candidate = EntityScope {
                entity_type,
                action: scope.action,
            };
            if self.allow.binary_search(&candidate).is_ok() {
                return true;
            }
            pending.extend_from_slice(catalog.parents(entity_type));
        }
        false
    }

    fn merge(&mut self, other: &Self) {
        let mut allow = self.allow.to_vec();
        allow.extend_from_slice(&other.allow);
        *self = Self::new(allow);
    }
}

/// A securable row: something a grant can be attached to.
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

/// Which side of a write the policy refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowSide {
    /// The row as it is stored now.
    Stored,
    /// The row as the write would leave it.
    Destination,
}

/// A row-level write the caller's access does not allow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowDenied {
    pub entity_type: &'static str,
    pub id: Arc<str>,
    pub action: EntityAction,
    pub side: RowSide,
}

impl fmt::Display for RowDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} on {} {} denied ({:?})",
            self.action, self.entity_type, self.id, self.side
        )
    }
}

impl std::error::Error for RowDenied {}

/// Who x Capability, pre-joined for one caller. Immutable.
#[derive(Debug)]
pub struct Access {
    who: Who,
    /// Union of the Root-level capabilities of this caller's subjects.
    root: Capability,
    /// Union, per row, of the grants naming this caller's principal or roles.
    nodes: BTreeMap<ResourceRef, Capability>,
    /// Every operation on every row is allowed; nothing else is consulted.
    unrestricted: bool,
    /// Equal for two callers whose `allows` answers agree on every scope and
    /// content: it covers everything `allows` reads except `who`.
    fingerprint: u128,
}

impl Access {
    /// The only constructor for a real caller. `root` and `grants` may
    /// name other subjects; they are dropped here.
    pub fn compile(
        who: Who,
        root: impl IntoIterator<Item = (SubjectRef, Capability)>,
        grants: impl IntoIterator<Item = (ResourceRef, SubjectRef, Capability)>,
    ) -> Arc<Self> {
        let everyone = RoleKey::everyone();
        let holds = |named: &SubjectRef| match named {
            SubjectRef::Principal(p) => *p == who.principal,
            SubjectRef::Role(r) => *r == everyone || who.roles.contains(r),
        };
        let mut caller_root = Capability::default();
        for (named, cap) in root {
            if holds(&named) {
                caller_root.merge(&cap);
            }
        }
        let mut nodes = BTreeMap::<_, Capability>::new();
        for (node, named, cap) in grants {
            if holds(&named) {
                nodes.entry(node).or_default().merge(&cap);
            }
        }
        nodes.retain(|_, cap| !cap.allow.is_empty());
        let fingerprint = fingerprint(&(&caller_root, &nodes));
        Arc::new(Self {
            who,
            root: caller_root,
            nodes,
            unrestricted: false,
            fingerprint,
        })
    }

    /// Access that allows every operation on every row, for a caller the
    /// policy exempts from row decisions entirely. All such callers share
    /// one fingerprint.
    #[must_use]
    pub fn unrestricted(who: Who) -> Arc<Self> {
        Arc::new(Self {
            who,
            root: Capability::default(),
            nodes: BTreeMap::new(),
            unrestricted: true,
            fingerprint: fingerprint(&"unrestricted"),
        })
    }

    /// Whether this access bypasses every row decision, row rules included.
    #[must_use]
    pub const fn is_unrestricted(&self) -> bool {
        self.unrestricted
    }

    /// Identifies the decisions this access makes, independent of who holds
    /// it. Callers with equal fingerprints may share a row-filtered graph,
    /// provided nothing else that reads [`Self::who`] is involved.
    #[must_use]
    pub const fn fingerprint(&self) -> u128 {
        self.fingerprint
    }

    #[must_use]
    pub const fn who(&self) -> &Who {
        &self.who
    }

    /// Is there any content on which this caller could be allowed `scope`?
    ///
    /// Access is a union, so Root or a single granted node decides alone.
    /// A row of an unprotected type has only Root above it, so grants
    /// cannot reach it.
    #[must_use]
    pub fn may_attempt(&self, scope: EntityScope) -> bool {
        self.may_attempt_in(
            PermissionCatalog::registered(),
            scope,
            is_protected(scope.entity_type),
        )
    }

    fn may_attempt_in(
        &self,
        catalog: &PermissionCatalog,
        scope: EntityScope,
        protected: bool,
    ) -> bool {
        self.unrestricted
            || self.root.allows_in(catalog, scope)
            || (protected && self.nodes.values().any(|cap| cap.allows_in(catalog, scope)))
    }

    /// Does this caller read every row of `entity_type`, whatever its
    /// ancestry? Grants only add, so Root decides.
    #[must_use]
    pub fn reads_every_row(&self, entity_type: &'static str) -> bool {
        self.unrestricted
            || self.root.allows(EntityScope {
                entity_type,
                action: EntityAction::Read,
            })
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
        if self.unrestricted || self.root.allows_in(catalog, scope) {
            return true;
        }
        let paths = match content {
            Content::Under(paths) if !paths.is_empty() => paths,
            _ => return false,
        };
        let path_allows = |path: &AncestryPath| {
            path.iter().any(|node| {
                self.nodes
                    .get(node)
                    .is_some_and(|cap| cap.allows_in(catalog, scope))
            })
        };
        match scope.action {
            EntityAction::Read => paths.iter().any(path_allows),
            EntityAction::Write | EntityAction::Delete => paths.iter().all(path_allows),
        }
    }
}

/// 128 bits from two independently seeded hashes, so that unrelated access
/// sharing one graph is not a practical outcome of a collision.
#[must_use]
pub fn fingerprint(value: &impl std::hash::Hash) -> u128 {
    use std::hash::{DefaultHasher, Hasher};
    let half = |seed: u8| {
        let mut hasher = DefaultHasher::new();
        hasher.write_u8(seed);
        value.hash(&mut hasher);
        hasher.finish()
    };
    (u128::from(half(0)) << 64) | u128::from(half(1))
}

/// Answers whether an entity type has a securable type at or above it.
///
/// The row model (relations, securable marks) lives in the crate that owns
/// rows, which depends on this one, so it registers its answer here.
pub struct ProtectionRegistration {
    pub is_protected: fn(&str) -> bool,
}
inventory::collect!(ProtectionRegistration);

/// Whether rows of `entity_type` are filtered by row access: a securable
/// type sits at or above it.
///
/// Without a registered row model every type may sit under a grant, so
/// grants are never ignored by mistake.
#[must_use]
pub fn is_protected(entity_type: &str) -> bool {
    inventory::iter::<ProtectionRegistration>
        .into_iter()
        .next()
        .is_none_or(|registration| (registration.is_protected)(entity_type))
}

/// What an application-owned row policy supplies: one compiled [`Access`]
/// per caller, and a revision that moves whenever any caller's access may have.
pub trait AccessPolicy: Send + Sync + 'static {
    /// Must be cheap while `revision()` is unchanged; implementations cache.
    fn access(&self, identity: &AuthenticatedIdentity) -> Arc<Access>;
    fn revision(&self) -> u64;
    /// # Errors
    /// Returns [`AuthError::Forbidden`] unless the policy recognises the caller's transaction.
    fn authorize_command_result(
        &self,
        _identity: &AuthenticatedIdentity,
        _transaction: &str,
    ) -> Result<(), AuthError> {
        Err(AuthError::Forbidden)
    }
}

#[cfg(test)]
#[path = "access/tests.rs"]
mod tests;
