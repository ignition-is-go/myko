#![cfg(feature = "ssr")]

use leptos::{prelude::*, reactive::owner::Owner};
use myko_permissions_leptos::{
    EVERYONE_ROLE_ID, EmailMatchKind, EmailRoleRulesEditor, PermissionConnection,
    PermissionMutationState, ResourceGrantsEditor, SuperadminList, SuperadminSource, email_match,
    grantable_scopes, myko_permissions::*, parse_grant_subject, resource_grants, set_grant_scope,
    superadmins,
};

fn project() -> PermissionResource {
    PermissionResource {
        entity_type: "Project".into(),
        id: "p1".into(),
    }
}

fn entity(entity_type: &str, parents: &[&str]) -> PermissionEntityDescription {
    PermissionEntityDescription {
        securable: false,
        entity_type: entity_type.into(),
        parents: parents.iter().map(|parent| (*parent).into()).collect(),
        scopes: ["read", "write"]
            .iter()
            .map(|action| format!("{entity_type}:{action}"))
            .collect(),
    }
}

fn role(id: &str, name: &str) -> PermissionRole {
    PermissionRole {
        id: id.into(),
        authority_id: AUTHORITY_ID.into(),
        name: name.into(),
        enabled: true,
        rules: vec![],
    }
}

fn grant(id: &str, subject: PermissionGrantSubject, allow: &[&str]) -> PermissionGrant {
    PermissionGrant {
        id: id.into(),
        authority_id: AUTHORITY_ID.into(),
        resource: project(),
        subject,
        allow: allow.iter().map(|scope| (*scope).into()).collect(),
    }
}

fn document() -> PermissionDocument {
    PermissionDocument {
        principals: vec![PermissionPrincipal {
            email: None,
            id: "ada".into(),
            authority_id: AUTHORITY_ID.into(),
            issuer: "issuer".into(),
            subject: "ada".into(),
            kind: PermissionPrincipalKind::User,
            enabled: true,
            name: "Ada".into(),
        }],
        roles: vec![role(EVERYONE_ROLE_ID, "Everyone"), role("ops", "Operators")],
        bindings: vec![PermissionRoleBinding {
            id: "b1".into(),
            authority_id: AUTHORITY_ID.into(),
            role_id: SUPERADMIN_ROLE_ID.into(),
            grantee: PermissionGrantee::Principal("ada".into()),
        }],
        grants: vec![
            grant(
                "g1",
                PermissionGrantSubject::Principal("ada".into()),
                &["Project:write"],
            ),
            grant(
                "g2",
                PermissionGrantSubject::Role(EVERYONE_ROLE_ID.into()),
                &["Project:read"],
            ),
        ],
        role_rules: vec![PermissionRoleRule {
            id: "r1".into(),
            authority_id: AUTHORITY_ID.into(),
            role_id: SUPERADMIN_ROLE_ID.into(),
            email: PermissionEmailMatch::Domain("example.com".into()),
        }],
        ..PermissionDocument::default()
    }
}

fn structure() -> PermissionStructure {
    PermissionStructure {
        version: PERMISSION_STRUCTURE_VERSION,
        status: PermissionInspectionStatus::Ready,
        message: String::new(),
        revision: Some(3),
        entities: vec![
            entity("Project", &[]),
            entity("Scene", &["Project"]),
            entity("Camera", &[]),
        ],
        operations: vec![],
        document: Some(document()),
        commands: vec![PermissionCommandCapability {
            operation: "ApplyPermissionGrantChanges".into(),
            allowed: true,
        }],
    }
}

#[test]
fn grantable_scopes_cover_the_type_and_its_descendants_only() {
    let scopes = grantable_scopes(&structure().entities, "Project");
    assert_eq!(
        scopes,
        ["Project:read", "Project:write", "Scene:read", "Scene:write"]
    );
}

#[test]
fn grants_on_a_row_list_everyone_first() {
    let grants = resource_grants(&document(), &project());
    let labels: Vec<_> = grants
        .iter()
        .map(|grant| grant.subject_label.as_str())
        .collect();
    assert_eq!(labels, ["Everyone", "Ada"]);
}

#[test]
fn clearing_the_last_scope_deletes_the_grant() {
    let existing = grant(
        "g",
        PermissionGrantSubject::Role("ops".into()),
        &["Project:read"],
    );
    assert!(matches!(
        set_grant_scope(&existing, "Scene:write", true),
        PermissionGrantChange::Upsert(added) if added.allow == ["Project:read", "Scene:write"]
    ));
    assert!(matches!(
        set_grant_scope(&existing, "Project:read", false),
        PermissionGrantChange::Delete(id) if id.as_ref() == "g"
    ));
}

#[test]
fn subject_keys_round_trip() {
    for subject in [
        PermissionGrantSubject::Role(EVERYONE_ROLE_ID.into()),
        PermissionGrantSubject::Principal("ada".into()),
    ] {
        let key = myko_permissions_leptos::grant_subject_key(&subject);
        assert_eq!(parse_grant_subject(&key), Some(subject));
    }
    assert_eq!(parse_grant_subject("group:x"), None);
}

#[test]
fn email_matches_reject_shapes_their_kind_cannot_match() {
    assert_eq!(
        email_match(EmailMatchKind::Domain, " @example.com "),
        Ok(PermissionEmailMatch::Domain("example.com".into()))
    );
    assert!(email_match(EmailMatchKind::Exact, "example.com").is_err());
    assert!(email_match(EmailMatchKind::Domain, "ada@example.com").is_err());
    assert!(email_match(EmailMatchKind::Pattern, "").is_err());
}

#[test]
fn superadmins_include_bindings_and_email_rules() {
    let entries = superadmins(&document());
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| entry.name == "Ada"
                && entry.source == SuperadminSource::Binding("b1".into()))
    );
    assert!(entries.iter().any(|entry| entry.name == "example.com"
        && entry.source == SuperadminSource::EmailRule("r1".into())));
}

fn connection() -> PermissionConnection {
    provide_context(myko::client::MykoClient::new());
    PermissionConnection {
        structure: Signal::stored(Some(structure())),
        selected_principal: RwSignal::new(None),
        inspection: Signal::stored(None),
        mutation: RwSignal::new(PermissionMutationState::Idle),
        save_role: Callback::new(|_| {}),
        save_membership: Callback::new(|_| {}),
    }
}

#[test]
fn access_components_render_grants_rules_and_superadmins() {
    Owner::new().with(|| {
        let permissions = connection();
        let html = view! { <ResourceGrantsEditor permissions resource=project()/> }.to_html();
        assert!(html.contains("Everyone"));
        assert!(html.contains("Scene:write"));
        assert!(html.contains("Operators"));
        assert!(!html.contains("Camera:read"));
        let html = view! { <EmailRoleRulesEditor permissions/> }.to_html();
        assert!(html.contains("example.com"));
        assert!(html.contains("Superadmin"));
        let html = view! { <SuperadminList permissions/> }.to_html();
        assert!(html.contains("Ada"));
        assert!(html.contains("Email rule"));
    });
}
