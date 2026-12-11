//! The built-in superadmin role, email-to-role rules, and ignored groups,
//! through real administration commands.
#![allow(deprecated, clippy::panic_in_result_fn)]

use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, SystemTime},
};

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::MykoServerContext,
    wire::{MykoMessage, query::WrappedQuery},
};
use myko_auth::{
    AccessPolicy, AuthError, AuthSession, AuthenticatedIdentity, Authenticator,
    AuthorizationRequest, Content, Credentials, EntityAction, EntityScope, MykoAuthProvider,
    OperationKind, PermissionCatalog, Principal, PrincipalKind, ResourceRef, RoleKey, ScopePolicy,
    ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, AdminEmail, ApplyPermissionChanges, ApplyPermissionOverwriteChanges,
    CredentialScopeMode, MemoryPermissionStorage, OperatorPrincipal, PermissionAuthorityId,
    PermissionChange, PermissionChangeResult, PermissionEffect, PermissionEmailMatch,
    PermissionGrantee, PermissionGroup, PermissionMembership, PermissionOverride,
    PermissionOverwrite, PermissionOverwriteChange, PermissionOverwriteSubject,
    PermissionPrincipal, PermissionPrincipalKind, PermissionResource, PermissionRole,
    PermissionRoleBinding, PermissionRoleRule, PermissionRoleRuleId, PermissionRule, Permissions,
    RemovePermissionRoleRule, SUPERADMIN_ROLE_ID, SetPermissionRoleRule, bootstrap,
};
use myko_server::{GatewayAccess, MykoServer, router::route_connection_with_auth};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Attempt<'a> = Box<dyn Fn() -> TestResult + 'a>;
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item(securable)]
    pub struct SaProject {
        pub name: String,
    }
}
pub mod scene {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    use super::project::{SaProject, SaProjectId};

    #[myko::myko_item]
    pub struct SaScene {
        #[belongs_to(SaProject)]
        pub project_id: SaProjectId,
        pub name: String,
    }
}
use project::SaProject;
use scene::SaScene;

const VENDOR_EMAIL: &str = "Ada@VENDOR.com";
const OWNER_EMAIL: &str = "owner@example.com";

struct Fixture {
    server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    permissions: Arc<Permissions>,
    authorizer: Arc<ScopedAuthorizer>,
}

/// `admin` is bootstrapped as superadmin unless `superadmin_email` is given,
/// in which case the store starts empty.
fn fixture(superadmin_email: Option<&str>) -> TestResult<Fixture> {
    let storage = Arc::new(MemoryPermissionStorage::new());
    if superadmin_email.is_none() {
        bootstrap(
            storage.as_ref(),
            OperatorPrincipal {
                issuer: "fixture".into(),
                subject: "admin".into(),
                kind: PermissionPrincipalKind::User,
                name: "admin".into(),
            },
            "fixture-operator",
            "first superadmin",
        )?;
    }
    let server = Arc::new(MykoServer::builder().build());
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::new(storage, CredentialScopeMode::LocalGrants));
    permissions.attach(context.clone())?;
    permissions.set_superadmin_email(superadmin_email.map(AdminEmail::new).transpose()?);
    let authorizer = Arc::new(ScopedAuthorizer::new(permissions.clone()));
    Ok(Fixture {
        server,
        context,
        permissions,
        authorizer,
    })
}

fn identity(subject: &str, claims: Value) -> AuthenticatedIdentity {
    AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "fixture".into(),
            subject: subject.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(1))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

fn person(subject: &str) -> AuthenticatedIdentity {
    identity(subject, Value::Null)
}

fn verified(subject: &str, email: &str) -> AuthenticatedIdentity {
    identity(subject, json!({ "email": email, "email_verified": true }))
}

fn revision(fixture: &Fixture) -> TestResult<u64> {
    Ok(fixture
        .permissions
        .snapshot()?
        .map_or(0, |snapshot| snapshot.revision))
}

fn run(
    fixture: &Fixture,
    caller: &AuthenticatedIdentity,
    command_id: &str,
    execute: impl FnOnce(CommandContext, u64) -> Result<PermissionChangeResult, CommandError>,
) -> TestResult {
    let session = AuthSession::new(caller.clone(), fixture.authorizer.clone());
    let request = RequestContext::from_client(
        "fixture-tx".into(),
        "fixture-client".into(),
        fixture.context.host_id,
    )
    .with_auth(Some(session));
    let context = CommandContext::new(
        command_id.into(),
        Arc::new(request),
        fixture.context.clone(),
    );
    execute(context, revision(fixture)?).map_err(|error| std::io::Error::other(error.message))?;
    Ok(())
}

fn apply(
    fixture: &Fixture,
    caller: &AuthenticatedIdentity,
    changes: Vec<PermissionChange>,
) -> TestResult {
    run(
        fixture,
        caller,
        "ApplyPermissionChanges",
        |context, revision| {
            ApplyPermissionChanges {
                expected_revision: revision,
                changes,
                reason: "superadmin fixture".into(),
            }
            .execute(context)
        },
    )
}

fn set_rule(
    fixture: &Fixture,
    caller: &AuthenticatedIdentity,
    rule: PermissionRoleRule,
) -> TestResult {
    run(
        fixture,
        caller,
        "SetPermissionRoleRule",
        |context, revision| {
            SetPermissionRoleRule {
                expected_revision: revision,
                rule,
                reason: "superadmin fixture".into(),
            }
            .execute(context)
        },
    )
}

fn remove_rule(fixture: &Fixture, caller: &AuthenticatedIdentity, id: &str) -> TestResult {
    run(
        fixture,
        caller,
        "RemovePermissionRoleRule",
        |context, revision| {
            RemovePermissionRoleRule {
                expected_revision: revision,
                id: PermissionRoleRuleId::from(id),
                reason: "superadmin fixture".into(),
            }
            .execute(context)
        },
    )
}

fn apply_overwrites(
    fixture: &Fixture,
    caller: &AuthenticatedIdentity,
    changes: Vec<PermissionOverwriteChange>,
) -> TestResult {
    run(
        fixture,
        caller,
        "ApplyPermissionOverwriteChanges",
        |context, revision| {
            ApplyPermissionOverwriteChanges {
                expected_revision: revision,
                changes,
                reason: "superadmin fixture".into(),
            }
            .execute(context)
        },
    )
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}

fn user(subject: &str) -> PermissionChange {
    PermissionChange::UpsertPrincipal(PermissionPrincipal {
        id: subject.into(),
        authority_id: authority(),
        issuer: "fixture".into(),
        subject: subject.into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: subject.into(),
    })
}

fn role(id: &str, scopes: &[EntityScope]) -> PermissionChange {
    PermissionChange::UpsertRole(PermissionRole {
        id: id.into(),
        authority_id: authority(),
        name: id.into(),
        enabled: true,
        rules: scopes
            .iter()
            .map(|scope| PermissionRule {
                scope: scope.to_string(),
                effect: PermissionEffect::Allow,
            })
            .collect(),
    })
}

fn binding(role: &str, grantee: PermissionGrantee) -> PermissionRoleBinding {
    PermissionRoleBinding {
        id: format!("{role}/{grantee:?}").into(),
        authority_id: authority(),
        role_id: role.into(),
        grantee,
    }
}

fn assign(role: &str, principal: &str) -> PermissionChange {
    PermissionChange::UpsertRoleBinding(binding(
        role,
        PermissionGrantee::Principal(principal.into()),
    ))
}

fn rule(id: &str, role: &str, email: PermissionEmailMatch) -> PermissionRoleRule {
    PermissionRoleRule {
        id: id.into(),
        authority_id: authority(),
        role_id: role.into(),
        email,
    }
}

const fn scope(entity_type: &'static str, action: EntityAction) -> EntityScope {
    EntityScope {
        entity_type,
        action,
    }
}

const fn project_scope(action: EntityAction) -> EntityScope {
    scope(SaProject::ENTITY_NAME_STATIC, action)
}

/// Every action on the permission authority, which the other permission
/// types inherit: full permission administration short of superadmin.
fn administration() -> Vec<EntityScope> {
    [
        EntityAction::Read,
        EntityAction::Write,
        EntityAction::Delete,
    ]
    .map(|action| scope("PermissionAuthority", action))
    .to_vec()
}

fn project_overwrite(
    id: &str,
    subject: PermissionOverwriteSubject,
    allow: &[EntityScope],
    deny: &[EntityScope],
) -> PermissionOverwriteChange {
    let names = |scopes: &[EntityScope]| scopes.iter().map(ToString::to_string).collect();
    PermissionOverwriteChange::Upsert(PermissionOverwrite {
        id: format!("{id}/{subject:?}").into(),
        authority_id: authority(),
        resource: PermissionResource {
            entity_type: SaProject::ENTITY_NAME_STATIC.into(),
            id: id.into(),
        },
        subject,
        allow: names(allow),
        deny: names(deny),
    })
}

fn everyone() -> PermissionOverwriteSubject {
    PermissionOverwriteSubject::Role(RoleKey::EVERYONE.into())
}

fn under(project: &str) -> Content {
    Content::Under(Arc::from([Arc::from([ResourceRef {
        entity_type: SaProject::ENTITY_NAME_STATIC,
        id: project.into(),
    }])]))
}

/// The operation-level check, as every request reaches it.
fn may(fixture: &Fixture, caller: &AuthenticatedIdentity, wanted: EntityScope) -> bool {
    let request = AuthorizationRequest::Discover {
        kind: OperationKind::Query,
        operation: "fixture",
    };
    PermissionCatalog::registered()
        .authorize_scope(wanted, |candidate| {
            ScopePolicy::decision(fixture.permissions.as_ref(), caller, candidate, request)
        })
        .is_ok()
}

#[test]
fn a_superadmin_reads_and_writes_a_project_everyone_is_denied() -> TestResult {
    let fixture = fixture(None)?;
    let admin = person("admin");
    let (read, write) = (
        project_scope(EntityAction::Read),
        project_scope(EntityAction::Write),
    );
    apply(
        &fixture,
        &admin,
        vec![
            user("bob"),
            role(RoleKey::EVERYONE, &[]),
            role("members", &[read, write]),
            assign("members", "bob"),
        ],
    )?;
    apply_overwrites(
        &fixture,
        &admin,
        vec![project_overwrite("p", everyone(), &[], &[read, write])],
    )?;
    let bob = fixture.permissions.access(&person("bob"));
    assert!(!bob.allows(read, &under("p")) && !bob.allows(write, &under("p")));

    let superadmin = fixture.permissions.access(&admin);
    assert!(superadmin.is_unrestricted());
    assert!(superadmin.allows(read, &under("p")) && superadmin.allows(write, &under("p")));
    assert!(superadmin.reads_every_row(SaProject::ENTITY_NAME_STATIC));
    assert!(may(&fixture, &admin, write));
    Ok(())
}

#[test]
fn administrators_without_superadmin_cannot_grant_or_create_it() -> TestResult {
    let fixture = fixture(None)?;
    let admin = person("admin");
    let manager = person("manager");
    apply(
        &fixture,
        &admin,
        vec![
            user("manager"),
            role("managers", &administration()),
            assign("managers", "manager"),
        ],
    )?;
    // The manager administers ordinary roles.
    apply(&fixture, &manager, vec![role("helpers", &[])])?;
    let admin_binding = fixture
        .permissions
        .snapshot()?
        .ok_or("policy")?
        .document
        .bindings
        .iter()
        .find(|binding| binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
        .ok_or("superadmin binding")?
        .id
        .clone();
    let refused: [(&str, Attempt<'_>); 4] = [
        (
            "bind superadmin",
            Box::new(|| {
                apply(
                    &fixture,
                    &manager,
                    vec![assign(SUPERADMIN_ROLE_ID, "manager")],
                )
            }),
        ),
        (
            "create a superadmin role record",
            Box::new(|| apply(&fixture, &manager, vec![role(SUPERADMIN_ROLE_ID, &[])])),
        ),
        (
            "grant superadmin by email",
            Box::new(|| {
                set_rule(
                    &fixture,
                    &manager,
                    rule(
                        "su",
                        SUPERADMIN_ROLE_ID,
                        PermissionEmailMatch::Domain("example.com".into()),
                    ),
                )
            }),
        ),
        (
            "unbind a superadmin",
            Box::new(|| {
                apply(
                    &fixture,
                    &manager,
                    vec![PermissionChange::DeleteRoleBinding(admin_binding.clone())],
                )
            }),
        ),
    ];
    for (what, attempt) in refused {
        assert!(attempt().is_err(), "a manager could {what}");
    }
    assert!(!may(&fixture, &manager, project_scope(EntityAction::Write)));
    // A superadmin may grant it.
    apply(
        &fixture,
        &admin,
        vec![assign(SUPERADMIN_ROLE_ID, "manager")],
    )?;
    assert!(may(&fixture, &manager, project_scope(EntityAction::Write)));
    Ok(())
}

#[test]
fn the_last_superadmin_cannot_be_unbound_or_disabled() -> TestResult {
    let fixture = fixture(None)?;
    let admin = person("admin");
    let document = fixture
        .permissions
        .snapshot()?
        .ok_or("policy")?
        .document
        .clone();
    let own_binding = document
        .bindings
        .iter()
        .find(|binding| binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
        .ok_or("superadmin binding")?
        .id
        .clone();
    let mut disabled = document.principals.first().ok_or("admin")?.clone();
    disabled.enabled = false;
    for change in [
        PermissionChange::DeleteRoleBinding(own_binding.clone()),
        PermissionChange::UpsertPrincipal(disabled),
    ] {
        let error = apply(&fixture, &admin, vec![change])
            .err()
            .ok_or("locked the policy out")?;
        assert!(
            error
                .to_string()
                .contains("last effective permissions administrator"),
            "{error}"
        );
    }
    apply(
        &fixture,
        &admin,
        vec![user("deputy"), assign(SUPERADMIN_ROLE_ID, "deputy")],
    )?;
    apply(
        &fixture,
        &admin,
        vec![PermissionChange::DeleteRoleBinding(own_binding)],
    )?;
    assert!(!may(&fixture, &admin, project_scope(EntityAction::Read)));
    Ok(())
}

#[test]
fn a_configured_superadmin_email_keeps_the_policy_administered() -> TestResult {
    let fixture = fixture(Some(OWNER_EMAIL))?;
    let owner = verified("owner", OWNER_EMAIL);
    apply(
        &fixture,
        &owner,
        vec![user("deputy"), assign(SUPERADMIN_ROLE_ID, "deputy")],
    )?;
    // No stored superadmin remains, but the configured email still admits one.
    apply(
        &fixture,
        &owner,
        vec![PermissionChange::DeleteRoleBinding(
            binding(
                SUPERADMIN_ROLE_ID,
                PermissionGrantee::Principal("deputy".into()),
            )
            .id,
        )],
    )?;
    Ok(())
}

#[test]
fn a_verified_email_domain_rule_grants_its_role_and_an_unverified_email_does_not() -> TestResult {
    let fixture = fixture(None)?;
    let admin = person("admin");
    let read = project_scope(EntityAction::Read);
    apply(&fixture, &admin, vec![role("vendors", &[read])])?;
    set_rule(
        &fixture,
        &admin,
        rule(
            "vendor-domain",
            "vendors",
            PermissionEmailMatch::Domain("Vendor.COM".into()),
        ),
    )?;
    let vendor = verified("ada", VENDOR_EMAIL);
    let access = fixture.permissions.access(&vendor);
    assert!(access.who().roles.contains(&RoleKey("vendors".into())));
    assert!(access.may_attempt(read));
    assert!(may(&fixture, &vendor, read));

    let unverified = [
        identity(
            "ada",
            json!({ "email": VENDOR_EMAIL, "email_verified": false }),
        ),
        identity("ada", json!({ "email": VENDOR_EMAIL })),
        verified("ada", "ada@vendor.com.evil.io"),
    ];
    for caller in unverified {
        assert!(
            !fixture.permissions.access(&caller).may_attempt(read),
            "{:?}",
            caller.claims
        );
        assert!(!may(&fixture, &caller, read), "{:?}", caller.claims);
    }

    set_rule(
        &fixture,
        &admin,
        rule(
            "partners",
            "vendors",
            PermissionEmailMatch::Pattern("*@*.PARTNER.io".into()),
        ),
    )?;
    assert!(may(&fixture, &verified("eve", "eve@eu.partner.io"), read));
    assert!(!may(&fixture, &verified("eve", "eve@partner.io"), read));
    Ok(())
}

#[test]
fn a_group_binding_or_override_grants_no_operation() -> TestResult {
    let fixture = fixture(None)?;
    let admin = person("admin");
    let write = project_scope(EntityAction::Write);
    let group = PermissionGroup {
        id: "ops".into(),
        authority_id: authority(),
        name: "ops".into(),
        enabled: true,
    };
    apply(
        &fixture,
        &admin,
        vec![
            user("gina"),
            PermissionChange::UpsertGroup(group),
            PermissionChange::UpsertMembership(PermissionMembership {
                id: "gina-ops".into(),
                authority_id: authority(),
                principal_id: "gina".into(),
                group_id: "ops".into(),
            }),
            role("writers", &[write]),
            PermissionChange::UpsertRoleBinding(binding(
                "writers",
                PermissionGrantee::Group("ops".into()),
            )),
            PermissionChange::UpsertOverride(PermissionOverride {
                id: "ops-write".into(),
                authority_id: authority(),
                grantee: PermissionGrantee::Group("ops".into()),
                rule: PermissionRule {
                    scope: write.to_string(),
                    effect: PermissionEffect::Allow,
                },
            }),
        ],
    )?;
    let gina = person("gina");
    assert!(!may(&fixture, &gina, write));
    assert!(!fixture.permissions.access(&gina).may_attempt(write));
    apply(&fixture, &admin, vec![assign("writers", "gina")])?;
    assert!(may(&fixture, &gina, write));
    Ok(())
}

#[test]
fn a_configured_superadmin_email_administers_an_empty_store() -> TestResult {
    let fixture = fixture(Some(OWNER_EMAIL))?;
    let owner = verified("owner", OWNER_EMAIL);
    assert!(fixture.permissions.snapshot()?.is_none());
    assert!(may(&fixture, &owner, project_scope(EntityAction::Write)));
    assert!(fixture.permissions.access(&owner).is_unrestricted());
    let unverified = identity("owner", json!({ "email": OWNER_EMAIL }));
    assert!(!may(
        &fixture,
        &unverified,
        project_scope(EntityAction::Read)
    ));
    assert!(!fixture.permissions.access(&unverified).is_unrestricted());
    assert!(apply(&fixture, &unverified, vec![user("second")]).is_err());

    apply(
        &fixture,
        &owner,
        vec![user("second"), assign(SUPERADMIN_ROLE_ID, "second")],
    )?;
    let second = person("second");
    assert!(may(&fixture, &second, project_scope(EntityAction::Write)));
    apply(&fixture, &second, vec![role("helpers", &[])])?;
    Ok(())
}

/// Bearer token = subject; `vee` carries a verified vendor email.
struct Tokens;
impl Authenticator for Tokens {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            match credentials.bearer.as_deref() {
                Some("vee") => Ok(verified("vee", VENDOR_EMAIL)),
                Some(subject) => Ok(person(subject)),
                None => Err(AuthError::Unauthenticated),
            }
        })
    }
}

async fn serve(
    fixture: &Fixture,
) -> TestResult<(std::net::SocketAddr, tokio::task::JoinHandle<()>)> {
    let provider = Arc::new(
        MykoAuthProvider::new(Arc::new(Tokens), fixture.authorizer.clone()).with_live_permissions(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let runtime = fixture.server.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let context = Arc::new(runtime.ctx());
            let info = runtime.server_info();
            let provider = provider.clone();
            tokio::spawn(async move {
                route_connection_with_auth(
                    stream,
                    peer,
                    context,
                    info,
                    GatewayAccess::Full,
                    provider,
                )
                .await
            });
        }
    });
    Ok((address, task))
}

async fn scene_frame(socket: &mut Socket) -> TestResult<(BTreeSet<String>, BTreeSet<String>)> {
    loop {
        let message = match timeout(Duration::from_secs(3), socket.next())
            .await?
            .ok_or("socket closed")??
        {
            Message::Text(text) => serde_json::from_str::<MykoMessage>(&text)?,
            _ => continue,
        };
        if let MykoMessage::QueryResponse(response) = message
            && &*response.tx == "scenes"
        {
            return Ok((
                response
                    .upserts
                    .iter()
                    .map(|wrapped| wrapped.item.id().to_string())
                    .collect(),
                response.deletes.iter().map(ToString::to_string).collect(),
            ));
        }
    }
}

#[tokio::test]
async fn removing_an_email_rule_revokes_rows_on_an_open_subscription() -> TestResult {
    let fixture = fixture(None)?;
    let admin = person("admin");
    let read = project_scope(EntityAction::Read);
    apply(
        &fixture,
        &admin,
        vec![
            user("vee"),
            role(RoleKey::EVERYONE, &[]),
            role("members", &[read]),
            assign("members", "vee"),
            role("vendors", &[]),
        ],
    )?;
    apply_overwrites(
        &fixture,
        &admin,
        vec![
            project_overwrite("p", everyone(), &[], &[read]),
            project_overwrite(
                "p",
                PermissionOverwriteSubject::Role("vendors".into()),
                &[read],
                &[],
            ),
        ],
    )?;
    set_rule(
        &fixture,
        &admin,
        rule(
            "vendor-domain",
            "vendors",
            PermissionEmailMatch::Domain("vendor.com".into()),
        ),
    )?;
    fixture.context.set(&SaProject {
        id: "p".into(),
        name: "p".into(),
    })?;
    fixture.context.set(&SaScene {
        id: "s1".into(),
        project_id: "p".into(),
        name: "s1".into(),
    })?;
    fixture.context.settle();

    let (address, task) = serve(&fixture).await?;
    let mut request = format!("ws://{address}/myko").into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", "Bearer vee".parse()?);
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
    let subscribe = MykoMessage::Query(WrappedQuery {
        query: json!({ "tx": "scenes" }),
        query_id: "GetAllSaScenes".into(),
        query_item_type: SaScene::ENTITY_NAME_STATIC.into(),
        window: None,
    });
    socket
        .send(Message::Text(serde_json::to_string(&subscribe)?.into()))
        .await?;
    let (upserts, _) = scene_frame(&mut socket).await?;
    assert_eq!(upserts, BTreeSet::from(["s1".to_owned()]));

    remove_rule(&fixture, &admin, "vendor-domain")?;
    let (upserts, deletes) = scene_frame(&mut socket).await?;
    assert!(upserts.is_empty(), "{upserts:?}");
    assert_eq!(deletes, BTreeSet::from(["s1".to_owned()]));
    task.abort();
    Ok(())
}
