use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use myko::{common::with_id::WithId, item::Eventable};
use myko_auth::{
    Access, AuthenticatedIdentity, Capability, EntityAction, EntityScope, PermissionCatalog,
    PrincipalKind, ResourceRef, RoleKey, ScopeDecision, SubjectRef, Who,
};

use crate::{
    CredentialScopeMode,
    admin::AdminEmail,
    error::{PermissionError, PermissionResult},
    inspection::PermissionRuleSource,
    model::{
        AUTHORITY_ID, PermissionAuthority, PermissionAuthorityId, PermissionChange,
        PermissionDocument, PermissionEffect, PermissionEmailMatch, PermissionGrant,
        PermissionGrantChange, PermissionGrantId, PermissionGrantSubject, PermissionGrantee,
        PermissionGroup, PermissionMembership, PermissionOverride, PermissionPrincipal,
        PermissionPrincipalId, PermissionPrincipalKind, PermissionRole, PermissionRoleBinding,
        PermissionRoleRule, PermissionRoleRuleChange, PermissionRule, PermissionSnapshot,
        SUPERADMIN_ROLE_ID, derived_principal_id,
    },
};

fn invalid(message: impl Into<String>) -> PermissionError {
    PermissionError::Invalid(message.into())
}

fn text(value: &str, label: &str) -> PermissionResult<()> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(invalid(format!("invalid {label}")));
    }
    Ok(())
}

fn ids<T: WithId>(rows: &[T], label: &str) -> PermissionResult<BTreeSet<String>> {
    let mut result = BTreeSet::new();
    for row in rows {
        let id = row.id().to_string();
        text(&id, label)?;
        if !result.insert(id) {
            return Err(invalid(format!("duplicate {label}")));
        }
    }
    Ok(result)
}

fn authority(value: &PermissionAuthorityId) -> PermissionResult<()> {
    if value.to_string() != AUTHORITY_ID {
        return Err(invalid("permission record belongs to another authority"));
    }
    Ok(())
}

fn rule(value: &PermissionRule, require_known_scopes: bool) -> PermissionResult<()> {
    scope_name(&value.scope, require_known_scopes)
}

fn scope_name(value: &str, require_known_scopes: bool) -> PermissionResult<()> {
    text(value, "permission scope")?;
    let Some((entity, action)) = value.rsplit_once(':') else {
        return Err(invalid("scope must have an entity and action"));
    };
    if entity.is_empty()
        || entity.chars().any(char::is_whitespace)
        || !matches!(action, "read" | "write" | "delete")
    {
        return Err(invalid("scope must use read, write, or delete"));
    }
    if require_known_scopes
        && !PermissionCatalog::registered()
            .scopes()
            .any(|scope| scope.to_string() == value)
    {
        return Err(invalid(format!("unknown permission scope: {value}")));
    }
    Ok(())
}

fn grantee_exists(
    value: &PermissionGrantee,
    principals: &BTreeSet<String>,
    groups: &BTreeSet<String>,
) -> bool {
    match value {
        PermissionGrantee::Principal(id) => principals.contains(id.as_ref()),
        PermissionGrantee::Group(id) => groups.contains(id.as_ref()),
    }
}

fn validate_named_records(
    document: &PermissionDocument,
    require_known_scopes: bool,
) -> PermissionResult<()> {
    let mut identities = BTreeSet::new();
    for principal in &document.principals {
        authority(&principal.authority_id)?;
        text(&principal.issuer, "principal issuer")?;
        text(&principal.subject, "principal subject")?;
        text(&principal.name, "principal name")?;
        if !identities.insert((&principal.issuer, &principal.subject)) {
            return Err(invalid("duplicate principal issuer and subject"));
        }
    }
    for group in &document.groups {
        authority(&group.authority_id)?;
        text(&group.name, "group name")?;
    }
    for role in &document.roles {
        authority(&role.authority_id)?;
        if role.id.as_ref() == SUPERADMIN_ROLE_ID {
            return Err(invalid("superadmin is a built-in role and has no record"));
        }
        text(&role.name, "role name")?;
        let mut scopes = BTreeSet::new();
        for requirement in &role.rules {
            rule(requirement, require_known_scopes)?;
            if !scopes.insert(&requirement.scope) {
                return Err(invalid("duplicate role scope"));
            }
        }
    }
    Ok(())
}

/// Scopes the document names that no registered type provides. A type an app
/// stops registering leaves its stored rules behind; edits keep them but may not
/// add new ones.
pub fn unknown_scopes(document: &PermissionDocument) -> BTreeSet<&str> {
    let catalog = PermissionCatalog::registered();
    let known: BTreeSet<String> = catalog.scopes().map(|scope| scope.to_string()).collect();
    let roles = document
        .roles
        .iter()
        .flat_map(|role| role.rules.iter().map(|rule| rule.scope.as_str()));
    let overrides = document.overrides.iter().map(|o| o.rule.scope.as_str());
    let grants = document
        .grants
        .iter()
        .flat_map(|grant| grant.allow.iter().map(String::as_str));
    roles
        .chain(overrides)
        .chain(grants)
        .filter(|scope| !known.contains(*scope))
        .collect()
}

/// Fold principals that share an issuer and subject into one.
///
/// Servers sharing an event log each check a write against their own view, so
/// two of them could record one identity under two IDs before IDs were derived
/// from it, and an administrator can still record one under any ID. Validation
/// refuses such a policy whole, which would lock everyone out.
///
/// The principal with the derived ID survives, or else the lowest ID, so every
/// server folds the same rows the same way. It stays enabled only if every
/// folded principal was. References to the others move to it. Records that
/// then repeat a key keep the lowest ID, and grants on one row combine their
/// scopes. Access is allow-only, so folding never removes an allow.
pub fn fold_duplicate_principals(document: &mut PermissionDocument) {
    let mut by_identity = BTreeMap::<(&str, &str), Vec<&PermissionPrincipal>>::new();
    for principal in &document.principals {
        by_identity
            .entry((&principal.issuer, &principal.subject))
            .or_default()
            .push(principal);
    }
    let mut folded = BTreeMap::<PermissionPrincipalId, PermissionPrincipalId>::new();
    let mut disabled = BTreeSet::new();
    for ((issuer, subject), principals) in by_identity {
        if principals.len() < 2 {
            continue;
        }
        let derived = derived_principal_id(issuer, subject);
        let Some(survivor) = principals
            .iter()
            .find(|principal| principal.id == derived)
            .or_else(|| principals.iter().min_by(|a, b| a.id.cmp(&b.id)))
        else {
            continue;
        };
        if principals.iter().any(|principal| !principal.enabled) {
            disabled.insert(survivor.id.clone());
        }
        for principal in &principals {
            if principal.id != survivor.id {
                folded.insert(principal.id.clone(), survivor.id.clone());
            }
        }
    }
    if folded.is_empty() {
        return;
    }
    let survivor = |id: &mut PermissionPrincipalId| {
        if let Some(kept) = folded.get(id) {
            id.clone_from(kept);
        }
    };
    let grantee = |grantee: &mut PermissionGrantee| {
        if let PermissionGrantee::Principal(id) = grantee {
            survivor(id);
        }
    };
    document
        .principals
        .retain(|principal| !folded.contains_key(&principal.id));
    for principal in &mut document.principals {
        if disabled.contains(&principal.id) {
            principal.enabled = false;
        }
    }
    for membership in &mut document.memberships {
        survivor(&mut membership.principal_id);
    }
    for binding in &mut document.bindings {
        grantee(&mut binding.grantee);
    }
    for permission_override in &mut document.overrides {
        grantee(&mut permission_override.grantee);
    }
    for grant in &mut document.grants {
        if let PermissionGrantSubject::Principal(id) = &mut grant.subject {
            survivor(id);
        }
    }
    keep_lowest(
        &mut document.memberships,
        |row| (row.principal_id.clone(), row.group_id.clone()),
        |_, _| {},
    );
    keep_lowest(
        &mut document.bindings,
        |row| (row.role_id.clone(), row.grantee.clone()),
        |_, _| {},
    );
    keep_lowest(
        &mut document.overrides,
        |row| (row.grantee.clone(), row.rule.scope.clone()),
        |kept, row| {
            if row.rule.effect == PermissionEffect::Allow {
                kept.rule.effect = PermissionEffect::Allow;
            }
        },
    );
    keep_lowest(
        &mut document.grants,
        |row| (row.resource.clone(), row.subject.clone()),
        |kept, row| {
            for scope in row.allow {
                if !kept.allow.contains(&scope) {
                    kept.allow.push(scope);
                }
            }
        },
    );
}

/// Keep the lowest-ID row of each key, passing every other row to `join`
/// with the row kept for its key.
fn keep_lowest<T: WithId, K: Ord>(
    rows: &mut Vec<T>,
    key: impl Fn(&T) -> K,
    mut join: impl FnMut(&mut T, T),
) {
    rows.sort_by_key(WithId::id);
    let mut kept = Vec::<T>::with_capacity(rows.len());
    let mut positions = BTreeMap::<K, usize>::new();
    for row in std::mem::take(rows) {
        let row_key = key(&row);
        if let Some(first) = positions.get(&row_key).and_then(|&at| kept.get_mut(at)) {
            join(first, row);
        } else {
            positions.insert(row_key, kept.len());
            kept.push(row);
        }
    }
    *rows = kept;
}

pub fn validate(document: &PermissionDocument, require_known_scopes: bool) -> PermissionResult<()> {
    let principals = ids(&document.principals, "principal ID")?;
    let groups = ids(&document.groups, "group ID")?;
    ids(&document.memberships, "membership ID")?;
    let roles = ids(&document.roles, "role ID")?;
    ids(&document.bindings, "role binding ID")?;
    ids(&document.overrides, "override ID")?;
    ids(&document.grants, "grant ID")?;
    ids(&document.role_rules, "role rule ID")?;

    validate_named_records(document, require_known_scopes)?;
    let mut memberships = BTreeSet::new();
    for membership in &document.memberships {
        authority(&membership.authority_id)?;
        if !principals.contains(&membership.principal_id.to_string())
            || !groups.contains(&membership.group_id.to_string())
        {
            return Err(invalid(
                "membership references a missing principal or group",
            ));
        }
        if !memberships.insert((&membership.principal_id, &membership.group_id)) {
            return Err(invalid("duplicate principal and group membership"));
        }
    }
    let mut bindings = BTreeSet::new();
    for binding in &document.bindings {
        authority(&binding.authority_id)?;
        if !(roles.contains(binding.role_id.as_ref())
            || binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
            || !grantee_exists(&binding.grantee, &principals, &groups)
        {
            return Err(invalid("role binding references a missing role or grantee"));
        }
        if !bindings.insert((&binding.role_id, &binding.grantee)) {
            return Err(invalid("duplicate role and grantee binding"));
        }
    }
    let mut overrides = BTreeSet::new();
    for permission_override in &document.overrides {
        authority(&permission_override.authority_id)?;
        rule(&permission_override.rule, require_known_scopes)?;
        if !grantee_exists(&permission_override.grantee, &principals, &groups) {
            return Err(invalid("permission override references a missing grantee"));
        }
        if !overrides.insert((
            &permission_override.grantee,
            &permission_override.rule.scope,
        )) {
            return Err(invalid("duplicate grantee and scope override"));
        }
    }
    validate_grants(document, &principals, &roles, require_known_scopes)?;
    validate_role_rules(document, &roles)
}

/// The checks every edit of the policy passes, whoever makes it: the document
/// validates, and no scope the catalog lacks is introduced. A scope that `before`
/// already held stays editable, so a policy written before a scope was removed
/// can still be changed.
pub fn validate_edit(
    before: &PermissionDocument,
    after: &PermissionDocument,
) -> PermissionResult<()> {
    validate(after, false)?;
    let stale = unknown_scopes(before);
    if let Some(scope) = unknown_scopes(after).difference(&stale).next() {
        return Err(invalid(format!("unknown permission scope: {scope}")));
    }
    Ok(())
}

fn validate_role_rules(
    document: &PermissionDocument,
    roles: &BTreeSet<String>,
) -> PermissionResult<()> {
    let mut keys = BTreeSet::new();
    for role_rule in &document.role_rules {
        authority(&role_rule.authority_id)?;
        let role = role_rule.role_id.as_ref();
        if !(roles.contains(role) || role == SUPERADMIN_ROLE_ID) {
            return Err(invalid("role rule references a missing role"));
        }
        let valid = match &role_rule.email {
            PermissionEmailMatch::Exact(email) => normalize_email(email).is_some(),
            PermissionEmailMatch::Domain(domain) => {
                domain.contains('.')
                    && !domain.contains('@')
                    && !domain.chars().any(char::is_whitespace)
            }
            PermissionEmailMatch::Pattern(pattern) => {
                pattern.contains('@') && !pattern.chars().any(char::is_whitespace)
            }
        };
        let (PermissionEmailMatch::Exact(value)
        | PermissionEmailMatch::Domain(value)
        | PermissionEmailMatch::Pattern(value)) = &role_rule.email;
        text(value, "role rule email")?;
        if !valid {
            return Err(invalid(format!("invalid role rule email: {value}")));
        }
        if !keys.insert((&role_rule.role_id, &role_rule.email)) {
            return Err(invalid("duplicate role and email rule"));
        }
    }
    Ok(())
}

/// The trimmed address with its domain lowercased, when it has a nonempty
/// local part and a dotted domain.
pub fn normalize_email(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (local, domain) = raw.rsplit_once('@')?;
    (!local.is_empty()
        && domain.contains('.')
        && raw.len() <= 254
        && !raw.chars().any(|c| c.is_whitespace() || c.is_control()))
    .then(|| format!("{local}@{}", domain.to_ascii_lowercase()))
}

/// The identity's email when the token marks it verified: the host-trusted
/// `verified_email` claim, or `email` with `email_verified: true`.
pub fn verified_email(claims: &serde_json::Value) -> Option<String> {
    let raw = claims
        .get("verified_email")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            (claims.get("email_verified") == Some(&serde_json::Value::Bool(true)))
                .then(|| claims.get("email").and_then(serde_json::Value::as_str))
                .flatten()
        })?;
    normalize_email(raw)
}

/// `email` is normalized.
fn email_matches(rule: &PermissionEmailMatch, email: &str) -> bool {
    match rule {
        PermissionEmailMatch::Exact(exact) => normalize_email(exact).as_deref() == Some(email),
        PermissionEmailMatch::Domain(domain) => email
            .rsplit_once('@')
            .is_some_and(|(_, at)| at == domain.trim().to_ascii_lowercase()),
        PermissionEmailMatch::Pattern(pattern) => {
            let pattern = pattern.trim();
            let pattern = pattern.rsplit_once('@').map_or_else(
                || pattern.to_owned(),
                |(local, domain)| format!("{local}@{}", domain.to_ascii_lowercase()),
            );
            glob(
                &pattern.chars().collect::<Vec<_>>(),
                &email.chars().collect::<Vec<_>>(),
            )
        }
    }
}

/// `*` matches any run of characters, `?` exactly one. Linear backtracking
/// to the last star, so no pattern is exponential.
fn glob(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0_usize, 0_usize);
    let mut star: Option<(usize, usize)> = None;
    while let Some(&current) = text.get(t) {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p = p.saturating_add(1);
            }
            Some(&wanted) if wanted == '?' || wanted == current => {
                p = p.saturating_add(1);
                t = t.saturating_add(1);
            }
            _ => match star {
                Some((star_p, star_t)) => {
                    let resumed = star_t.saturating_add(1);
                    p = star_p.saturating_add(1);
                    t = resumed;
                    star = Some((star_p, resumed));
                }
                None => return false,
            },
        }
    }
    pattern
        .get(p..)
        .is_some_and(|rest| rest.iter().all(|&c| c == '*'))
}

fn validate_grants(
    document: &PermissionDocument,
    principals: &BTreeSet<String>,
    roles: &BTreeSet<String>,
    require_known_scopes: bool,
) -> PermissionResult<()> {
    let mut keys = BTreeSet::new();
    for grant in &document.grants {
        authority(&grant.authority_id)?;
        text(&grant.resource.entity_type, "grant resource type")?;
        text(&grant.resource.id, "grant resource ID")?;
        let subject_exists = match &grant.subject {
            PermissionGrantSubject::Role(id) => roles.contains(id.as_ref()),
            PermissionGrantSubject::Principal(id) => principals.contains(id.as_ref()),
        };
        if !subject_exists {
            return Err(invalid("permission grant references a missing subject"));
        }
        if !keys.insert((&grant.resource, &grant.subject)) {
            return Err(invalid("duplicate resource and subject grant"));
        }
        let mut seen = BTreeSet::new();
        for scope in &grant.allow {
            scope_name(scope, require_known_scopes)?;
            if !seen.insert(scope) {
                return Err(invalid(format!("grant names scope {scope} more than once")));
            }
        }
    }
    Ok(())
}

fn upsert<T: WithId + Clone>(rows: &mut Vec<T>, value: &T) {
    if let Some(existing) = rows.iter_mut().find(|row| row.id() == value.id()) {
        *existing = value.clone();
    } else {
        rows.push(value.clone());
    }
}

/// The id `grant` is stored under: the grant its subject already has on its
/// row, whatever id the edit names, else the edited grant's own id if it
/// exists, else the id every host derives for the pair. Edits that add a
/// grant for one pair therefore meet in one row.
fn grant_id(grants: &[PermissionGrant], grant: &PermissionGrant) -> PermissionGrantId {
    grants
        .iter()
        .find(|row| row.resource == grant.resource && row.subject == grant.subject)
        .or_else(|| grants.iter().find(|row| row.id == grant.id))
        .map_or_else(
            || PermissionGrant::id_for(&grant.resource, &grant.subject),
            |row| row.id.clone(),
        )
}

fn remove<T: WithId>(rows: &mut Vec<T>, id: &str) {
    rows.retain(|row| row.id().as_ref() != id);
}

/// One edit of an administrative batch, of either public change type.
#[derive(Clone, Debug)]
pub enum Change {
    Permission(PermissionChange),
    Grant(PermissionGrantChange),
    RoleRule(PermissionRoleRuleChange),
}

impl From<PermissionRoleRuleChange> for Change {
    fn from(change: PermissionRoleRuleChange) -> Self {
        Self::RoleRule(change)
    }
}

impl From<PermissionChange> for Change {
    fn from(change: PermissionChange) -> Self {
        Self::Permission(change)
    }
}

impl From<PermissionGrantChange> for Change {
    fn from(change: PermissionGrantChange) -> Self {
        Self::Grant(change)
    }
}

pub fn apply_changes(document: &mut PermissionDocument, changes: &[Change]) {
    for change in changes {
        let change = match change {
            Change::Permission(change) => change,
            Change::Grant(PermissionGrantChange::Upsert(value)) => {
                let mut value = value.clone();
                value.id = grant_id(&document.grants, &value);
                upsert(&mut document.grants, &value);
                continue;
            }
            Change::Grant(PermissionGrantChange::Delete(id)) => {
                remove(&mut document.grants, id.as_ref());
                continue;
            }
            Change::RoleRule(PermissionRoleRuleChange::Upsert(value)) => {
                upsert(&mut document.role_rules, value);
                continue;
            }
            Change::RoleRule(PermissionRoleRuleChange::Delete(id)) => {
                remove(&mut document.role_rules, id.as_ref());
                continue;
            }
        };
        match change {
            PermissionChange::UpsertPrincipal(value) => upsert(&mut document.principals, value),
            PermissionChange::DeletePrincipal(id) => {
                remove(&mut document.principals, id.as_ref());
            }
            PermissionChange::UpsertGroup(value) => upsert(&mut document.groups, value),
            PermissionChange::DeleteGroup(id) => remove(&mut document.groups, id.as_ref()),
            PermissionChange::UpsertMembership(value) => upsert(&mut document.memberships, value),
            PermissionChange::DeleteMembership(id) => {
                remove(&mut document.memberships, id.as_ref());
            }
            PermissionChange::UpsertRole(value) => upsert(&mut document.roles, value),
            PermissionChange::DeleteRole(id) => remove(&mut document.roles, id.as_ref()),
            PermissionChange::UpsertRoleBinding(value) => upsert(&mut document.bindings, value),
            PermissionChange::DeleteRoleBinding(id) => {
                remove(&mut document.bindings, id.as_ref());
            }
            PermissionChange::UpsertOverride(value) => upsert(&mut document.overrides, value),
            PermissionChange::DeleteOverride(id) => {
                remove(&mut document.overrides, id.as_ref());
            }
        }
    }
}

const fn kind_matches(stored: PermissionPrincipalKind, verified: &PrincipalKind) -> bool {
    matches!(
        (stored, verified),
        (PermissionPrincipalKind::User, PrincipalKind::User)
            | (PermissionPrincipalKind::Service, PrincipalKind::Service)
            | (PermissionPrincipalKind::Agent, PrincipalKind::Agent)
    )
}

/// One accepted policy with each caller's records located in it, so a check
/// reads the caller's own records and not every record of the policy.
pub struct IndexedPolicy {
    snapshot: Arc<PermissionSnapshot>,
    /// Issuer, then subject, to the principal's position.
    principals: HashMap<String, HashMap<String, usize>>,
    bindings: Positions,
    overrides: Positions,
    principal_grants: Positions,
    role_grants: Vec<usize>,
}

/// Positions in one of the document's lists, by the principal they name.
type Positions = HashMap<PermissionPrincipalId, Vec<usize>>;

impl IndexedPolicy {
    pub fn new(snapshot: Arc<PermissionSnapshot>) -> Self {
        let document = &snapshot.document;
        let mut principals = HashMap::<String, HashMap<String, usize>>::new();
        for (at, principal) in document.principals.iter().enumerate() {
            principals
                .entry(principal.issuer.clone())
                .or_default()
                .entry(principal.subject.clone())
                .or_insert(at);
        }
        let by_grantee = |grantees: &mut dyn Iterator<Item = &PermissionGrantee>| {
            let mut positions = Positions::new();
            for (at, grantee) in grantees.enumerate() {
                if let PermissionGrantee::Principal(id) = grantee {
                    positions.entry(id.clone()).or_default().push(at);
                }
            }
            positions
        };
        let bindings = by_grantee(&mut document.bindings.iter().map(|row| &row.grantee));
        let overrides = by_grantee(&mut document.overrides.iter().map(|row| &row.grantee));
        let mut principal_grants = Positions::new();
        let mut role_grants = Vec::new();
        for (at, grant) in document.grants.iter().enumerate() {
            match &grant.subject {
                PermissionGrantSubject::Principal(id) => {
                    principal_grants.entry(id.clone()).or_default().push(at);
                }
                PermissionGrantSubject::Role(_) => role_grants.push(at),
            }
        }
        Self {
            snapshot,
            principals,
            bindings,
            overrides,
            principal_grants,
            role_grants,
        }
    }

    pub const fn snapshot(&self) -> &Arc<PermissionSnapshot> {
        &self.snapshot
    }

    fn principal(&self, issuer: &str, subject: &str) -> Option<&PermissionPrincipal> {
        let at = self.principals.get(issuer)?.get(subject)?;
        self.snapshot.document.principals.get(*at)
    }
}

impl std::ops::Deref for IndexedPolicy {
    type Target = PermissionSnapshot;
    fn deref(&self) -> &PermissionSnapshot {
        &self.snapshot
    }
}

/// The rows of `list` at the positions recorded for `principal`.
fn located<'a, T>(
    list: &'a [T],
    positions: &'a Positions,
    principal: &PermissionPrincipalId,
) -> impl Iterator<Item = &'a T> {
    positions
        .get(principal)
        .into_iter()
        .flatten()
        .filter_map(|at| list.get(*at))
}

pub fn explicit_decision(
    policy: &IndexedPolicy,
    identity: &AuthenticatedIdentity,
    scope: EntityScope,
    superadmin: Option<&AdminEmail>,
) -> ScopeDecision {
    resolve_explicit(policy, identity, scope, superadmin, None)
}

pub fn explicit_decision_sources(
    policy: &IndexedPolicy,
    identity: &AuthenticatedIdentity,
    scope: EntityScope,
    superadmin: Option<&AdminEmail>,
) -> (ScopeDecision, Vec<PermissionRuleSource>) {
    let mut sources = Vec::new();
    let decision = resolve_explicit(policy, identity, scope, superadmin, Some(&mut sources));
    (decision, sources)
}

/// The caller as the permission data sees it.
struct Caller<'a> {
    principal: Option<&'a PermissionPrincipal>,
    /// The principal's id, or for an unrecorded caller a key no id can equal.
    key: Arc<str>,
    /// Role ids held through a binding, an email rule, or the configured
    /// superadmin email, plus `@anonymous` and `@everyone`. Enabled state is not yet applied.
    roles: BTreeSet<&'a str>,
}

impl Caller<'_> {
    fn is_superadmin(&self) -> bool {
        self.roles.contains(SUPERADMIN_ROLE_ID)
    }
}

/// `None` for a delegated identity, and for one whose principal record is
/// disabled or of another kind. Group bindings are not consulted.
fn caller<'a>(
    policy: &'a IndexedPolicy,
    identity: &AuthenticatedIdentity,
    superadmin: Option<&AdminEmail>,
) -> Option<Caller<'a>> {
    if !identity.delegation.is_empty() {
        return None;
    }
    let document = &policy.snapshot.document;
    let principal = policy.principal(&identity.principal.issuer, &identity.principal.subject);
    if principal.is_some_and(|principal| {
        !principal.enabled || !kind_matches(principal.kind, &identity.principal.kind)
    }) {
        return None;
    }
    let email = (identity.principal.kind == PrincipalKind::User)
        .then(|| verified_email(&identity.claims))
        .flatten();
    let mut roles = BTreeSet::from([RoleKey::ANONYMOUS, RoleKey::EVERYONE]);
    if let Some(principal) = principal {
        roles.extend(
            located(&document.bindings, &policy.bindings, &principal.id)
                .map(|binding| binding.role_id.as_ref()),
        );
    }
    if let Some(email) = &email {
        roles.extend(
            document
                .role_rules
                .iter()
                .filter(|rule| email_matches(&rule.email, email))
                .map(|rule| rule.role_id.as_ref()),
        );
        if superadmin.is_some_and(|configured| configured.matches_email(email)) {
            roles.insert(SUPERADMIN_ROLE_ID);
        }
    }
    let key = principal.map_or_else(
        || {
            Arc::from(format!(
                "\0{}\0{}",
                identity.principal.issuer, identity.principal.subject
            ))
        },
        |principal| Arc::from(principal.id.as_ref()),
    );
    Some(Caller {
        principal,
        key,
        roles,
    })
}

/// Whether the caller holds the built-in superadmin role.
pub fn is_superadmin(
    policy: &IndexedPolicy,
    identity: &AuthenticatedIdentity,
    superadmin: Option<&AdminEmail>,
) -> bool {
    caller(policy, identity, superadmin).is_some_and(|caller| caller.is_superadmin())
}

/// The caller's verified email as access compilation reads it, for memo keys.
pub fn access_email(identity: &AuthenticatedIdentity) -> Option<String> {
    (identity.principal.kind == PrincipalKind::User)
        .then(|| verified_email(&identity.claims))
        .flatten()
}

/// One caller's row access: the union of the allows of `@anonymous`, `@everyone` and of
/// the enabled roles bound to the principal or granted by a matching email
/// rule, the principal's own allow overrides, and every row grant naming one
/// of those roles or the principal. Deny rules have no effect.
///
/// A superadmin compiles to unrestricted access, unless its token is
/// down-scoped: under [`CredentialScopeMode::TokenScopes`] it gets exactly the
/// scopes its token names, at Root.
///
/// Group bindings and group overrides are not consulted. A disabled or
/// kind-mismatched principal, and a delegated identity, compile to an Access
/// that allows nothing.
///
/// Under [`CredentialScopeMode::TokenScopes`] an allow survives only when the
/// token names that exact scope, as `SnapshotPolicy` checks it at the level
/// whose rule decided. Inheritance then applies through the surviving allows:
/// a token and rule both naming `Project:read` still grant `Scene:read`.
pub fn compile_access(
    policy: &IndexedPolicy,
    identity: &AuthenticatedIdentity,
    mode: CredentialScopeMode,
    superadmin: Option<&AdminEmail>,
) -> Arc<Access> {
    let Some(caller) = caller(policy, identity, superadmin) else {
        return deny_all();
    };
    let token = match mode {
        CredentialScopeMode::LocalGrants => None,
        CredentialScopeMode::TokenScopes => Some(identity.scopes.as_slice()),
    };
    if caller.is_superadmin() {
        let who = Who {
            principal: caller.key,
            roles: Arc::from([RoleKey(Arc::from(SUPERADMIN_ROLE_ID))]),
        };
        return match token {
            None => Access::unrestricted(who),
            Some(token) => {
                let catalog = PermissionCatalog::registered();
                let scopes = token.iter().filter_map(|name| parse_scope(catalog, name));
                let root = SubjectRef::Principal(who.principal.clone());
                Access::compile(who, [(root, Capability::new(scopes.collect()))], [])
            }
        };
    }
    compile_caller(policy, &caller, token)
}

/// Anonymous sessions have no principal, bindings, email rules or token.
/// Filter before compiling because `Access::compile` implicitly includes @everyone.
pub fn anonymous_access(policy: &IndexedPolicy) -> Arc<Access> {
    let document = &policy.snapshot.document;
    let Some(role) = document
        .roles
        .iter()
        .find(|role| role.enabled && role.id.as_ref() == RoleKey::ANONYMOUS)
    else {
        return deny_all();
    };
    let catalog = PermissionCatalog::registered();
    let key = RoleKey(Arc::from(RoleKey::ANONYMOUS));
    let subject = SubjectRef::Role(key.clone());
    let rules = role
        .rules
        .iter()
        .filter(|rule| rule.effect == PermissionEffect::Allow)
        .map(|rule| rule.scope.as_str());
    let role_grants = policy
        .role_grants
        .iter()
        .filter_map(|at| document.grants.get(*at));
    let grants = role_grants.filter_map(|grant| {
        if !matches!(&grant.subject, PermissionGrantSubject::Role(id) if id == &role.id) {
            return None;
        }
        grant_capability(catalog, None, grant, subject.clone())
    });
    Access::compile(
        Who {
            principal: Arc::from(""),
            roles: Arc::from([key]),
        },
        [(subject.clone(), capability(catalog, None, rules))],
        grants,
    )
}

pub fn deny_all() -> Arc<Access> {
    Access::compile(
        Who {
            principal: Arc::from(""),
            roles: Arc::from([]),
        },
        [],
        [],
    )
}

fn compile_caller(
    policy: &IndexedPolicy,
    caller: &Caller<'_>,
    token: Option<&[String]>,
) -> Arc<Access> {
    let document = &policy.snapshot.document;
    let catalog = PermissionCatalog::registered();
    let enabled = document.roles.iter().filter(|role| role.enabled);
    let roles = enabled
        .clone()
        .filter(|role| caller.roles.contains(role.id.as_ref()))
        .map(|role| RoleKey(Arc::from(role.id.as_ref())))
        .collect();
    let mut root = Vec::new();
    for role in enabled {
        let role_rules = role
            .rules
            .iter()
            .filter(|rule| rule.effect == PermissionEffect::Allow)
            .map(|rule| rule.scope.as_str());
        root.push((
            SubjectRef::Role(RoleKey(Arc::from(role.id.as_ref()))),
            capability(catalog, token, role_rules),
        ));
    }
    let overrides = caller
        .principal
        .into_iter()
        .flat_map(|principal| located(&document.overrides, &policy.overrides, &principal.id))
        .filter(|entry| entry.rule.effect == PermissionEffect::Allow)
        .map(|entry| entry.rule.scope.as_str());
    let principal_key = caller.key.clone();
    root.push((
        SubjectRef::Principal(principal_key.clone()),
        capability(catalog, token, overrides),
    ));
    // `Access::compile` keeps a grant only for a subject the caller is, so
    // other principals' grants are never read.
    let own = caller
        .principal
        .into_iter()
        .flat_map(|principal| located(&document.grants, &policy.principal_grants, &principal.id));
    let role_grants = policy
        .role_grants
        .iter()
        .filter_map(|at| document.grants.get(*at));
    let mut grants = Vec::new();
    for grant in own.chain(role_grants) {
        let subject = match &grant.subject {
            PermissionGrantSubject::Role(id) => SubjectRef::Role(RoleKey(Arc::from(id.as_ref()))),
            PermissionGrantSubject::Principal(id) => SubjectRef::Principal(Arc::from(id.as_ref())),
        };
        grants.extend(grant_capability(catalog, token, grant, subject));
    }
    Access::compile(
        Who {
            principal: principal_key,
            roles,
        },
        root,
        grants,
    )
}

fn grant_capability(
    catalog: &PermissionCatalog,
    token: Option<&[String]>,
    grant: &PermissionGrant,
    subject: SubjectRef,
) -> Option<(ResourceRef, SubjectRef, Capability)> {
    let resource = catalog.entity_scope(&grant.resource.entity_type, EntityAction::Read)?;
    Some((
        ResourceRef {
            entity_type: resource.entity_type,
            id: Arc::from(grant.resource.id.as_str()),
        },
        subject,
        capability(catalog, token, grant.allow.iter().map(String::as_str)),
    ))
}

/// Unknown scopes are dropped: no request can name them.
/// With a `token`, a scope it does not name is dropped.
fn capability<'a>(
    catalog: &PermissionCatalog,
    token: Option<&[String]>,
    scopes: impl Iterator<Item = &'a str>,
) -> Capability {
    Capability::new(
        scopes
            .filter(|name| token.is_none_or(|granted| granted.iter().any(|g| g == name)))
            .filter_map(|name| parse_scope(catalog, name))
            .collect(),
    )
}

fn parse_scope(catalog: &PermissionCatalog, name: &str) -> Option<EntityScope> {
    let (entity_type, action) = name.rsplit_once(':')?;
    let action = match action {
        "read" => EntityAction::Read,
        "write" => EntityAction::Write,
        "delete" => EntityAction::Delete,
        _ => return None,
    };
    catalog.entity_scope(entity_type, action)
}

/// `Allow` when `@everyone`, a role the caller holds, or an override on the
/// caller's principal allows `scope` itself; `Unset` otherwise, leaving type
/// inheritance to the caller. Deny rules have no effect.
fn resolve_explicit(
    policy: &IndexedPolicy,
    identity: &AuthenticatedIdentity,
    scope: EntityScope,
    superadmin: Option<&AdminEmail>,
    mut sources: Option<&mut Vec<PermissionRuleSource>>,
) -> ScopeDecision {
    let document = &policy.snapshot.document;
    let Some(caller) = caller(policy, identity, superadmin) else {
        return ScopeDecision::Deny;
    };
    if caller.is_superadmin() {
        return ScopeDecision::Allow;
    }
    let scope_name = scope.to_string();
    let allows =
        |rule: &PermissionRule| rule.effect == PermissionEffect::Allow && rule.scope == scope_name;
    let mut allowed = false;
    if let Some(principal) = caller.principal {
        for entry in located(&document.overrides, &policy.overrides, &principal.id) {
            if allows(&entry.rule) {
                allowed = true;
                if let Some(sources) = sources.as_deref_mut() {
                    sources.push(PermissionRuleSource::PrincipalOverride(
                        entry.id.to_string(),
                    ));
                }
            }
        }
    }
    for role in &document.roles {
        if role.enabled && caller.roles.contains(role.id.as_ref()) && role.rules.iter().any(allows)
        {
            allowed = true;
            if let Some(sources) = sources.as_deref_mut() {
                sources.push(PermissionRuleSource::Role(role.id.to_string()));
            }
        }
    }
    if allowed {
        ScopeDecision::Allow
    } else {
        ScopeDecision::Unset
    }
}

pub const fn protected_entities() -> [&'static str; 9] {
    [
        PermissionAuthority::ENTITY_NAME_STATIC,
        PermissionPrincipal::ENTITY_NAME_STATIC,
        PermissionGroup::ENTITY_NAME_STATIC,
        PermissionMembership::ENTITY_NAME_STATIC,
        PermissionRole::ENTITY_NAME_STATIC,
        PermissionRoleBinding::ENTITY_NAME_STATIC,
        PermissionOverride::ENTITY_NAME_STATIC,
        PermissionGrant::ENTITY_NAME_STATIC,
        PermissionRoleRule::ENTITY_NAME_STATIC,
    ]
}

/// At least one enabled principal is bound directly to the superadmin role.
pub fn has_administrator(document: &PermissionDocument) -> bool {
    let bound: BTreeSet<&PermissionPrincipalId> = document
        .bindings
        .iter()
        .filter(|binding| binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
        .filter_map(|binding| match &binding.grantee {
            PermissionGrantee::Principal(id) => Some(id),
            PermissionGrantee::Group(_) => None,
        })
        .collect();
    !bound.is_empty()
        && document
            .principals
            .iter()
            .any(|principal| principal.enabled && bound.contains(&principal.id))
}

/// The lockout guard. A configured superadmin email always leaves a way in.
/// Otherwise a change may not leave the policy without a bound superadmin,
/// unless the policy it replaces had none either: documents written before
/// the built-in role existed stay editable until one is bound.
pub fn locks_out(
    before: Option<&PermissionDocument>,
    after: &PermissionDocument,
    superadmin_configured: bool,
) -> bool {
    !superadmin_configured && !has_administrator(after) && before.is_none_or(has_administrator)
}

/// Whether `before` and `after` grant superadmin through the same bindings
/// and email rules. Only a superadmin may change that.
pub fn superadmin_grants_unchanged(
    before: &PermissionDocument,
    after: &PermissionDocument,
) -> bool {
    fn granting<T: WithId>(rows: &[T], role: impl Fn(&T) -> &str) -> Vec<&T> {
        let mut rows: Vec<_> = rows
            .iter()
            .filter(|row| role(row) == SUPERADMIN_ROLE_ID)
            .collect();
        rows.sort_by_key(|row| row.id());
        rows
    }
    fn bindings(document: &PermissionDocument) -> Vec<&PermissionRoleBinding> {
        granting(&document.bindings, |binding| binding.role_id.as_ref())
    }
    fn rules(document: &PermissionDocument) -> Vec<&PermissionRoleRule> {
        granting(&document.role_rules, |rule| rule.role_id.as_ref())
    }
    bindings(before) == bindings(after) && rules(before) == rules(after)
}

pub const fn required_scope(change: &Change) -> EntityScope {
    let change = match change {
        Change::Permission(change) => change,
        Change::Grant(change) => {
            let action = match change {
                PermissionGrantChange::Upsert(_) => EntityAction::Write,
                PermissionGrantChange::Delete(_) => EntityAction::Delete,
            };
            return EntityScope {
                entity_type: PermissionGrant::ENTITY_NAME_STATIC,
                action,
            };
        }
        Change::RoleRule(change) => {
            let action = match change {
                PermissionRoleRuleChange::Upsert(_) => EntityAction::Write,
                PermissionRoleRuleChange::Delete(_) => EntityAction::Delete,
            };
            return EntityScope {
                entity_type: PermissionRoleRule::ENTITY_NAME_STATIC,
                action,
            };
        }
    };
    let (entity_type, action) = match change {
        PermissionChange::UpsertPrincipal(_) => {
            (PermissionPrincipal::ENTITY_NAME_STATIC, EntityAction::Write)
        }
        PermissionChange::DeletePrincipal(_) => (
            PermissionPrincipal::ENTITY_NAME_STATIC,
            EntityAction::Delete,
        ),
        PermissionChange::UpsertGroup(_) => {
            (PermissionGroup::ENTITY_NAME_STATIC, EntityAction::Write)
        }
        PermissionChange::DeleteGroup(_) => {
            (PermissionGroup::ENTITY_NAME_STATIC, EntityAction::Delete)
        }
        PermissionChange::UpsertMembership(_) => (
            PermissionMembership::ENTITY_NAME_STATIC,
            EntityAction::Write,
        ),
        PermissionChange::DeleteMembership(_) => (
            PermissionMembership::ENTITY_NAME_STATIC,
            EntityAction::Delete,
        ),
        PermissionChange::UpsertRole(_) => {
            (PermissionRole::ENTITY_NAME_STATIC, EntityAction::Write)
        }
        PermissionChange::DeleteRole(_) => {
            (PermissionRole::ENTITY_NAME_STATIC, EntityAction::Delete)
        }
        PermissionChange::UpsertRoleBinding(_) => (
            PermissionRoleBinding::ENTITY_NAME_STATIC,
            EntityAction::Write,
        ),
        PermissionChange::DeleteRoleBinding(_) => (
            PermissionRoleBinding::ENTITY_NAME_STATIC,
            EntityAction::Delete,
        ),
        PermissionChange::UpsertOverride(_) => {
            (PermissionOverride::ENTITY_NAME_STATIC, EntityAction::Write)
        }
        PermissionChange::DeleteOverride(_) => {
            (PermissionOverride::ENTITY_NAME_STATIC, EntityAction::Delete)
        }
    };
    EntityScope {
        entity_type,
        action,
    }
}
