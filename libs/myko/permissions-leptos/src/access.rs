//! Headless models and actions for row grants, email role rules, and superadmins.
//! Like the rest of the crate, these helpers never grant anything locally: the server
//! validates and authorizes every change.
use std::collections::BTreeSet;

use leptos::prelude::*;
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionGrantChanges, PermissionChange, PermissionChangeResult,
    PermissionDocument, PermissionEmailMatch, PermissionEntityDescription, PermissionGrant,
    PermissionGrantChange, PermissionGrantSubject, PermissionGrantee, PermissionPrincipalKind,
    PermissionResource, PermissionRole, PermissionRoleBindingId, PermissionRoleId,
    PermissionRoleRule, PermissionRoleRuleChange, PermissionRoleRuleId, RemovePermissionRoleRule,
    SUPERADMIN_ROLE_ID, SetPermissionRoleRule,
};

use crate::PermissionConnection;
use crate::administration::use_permission_mutation;

/// The built-in role every signed-in caller holds. Grants to it need a role record with this id.
pub const EVERYONE_ROLE_ID: &str = "@everyone";

fn document(permissions: PermissionConnection) -> Option<PermissionDocument> {
    permissions.structure.get().and_then(|value| value.document)
}

/// A stable string form of a grant subject, for select values: `role:<id>` or `principal:<id>`.
#[must_use]
pub fn grant_subject_key(subject: &PermissionGrantSubject) -> String {
    match subject {
        PermissionGrantSubject::Role(id) => format!("role:{id}"),
        PermissionGrantSubject::Principal(id) => format!("principal:{id}"),
    }
}

/// Parse [`grant_subject_key`] output.
#[must_use]
pub fn parse_grant_subject(key: &str) -> Option<PermissionGrantSubject> {
    if let Some(id) = key.strip_prefix("role:") {
        return Some(PermissionGrantSubject::Role(id.into()));
    }
    key.strip_prefix("principal:")
        .map(|id| PermissionGrantSubject::Principal(id.into()))
}

/// Display name for a grant subject using the live document.
#[must_use]
pub fn grant_subject_label(
    document: &PermissionDocument,
    subject: &PermissionGrantSubject,
) -> String {
    match subject {
        PermissionGrantSubject::Role(id) if id.as_ref() == EVERYONE_ROLE_ID => "Everyone".into(),
        PermissionGrantSubject::Role(id) => document
            .roles
            .iter()
            .find(|role| role.id == *id)
            .map_or_else(
                || format!("Role {id}"),
                |role| format!("Role: {}", role.name),
            ),
        PermissionGrantSubject::Principal(id) => document
            .principals
            .iter()
            .find(|principal| principal.id == *id)
            .map_or_else(|| format!("User {id}"), |principal| principal.name.clone()),
    }
}

/// Scopes a grant on a row of `entity_type` can usefully allow: that type's scopes and those
/// of every type beneath it, since grants are inherited down the hierarchy.
#[must_use]
pub fn grantable_scopes(
    entities: &[PermissionEntityDescription],
    entity_type: &str,
) -> Vec<String> {
    let mut covered = BTreeSet::from([entity_type.to_owned()]);
    loop {
        let before = covered.len();
        for entity in entities {
            if entity.parents.iter().any(|parent| covered.contains(parent)) {
                covered.insert(entity.entity_type.clone());
            }
        }
        if covered.len() == before {
            break;
        }
    }
    let mut scopes = entities
        .iter()
        .filter(|entity| covered.contains(&entity.entity_type))
        .flat_map(|entity| entity.scopes.iter().cloned())
        .collect::<Vec<_>>();
    // The resource's own type first, then descendants alphabetically.
    scopes.sort_by_key(|scope| {
        (
            !scope.starts_with(&format!("{entity_type}:")),
            scope.clone(),
        )
    });
    scopes.dedup();
    scopes
}

/// One subject's grant on a row.
#[derive(Clone, Debug, PartialEq)]
pub struct ResourceGrantSummary {
    pub grant: PermissionGrant,
    pub subject_label: String,
}

/// Grants stored directly on `resource`, sorted with Everyone first and then by name.
#[must_use]
pub fn resource_grants(
    document: &PermissionDocument,
    resource: &PermissionResource,
) -> Vec<ResourceGrantSummary> {
    let mut grants = document
        .grants
        .iter()
        .filter(|grant| grant.resource == *resource)
        .map(|grant| ResourceGrantSummary {
            subject_label: grant_subject_label(document, &grant.subject),
            grant: grant.clone(),
        })
        .collect::<Vec<_>>();
    grants.sort_by_key(|summary| {
        (
            summary.grant.subject != PermissionGrantSubject::Role(EVERYONE_ROLE_ID.into()),
            summary.subject_label.to_lowercase(),
        )
    });
    grants
}

/// Live grants on one row.
#[must_use]
pub fn use_resource_grants(
    permissions: PermissionConnection,
    resource: Signal<PermissionResource>,
) -> Memo<Vec<ResourceGrantSummary>> {
    Memo::new(move |_| {
        document(permissions).map_or_else(Vec::new, |document| {
            resource_grants(&document, &resource.get())
        })
    })
}

/// Live grantable scopes for the row's type.
#[must_use]
pub fn use_grantable_scopes(
    permissions: PermissionConnection,
    resource: Signal<PermissionResource>,
) -> Memo<Vec<String>> {
    Memo::new(move |_| {
        permissions.structure.get().map_or_else(Vec::new, |value| {
            grantable_scopes(&value.entities, &resource.get().entity_type)
        })
    })
}

/// Subjects without a grant on this row, as `(grant_subject_key, label)`: Everyone (when its
/// role record exists), enabled roles, and enabled users. Superadmins are omitted because
/// they bypass grants.
#[must_use]
pub fn use_grant_subject_options(
    permissions: PermissionConnection,
    resource: Signal<PermissionResource>,
) -> Memo<Vec<(String, String)>> {
    Memo::new(move |_| {
        let Some(document) = document(permissions) else {
            return Vec::new();
        };
        let resource = resource.get();
        let taken = document
            .grants
            .iter()
            .filter(|grant| grant.resource == resource)
            .map(|grant| grant.subject.clone())
            .collect::<BTreeSet<_>>();
        let mut roles = document
            .roles
            .iter()
            .filter(|role| role.enabled)
            .map(|role| PermissionGrantSubject::Role(role.id.clone()))
            .collect::<Vec<_>>();
        roles.sort_by_key(|subject| {
            (
                *subject != PermissionGrantSubject::Role(EVERYONE_ROLE_ID.into()),
                grant_subject_label(&document, subject).to_lowercase(),
            )
        });
        let mut users = document
            .principals
            .iter()
            .filter(|principal| {
                principal.enabled && principal.kind == PermissionPrincipalKind::User
            })
            .map(|principal| PermissionGrantSubject::Principal(principal.id.clone()))
            .collect::<Vec<_>>();
        users.sort_by_key(|subject| grant_subject_label(&document, subject).to_lowercase());
        roles
            .into_iter()
            .chain(users)
            .filter(|subject| !taken.contains(subject))
            .map(|subject| {
                (
                    grant_subject_key(&subject),
                    grant_subject_label(&document, &subject),
                )
            })
            .collect()
    })
}

/// Whether the `@everyone` role record exists, so grants to Everyone can be stored.
#[must_use]
pub fn use_everyone_role_exists(permissions: PermissionConnection) -> Memo<bool> {
    Memo::new(move |_| {
        document(permissions).is_some_and(|document| {
            document
                .roles
                .iter()
                .any(|role| role.id.as_ref() == EVERYONE_ROLE_ID)
        })
    })
}

/// Create the `@everyone` role record, with no type-level allows, so rows can be granted to
/// every signed-in user. Submit through [`crate::use_permission_changes`].
#[must_use]
pub fn create_everyone_role() -> PermissionChange {
    PermissionChange::UpsertRole(PermissionRole {
        id: EVERYONE_ROLE_ID.into(),
        authority_id: AUTHORITY_ID.into(),
        name: "Everyone".into(),
        enabled: true,
        rules: vec![],
    })
}

/// A new grant of `allow` to `subject` on `resource`.
#[must_use]
pub fn new_grant(
    resource: PermissionResource,
    subject: PermissionGrantSubject,
    allow: Vec<String>,
) -> PermissionGrantChange {
    PermissionGrantChange::Upsert(PermissionGrant {
        id: PermissionGrant::id_for(&resource, &subject),
        authority_id: AUTHORITY_ID.into(),
        resource,
        subject,
        allow,
    })
}

/// Toggle one scope on an existing grant. Removing its last scope deletes the grant.
#[must_use]
pub fn set_grant_scope(
    grant: &PermissionGrant,
    scope: &str,
    allowed: bool,
) -> PermissionGrantChange {
    let mut grant = grant.clone();
    grant.allow.retain(|existing| existing != scope);
    if allowed {
        grant.allow.push(scope.to_owned());
        grant.allow.sort();
    }
    if grant.allow.is_empty() {
        PermissionGrantChange::Delete(grant.id)
    } else {
        PermissionGrantChange::Upsert(grant)
    }
}

/// Revision-safe atomic grant edits and their advertised capability.
#[must_use]
pub fn use_grant_changes(
    permissions: PermissionConnection,
    reason: impl Into<String>,
) -> (Signal<bool>, Callback<Vec<PermissionGrantChange>>) {
    let reason = StoredValue::new(reason.into());
    use_permission_mutation(
        permissions,
        &[stringify!(ApplyPermissionGrantChanges)],
        move |sink, revision, changes, done| {
            sink.dispatch::<_, PermissionChangeResult>(
                ApplyPermissionGrantChanges {
                    expected_revision: revision,
                    changes,
                    reason: reason.get_value(),
                },
                done,
            );
        },
    )
}

/// How an email role rule matches, for select values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailMatchKind {
    Exact,
    Domain,
    Pattern,
}
impl EmailMatchKind {
    pub const ALL: [Self; 3] = [Self::Exact, Self::Domain, Self::Pattern];
    #[must_use]
    pub const fn value(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Domain => "domain",
            Self::Pattern => "pattern",
        }
    }
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Exact => "Exact address",
            Self::Domain => "Domain",
            Self::Pattern => "Pattern",
        }
    }
    #[must_use]
    pub const fn placeholder(self) -> &'static str {
        match self {
            Self::Exact => "ada@example.com",
            Self::Domain => "example.com",
            Self::Pattern => "*@vendor.com",
        }
    }
    #[must_use]
    pub fn from_value(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.value() == value)
    }
    #[must_use]
    pub const fn of(email: &PermissionEmailMatch) -> Self {
        match email {
            PermissionEmailMatch::Exact(_) => Self::Exact,
            PermissionEmailMatch::Domain(_) => Self::Domain,
            PermissionEmailMatch::Pattern(_) => Self::Pattern,
        }
    }
}

/// Build an email match from user input. Rejects shapes the kind cannot match; the server
/// remains the authority on validity.
///
/// # Errors
/// Returns a message suitable for display next to the input.
pub fn email_match(kind: EmailMatchKind, input: &str) -> Result<PermissionEmailMatch, String> {
    let value = input.trim();
    if value.is_empty() {
        return Err("Enter an email, domain, or pattern.".into());
    }
    if value.chars().any(char::is_whitespace) {
        return Err("Remove spaces.".into());
    }
    match kind {
        EmailMatchKind::Exact => match value.split_once('@') {
            Some((local, domain))
                if !local.is_empty() && !domain.is_empty() && !domain.contains('@') =>
            {
                Ok(PermissionEmailMatch::Exact(value.into()))
            }
            _ => Err("Enter a full address, such as ada@example.com.".into()),
        },
        EmailMatchKind::Domain => {
            let domain = value.trim_start_matches('@');
            if domain.contains('@') || !domain.contains('.') {
                Err("Enter a domain, such as example.com.".into())
            } else {
                Ok(PermissionEmailMatch::Domain(domain.into()))
            }
        }
        EmailMatchKind::Pattern => Ok(PermissionEmailMatch::Pattern(value.into())),
    }
}

/// The text an email match compares against.
#[must_use]
pub fn email_match_text(email: &PermissionEmailMatch) -> &str {
    match email {
        PermissionEmailMatch::Exact(value)
        | PermissionEmailMatch::Domain(value)
        | PermissionEmailMatch::Pattern(value) => value,
    }
}

/// One email role rule with its role's display name.
#[derive(Clone, Debug, PartialEq)]
pub struct RoleRuleSummary {
    pub rule: PermissionRoleRule,
    pub role_name: String,
}

fn role_name(document: &PermissionDocument, id: &PermissionRoleId) -> String {
    if id.as_ref() == SUPERADMIN_ROLE_ID {
        return "Superadmin".into();
    }
    document
        .roles
        .iter()
        .find(|role| role.id == *id)
        .map_or_else(|| format!("Missing role {id}"), |role| role.name.clone())
}

/// Live email role rules, sorted by role then match text.
#[must_use]
pub fn use_email_role_rules(permissions: PermissionConnection) -> Memo<Vec<RoleRuleSummary>> {
    Memo::new(move |_| {
        let Some(document) = document(permissions) else {
            return Vec::new();
        };
        let mut rules = document
            .role_rules
            .iter()
            .map(|rule| RoleRuleSummary {
                role_name: role_name(&document, &rule.role_id),
                rule: rule.clone(),
            })
            .collect::<Vec<_>>();
        rules.sort_by_key(|summary| {
            (
                summary.role_name.to_lowercase(),
                email_match_text(&summary.rule.email).to_lowercase(),
            )
        });
        rules
    })
}

/// Roles an email rule can grant, as `(id, name)`: Superadmin first, then enabled roles.
/// `@everyone` is omitted because every signed-in user already holds it.
#[must_use]
pub fn use_email_rule_role_options(
    permissions: PermissionConnection,
) -> Memo<Vec<(String, String)>> {
    Memo::new(move |_| {
        let Some(document) = document(permissions) else {
            return Vec::new();
        };
        let mut roles = document
            .roles
            .into_iter()
            .filter(|role| role.enabled && role.id.as_ref() != EVERYONE_ROLE_ID)
            .map(|role| (role.id.to_string(), role.name))
            .collect::<Vec<_>>();
        roles.sort_by_key(|(_, name)| name.to_lowercase());
        roles.insert(0, (SUPERADMIN_ROLE_ID.into(), "Superadmin".into()));
        roles
    })
}

/// A new email rule granting `role_id`.
#[must_use]
pub fn new_email_role_rule(
    role_id: PermissionRoleId,
    email: PermissionEmailMatch,
) -> PermissionRoleRuleChange {
    PermissionRoleRuleChange::Upsert(PermissionRoleRule {
        id: PermissionRoleRuleId::from(uuid::Uuid::new_v4().to_string()),
        authority_id: AUTHORITY_ID.into(),
        role_id,
        email,
    })
}

/// Revision-safe email rule edits and their advertised capability.
#[must_use]
pub fn use_email_rule_changes(
    permissions: PermissionConnection,
    reason: impl Into<String>,
) -> (Signal<bool>, Callback<PermissionRoleRuleChange>) {
    let reason = StoredValue::new(reason.into());
    use_permission_mutation(
        permissions,
        &[
            stringify!(SetPermissionRoleRule),
            stringify!(RemovePermissionRoleRule),
        ],
        move |sink, revision, change, done| match change {
            PermissionRoleRuleChange::Upsert(rule) => sink.dispatch::<_, PermissionChangeResult>(
                SetPermissionRoleRule {
                    expected_revision: revision,
                    rule,
                    reason: reason.get_value(),
                },
                done,
            ),
            PermissionRoleRuleChange::Delete(id) => sink.dispatch::<_, PermissionChangeResult>(
                RemovePermissionRoleRule {
                    expected_revision: revision,
                    id,
                    reason: reason.get_value(),
                },
                done,
            ),
        },
    )
}

/// How someone holds the built-in superadmin role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuperadminSource {
    /// A direct binding to a user, removable with `PermissionChange::DeleteRoleBinding`.
    Binding(PermissionRoleBindingId),
    /// An email rule, removable with `PermissionRoleRuleChange::Delete`.
    EmailRule(PermissionRoleRuleId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuperadminEntry {
    pub name: String,
    pub source: SuperadminSource,
}

/// Stored grants of the superadmin role: user bindings and email rules. The host-configured
/// superadmin email is not part of the document and is not listed.
#[must_use]
pub fn superadmins(document: &PermissionDocument) -> Vec<SuperadminEntry> {
    let bindings = document
        .bindings
        .iter()
        .filter(|binding| binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
        .filter_map(|binding| match &binding.grantee {
            PermissionGrantee::Principal(id) => Some(SuperadminEntry {
                name: document
                    .principals
                    .iter()
                    .find(|principal| principal.id == *id)
                    .map_or_else(|| format!("User {id}"), |principal| principal.name.clone()),
                source: SuperadminSource::Binding(binding.id.clone()),
            }),
            // Groups grant nothing.
            PermissionGrantee::Group(_) => None,
        });
    let rules = document
        .role_rules
        .iter()
        .filter(|rule| rule.role_id.as_ref() == SUPERADMIN_ROLE_ID)
        .map(|rule| SuperadminEntry {
            name: email_match_text(&rule.email).to_owned(),
            source: SuperadminSource::EmailRule(rule.id.clone()),
        });
    let mut entries = bindings.chain(rules).collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.name.to_lowercase());
    entries
}

/// Live [`superadmins`].
#[must_use]
pub fn use_superadmins(permissions: PermissionConnection) -> Memo<Vec<SuperadminEntry>> {
    Memo::new(move |_| {
        document(permissions).map_or_else(Vec::new, |document| superadmins(&document))
    })
}
