//! Permission records, and the document that carries a whole policy at once.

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
    /// Access is the union of allows; nothing denies.
    #[deprecated(note = "access is allow-only; a Deny rule or override has no effect")]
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
    /// Absent in documents written before row-level grants existed.
    #[serde(default)]
    pub grants: Vec<PermissionGrant>,
    /// Absent in documents written before email-to-role rules existed.
    #[serde(default)]
    pub role_rules: Vec<PermissionRoleRule>,
}

mod authority {
    use super::{PermissionAuditActor, PermissionChangeMode};
    use myko::prelude::*;

    /// The one row per policy: its revision, and who made the latest edit and
    /// why. Every record is its own row. A row stored by 7.12 or earlier also
    /// carries a `document` field, which is not read.
    #[myko::myko_item(local)]
    pub struct PermissionAuthority {
        pub revision: u64,
        pub change_id: String,
        pub actor: PermissionAuditActor,
        pub reason: String,
        pub mode: PermissionChangeMode,
    }
}
pub use authority::*;

/// One accepted revision of the policy: the authority row and every record
/// stored beside it. It serializes as the authority row with a `document`
/// field, the form a journal line has.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PermissionSnapshot {
    #[serde(flatten)]
    pub authority: PermissionAuthority,
    pub document: PermissionDocument,
}

mod principal {
    use super::{PermissionAuthority, PermissionAuthorityId, PermissionPrincipalKind};
    use myko::prelude::*;

    #[myko::myko_item(local)]
    pub struct PermissionPrincipal {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub issuer: String,
        pub subject: String,
        pub kind: PermissionPrincipalKind,
        pub enabled: bool,
        pub name: String,
        /// Normalized verified email; only users carry one.
        #[serde(default)]
        pub email: Option<String>,
    }
}
pub use principal::*;

#[allow(deprecated)]
mod group {
    use super::{PermissionAuthority, PermissionAuthorityId};
    use myko::prelude::*;

    #[deprecated(note = "roles are the only grouping; bind roles to principals instead")]
    #[myko::myko_item(local)]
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
    #[myko::myko_item(local)]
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

    #[myko::myko_item(local)]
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

    #[myko::myko_item(local)]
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

    #[myko::myko_item(local)]
    pub struct PermissionOverride {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub grantee: PermissionGrantee,
        pub rule: PermissionRule,
    }
}
pub use permission_override::*;

/// A securable row a grant is attached to, as stored.
#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub struct PermissionResource {
    pub entity_type: String,
    pub id: String,
}

#[myko::myko_subtype(derive(Eq, Ord, PartialOrd, Hash))]
pub enum PermissionGrantSubject {
    Role(PermissionRoleId),
    Principal(PermissionPrincipalId),
}

mod grant {
    use super::{
        PermissionAuthority, PermissionAuthorityId, PermissionGrantSubject, PermissionResource,
    };
    use myko::prelude::*;

    /// Scopes allowed to one subject on one securable row and every row
    /// beneath it. At most one per (resource, subject).
    #[myko::myko_item(local)]
    pub struct PermissionGrant {
        #[belongs_to(PermissionAuthority)]
        pub authority_id: PermissionAuthorityId,
        pub resource: PermissionResource,
        pub subject: PermissionGrantSubject,
        pub allow: Vec<String>,
    }
}
pub use grant::*;

impl PermissionGrant {
    /// The id of the one grant `subject` has on `resource`, the same on every
    /// host. Two hosts that each add a grant for the pair before seeing the
    /// other's then write one row, not two that invalidate the policy.
    #[must_use]
    pub fn id_for(
        resource: &PermissionResource,
        subject: &PermissionGrantSubject,
    ) -> PermissionGrantId {
        let (kind, subject) = match subject {
            PermissionGrantSubject::Role(id) => ("role", id.to_string()),
            PermissionGrantSubject::Principal(id) => ("principal", id.to_string()),
        };
        // JSON, so no field's content can run into the next.
        let name = serde_json::json!([
            "myko-permissions/grant",
            resource.entity_type,
            resource.id,
            kind,
            subject
        ]);
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.to_string().as_bytes())
            .to_string()
            .into()
    }
}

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
    #[myko::myko_item(local)]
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

/// One edit to row-level grants. Kept apart from [`PermissionChange`],
/// whose variants existing matches name exhaustively.
#[myko::myko_subtype]
pub enum PermissionGrantChange {
    Upsert(PermissionGrant),
    Delete(PermissionGrantId),
}

/// One edit to email-to-role rules, kept apart from [`PermissionChange`] for
/// the same reason as [`PermissionGrantChange`].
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

/// The ID a principal gets when it is first recorded.
///
/// It is a UUID v5 of the issuer and subject, so servers that record one
/// identity at the same time, such as servers sharing one event log, write one
/// row instead of two.
#[must_use]
pub fn derived_principal_id(issuer: &str, subject: &str) -> PermissionPrincipalId {
    // A stored issuer or subject holds no control character, so NUL separates them unambiguously.
    let name = format!("myko-permissions/principal/{issuer}\0{subject}");
    PermissionPrincipalId::from(
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string(),
    )
}
