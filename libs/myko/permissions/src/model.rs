//! Permission records and the authoritative policy document.

pub const AUTHORITY_ID: &str = "permissions";

/// The built-in role whose holders pass every operation and row check.
///
/// It exists implicitly, like `@everyone`: no role record may use this id, so it
/// cannot be renamed, disabled, deleted, or given rules. Only a holder may bind
/// or unbind it, directly or through a [`PermissionRoleRule`].
pub const SUPERADMIN_ROLE_ID: &str = "superadmin";

#[myko::myko_subtype(derive(Copy, Eq, Ord, PartialOrd, Hash))]
pub enum PermissionPrincipalKind {
    User,
    Service,
    Agent,
}

#[myko::myko_subtype(derive(Copy, Eq, Ord, PartialOrd, Hash))]
pub enum PermissionEffect {
    Allow,
    Deny,
}

#[myko::myko_subtype(derive(Copy, Eq, Ord, PartialOrd, Hash))]
pub enum PermissionChangeMode {
    Bootstrap,
    Administration,
    Recovery,
}

#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub struct PermissionRule {
    pub scope: String,
    pub effect: PermissionEffect,
}

#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub enum PermissionAuditActor {
    Principal { issuer: String, subject: String },
    Operator { identity: String },
}

#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub enum PermissionGrantee {
    Principal(PermissionPrincipalId),
    Group(PermissionGroupId),
}

#[allow(deprecated)]
#[myko::myko_subtype(derive(Default))]
pub struct PermissionDocument {
    pub principals: Vec<PermissionPrincipal>,
    pub groups: Vec<PermissionGroup>,
    pub memberships: Vec<PermissionMembership>,
    pub roles: Vec<PermissionRole>,
    pub bindings: Vec<PermissionRoleBinding>,
    pub overrides: Vec<PermissionOverride>,
    /// Absent in documents written before row-level overwrites existed.
    #[serde(default)]
    pub overwrites: Vec<PermissionOverwrite>,
    /// Absent in documents written before email-to-role rules existed.
    #[serde(default)]
    pub role_rules: Vec<PermissionRoleRule>,
}

mod authority {
    use super::{PermissionAuditActor, PermissionChangeMode, PermissionDocument};
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct PermissionAuthority {
        pub revision: u64,
        pub document: PermissionDocument,
        pub change_id: String,
        pub actor: PermissionAuditActor,
        pub reason: String,
        pub mode: PermissionChangeMode,
    }
}
pub use authority::*;

mod principal {
    use super::{PermissionAuthority, PermissionAuthorityId, PermissionPrincipalKind};
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct PermissionPrincipal {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub issuer: String,
        pub subject: String,
        pub kind: PermissionPrincipalKind,
        pub enabled: bool,
        pub name: String,
    }
}
pub use principal::*;

#[allow(deprecated)]
mod group {
    use super::{PermissionAuthority, PermissionAuthorityId};
    use myko::prelude::*;

    #[deprecated(note = "roles are the only grouping; bind roles to principals instead")]
    #[myko::myko_item]
    pub struct PermissionGroup {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub name: String,
        pub enabled: bool,
    }
}
pub use group::*;

#[allow(deprecated)]
mod membership {
    use super::{
        PermissionAuthority, PermissionAuthorityId, PermissionGroupId, PermissionPrincipalId,
    };
    use myko::prelude::*;

    #[deprecated(note = "roles are the only grouping; bind roles to principals instead")]
    #[myko::myko_item]
    pub struct PermissionMembership {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub principal_id: PermissionPrincipalId,
        pub group_id: PermissionGroupId,
    }
}
pub use membership::*;

mod role {
    use super::{PermissionAuthority, PermissionAuthorityId, PermissionRule};
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct PermissionRole {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub name: String,
        pub enabled: bool,
        pub rules: Vec<PermissionRule>,
    }
}
pub use role::*;

mod binding {
    use super::{PermissionAuthority, PermissionAuthorityId, PermissionGrantee, PermissionRoleId};
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct PermissionRoleBinding {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub role_id: PermissionRoleId,
        pub grantee: PermissionGrantee,
    }
}
pub use binding::*;

mod permission_override {
    use super::{PermissionAuthority, PermissionAuthorityId, PermissionGrantee, PermissionRule};
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct PermissionOverride {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub grantee: PermissionGrantee,
        pub rule: PermissionRule,
    }
}
pub use permission_override::*;

/// A securable row an overwrite is attached to, as stored.
#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub struct PermissionResource {
    pub entity_type: String,
    pub id: String,
}

#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub enum PermissionOverwriteSubject {
    Role(PermissionRoleId),
    Principal(PermissionPrincipalId),
}

mod overwrite {
    use super::{
        PermissionAuthority, PermissionAuthorityId, PermissionOverwriteSubject, PermissionResource,
    };
    use myko::prelude::*;

    /// Allowed and denied scopes on one securable row for one subject. At
    /// most one per (resource, subject).
    #[myko::myko_item]
    pub struct PermissionOverwrite {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub resource: PermissionResource,
        pub subject: PermissionOverwriteSubject,
        pub allow: Vec<String>,
        pub deny: Vec<String>,
    }
}
pub use overwrite::*;

/// Which verified emails a [`PermissionRoleRule`] matches. Domains compare
/// without regard to ASCII case; local parts compare exactly.
#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub enum PermissionEmailMatch {
    /// One address, such as `ada@example.com`.
    Exact(String),
    /// Every address at one domain, such as `example.com`. Subdomains are not included.
    Domain(String),
    /// A glob over the whole address: `*` matches any run of characters and
    /// `?` one character, as in `*@vendor.com`.
    Pattern(String),
}

mod role_rule {
    use super::{
        PermissionAuthority, PermissionAuthorityId, PermissionEmailMatch, PermissionRoleId,
    };
    use myko::prelude::*;

    /// Grants a role to every caller whose token carries a verified email
    /// that `email` matches.
    #[myko::myko_item]
    pub struct PermissionRoleRule {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub role_id: PermissionRoleId,
        pub email: PermissionEmailMatch,
    }
}
pub use role_rule::*;

#[allow(deprecated)]
#[myko::myko_subtype]
pub enum PermissionChange {
    UpsertPrincipal(PermissionPrincipal),
    DeletePrincipal(PermissionPrincipalId),
    UpsertGroup(PermissionGroup),
    DeleteGroup(PermissionGroupId),
    UpsertMembership(PermissionMembership),
    DeleteMembership(PermissionMembershipId),
    UpsertRole(PermissionRole),
    DeleteRole(PermissionRoleId),
    UpsertRoleBinding(PermissionRoleBinding),
    DeleteRoleBinding(PermissionRoleBindingId),
    UpsertOverride(PermissionOverride),
    DeleteOverride(PermissionOverrideId),
}

/// One edit to row-level overwrites. Kept apart from [`PermissionChange`],
/// whose variants existing matches name exhaustively.
#[myko::myko_subtype]
pub enum PermissionOverwriteChange {
    Upsert(PermissionOverwrite),
    Delete(PermissionOverwriteId),
}

/// One edit to email-to-role rules, kept apart from [`PermissionChange`] for
/// the same reason as [`PermissionOverwriteChange`].
#[myko::myko_subtype]
pub enum PermissionRoleRuleChange {
    Upsert(PermissionRoleRule),
    Delete(PermissionRoleRuleId),
}

#[myko::myko_subtype(derive(Eq))]
pub struct PermissionChangeResult {
    pub revision: u64,
    pub change_id: String,
}
