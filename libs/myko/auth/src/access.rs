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
    /// Root-level capability per subject.
    root: Vec<(Subject, Capability)>,
    /// Only overwrites that name this caller's principal or one of its roles.
    nodes: BTreeMap<ResourceRef, Vec<(Subject, Capability)>>,
    /// Index of `@everyone` in the caller's sorted role list.
    everyone: usize,
    /// Every operation on every row is allowed; nothing else is consulted.
    unrestricted: bool,
    /// Equal for two callers whose `allows` answers agree on every scope and
    /// content: it covers everything `allows` reads except `who`.
    fingerprint: u128,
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
        let everyone = roles
            .binary_search(&RoleKey::everyone())
            .unwrap_or_default();
        let fingerprint = fingerprint(&(&root, &nodes, everyone));
        Arc::new(Self {
            who,
            root,
            nodes,
            everyone,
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
            root: Vec::new(),
            nodes: BTreeMap::new(),
            everyone: 0,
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
    /// The nearest level holding any verdict for `scope` decides a path on its
    /// own, so checking Root alone and each overwritten node alone is exact.
    /// A row of an unprotected type has only Root above it, so overwrites
    /// cannot grant it.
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
            || self.path_allows(catalog, scope, &[])
            || (protected
                && self
                    .nodes
                    .keys()
                    .any(|node| self.path_allows(catalog, scope, std::slice::from_ref(node))))
    }

    /// Does this caller read every row of `entity_type`, whatever its
    /// ancestry? True when Root allows the read and no overwrite this caller
    /// is subject to ends denied: a node level with no verdict keeps the
    /// state, and one with a verdict ends on its last, so a node that leaves
    /// an allowed read allowed does so on every path through it.
    #[must_use]
    pub fn reads_every_row(&self, entity_type: &'static str) -> bool {
        if self.unrestricted {
            return true;
        }
        let catalog = PermissionCatalog::registered();
        let scope = EntityScope {
            entity_type,
            action: EntityAction::Read,
        };
        self.path_allows(catalog, scope, &[])
            && self
                .nodes
                .keys()
                .all(|node| self.path_allows(catalog, scope, std::slice::from_ref(node)))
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
        if self.unrestricted {
            return true;
        }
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

    /// Discord order. Start denied; walk Root, then the path farthest node
    /// first. At each level apply the `@everyone` verdict, then the OR of the
    /// caller's role verdicts (any deny clears, then any allow sets), then the
    /// user verdict. The nearest level with a verdict therefore wins.
    fn path_allows(
        &self,
        catalog: &PermissionCatalog,
        scope: EntityScope,
        path: &[ResourceRef],
    ) -> bool {
        let levels = std::iter::once(&self.root)
            .chain(path.iter().rev().filter_map(|node| self.nodes.get(node)));
        let mut allowed = false;
        for level in levels {
            let verdict = |want: fn(Subject, usize) -> bool| {
                let mut seen = (false, false);
                for (subject, cap) in level {
                    if want(*subject, self.everyone) {
                        match cap.verdict_in(catalog, scope) {
                            Verdict::Allow => seen.1 = true,
                            Verdict::Deny => seen.0 = true,
                            Verdict::Unset => {}
                        }
                    }
                }
                seen
            };
            for (deny, allow) in [
                verdict(|s, everyone| s == Subject::Role(everyone)),
                verdict(|s, everyone| matches!(s, Subject::Role(i) if i != everyone)),
                verdict(|s, _| s == Subject::Principal),
            ] {
                if deny {
                    allowed = false;
                }
                if allow {
                    allowed = true;
                }
            }
        }
        allowed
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

/// Without a registered row model every type may sit under an overwrite, so
/// overwrites are never ignored by mistake.
fn is_protected(entity_type: &str) -> bool {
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
