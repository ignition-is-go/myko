//! Who may do what is said by the rows of this server alone.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;
mod outside;

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use myko::{
    prelude::*,
    wire::{MEvent, MEventType},
};
use myko_auth::{
    AccessPolicy, AuthenticatedIdentity, Content, EntityAction, EntityScope, Principal,
    PrincipalKind, ResourceRef,
};
use myko_entry::Root;
use myko_permissions::{
    AUTHORITY_ID, CredentialScopeMode, PermissionAuditActor, PermissionAuthority,
    PermissionChangeMode, PermissionEffect, PermissionGrantee, PermissionPrincipal,
    PermissionPrincipalKind, PermissionRole, PermissionRoleBinding, PermissionRule, Permissions,
    SUPERADMIN_ROLE_ID,
};
use myko_server::DurableStore as _;
use outside::{Peer, Plan, Site, accepted, here, shared_with_a_peer};
use serde_json::Value;

const ISSUER: &str = "https://login.example.com/";

fn may_read(site: &Site, name: &str) -> bool {
    let permissions = Permissions::from_entities(CredentialScopeMode::LocalGrants);
    permissions.attach(site.ctx()).unwrap();
    let identity = AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: ISSUER.into(),
            subject: name.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now() + Duration::from_mins(10),
    };
    let scope = EntityScope {
        entity_type: Plan::ENTITY_NAME_STATIC,
        action: EntityAction::Read,
    };
    let row = ResourceRef {
        entity_type: Plan::ENTITY_NAME_STATIC,
        id: "p".into(),
    };
    let row = Content::Under(Arc::from([Arc::from([row])]));
    permissions.access(&identity).allows(scope, &row)
}

fn authority() -> PermissionAuthority {
    PermissionAuthority {
        id: AUTHORITY_ID.into(),
        revision: 1,
        change_id: "first".into(),
        actor: PermissionAuditActor::Operator {
            identity: "operator".into(),
        },
        reason: "first".into(),
        mode: PermissionChangeMode::Bootstrap,
    }
}

/// `name` as one who may do everything.
fn superadmin(name: &str) -> (PermissionPrincipal, PermissionRoleBinding) {
    let principal = PermissionPrincipal {
        id: format!("principal-{name}").into(),
        authority_id: AUTHORITY_ID.into(),
        issuer: ISSUER.into(),
        subject: name.into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: name.into(),
        email: None,
    };
    let binding = PermissionRoleBinding {
        id: format!("binding-{name}").into(),
        authority_id: AUTHORITY_ID.into(),
        role_id: SUPERADMIN_ROLE_ID.into(),
        grantee: PermissionGrantee::Principal(principal.id.clone()),
    };
    (principal, binding)
}

/// The role of a reader, which may read plans or nothing.
fn reader(reads_plans: bool) -> PermissionRole {
    let scope = EntityScope {
        entity_type: Plan::ENTITY_NAME_STATIC,
        action: EntityAction::Read,
    };
    let rule = PermissionRule {
        scope: scope.to_string(),
        effect: PermissionEffect::Allow,
    };
    PermissionRole {
        id: "reader".into(),
        authority_id: AUTHORITY_ID.into(),
        name: "reader".into(),
        enabled: true,
        rules: if reads_plans { vec![rule] } else { Vec::new() },
    }
}

/// `row` as an entry of the peer under `root`.
fn from_peer(peer: &mut Peer, root: Root, row: &MEvent) -> Vec<u8> {
    let fields = row.item.as_object().unwrap().iter();
    let fields: Vec<_> = fields.map(|(name, it)| (&**name, it.to_string())).collect();
    let fields: Vec<_> = fields.iter().map(|(name, it)| (*name, &**it)).collect();
    let id = row.item["id"].as_str().unwrap();
    peer.write(root, here(&row.item_type), id, &fields)
}

fn event<T: Eventable + AnyItem>(row: &T) -> MEvent {
    MEvent::from_item(row, MEventType::SET, "h")
}

#[test]
fn a_row_that_another_node_wrote_gives_nobody_a_right() {
    // With the authority of this server, and with one that comes along.
    for has_authority in [true, false] {
        let (mut site, mut peer, root) = shared_with_a_peer("ri-rights");
        let store = |site: &Site, event| site.store().persister().persist(event).unwrap();
        if has_authority {
            let (principal, binding) = superadmin("ann");
            store(&site, event(&authority()));
            store(&site, event(&principal));
            store(&site, event(&binding));
        }
        let (principal, binding) = superadmin("ben");
        let mut rows = vec![event(&principal), event(&binding)];
        if !has_authority {
            rows.push(event(&authority()));
        }
        let entries = rows.iter().map(|row| from_peer(&mut peer, root, row));
        accepted(&site.receive(entries.collect()));
        for _ in 0..2 {
            site.restart();
            assert_eq!(may_read(&site, "ann"), has_authority);
            assert!(
                !may_read(&site, "ben"),
                "its own authority: {has_authority}"
            );
        }
    }
}

#[test]
fn a_role_gives_what_this_server_says_it_gives() {
    let (mut site, mut peer, root) = shared_with_a_peer("ri-role");
    let store = |site: &Site, event| site.store().persister().persist(event).unwrap();
    let (principal, mut binding) = superadmin("ann");
    binding.role_id = "reader".into();
    store(&site, event(&authority()));
    store(&site, event(&principal));
    store(&site, event(&reader(false)));
    store(&site, event(&binding));
    let role = from_peer(&mut peer, root, &event(&reader(true)));
    accepted(&site.receive(vec![role]));
    for _ in 0..2 {
        site.restart();
        assert!(!may_read(&site, "ann"));
    }
    // The same role gives the right when it is written here.
    store(&site, event(&reader(true)));
    site.restart();
    assert!(may_read(&site, "ann"));
}
