//! LOCAL VALIDATION ONLY (uncommitted): two hosts sharing one Postgres event log.
//! Run with MYKO_2HOST_URL=postgres://... cargo test -p myko-permissions --test two_host -- --ignored --nocapture
#![allow(deprecated, clippy::all, clippy::pedantic, clippy::nursery)]

use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use myko::{
    command::{CommandContext, CommandHandler},
    common::to_value::ToValue,
    event::{MEvent, MEventType},
    item::Eventable,
    request::RequestContext,
    server::MykoServerContext,
    wire::{MykoMessage, query::WrappedQuery},
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, Authenticator, Authorizer, Credentials,
    EntityAction, EntityScope, MykoAuthProvider, Principal, PrincipalKind, ScopedAuthorizer,
};
use myko_permissions::*;
use myko_server::{
    GatewayAccess, MykoServer, postgres::PostgresConfig, router::route_connection_with_auth,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

type R<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item(securable)]
    pub struct AaProject {
        pub name: String,
    }
}
pub mod scene {
    use super::project::{AaProject, AaProjectId};
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item]
    #[myko_external(SET, DEL)]
    pub struct AaScene {
        #[belongs_to(AaProject)]
        pub project_id: AaProjectId,
        pub name: String,
    }
}
use project::AaProject;
use scene::AaScene;

const ROOT_EMAIL: &str = "root@example.test";

fn ident(subject: &str) -> AuthenticatedIdentity {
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
        claims: json!({ "email": format!("{subject}@example.test"), "email_verified": true }),
        expires_at: SystemTime::now() + Duration::from_secs(600),
    }
}

struct Tokens;
impl Authenticator for Tokens {
    fn authenticate(
        &self,
        c: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            c.bearer
                .as_deref()
                .map(ident)
                .ok_or(AuthError::Unauthenticated)
        })
    }
}

struct Host {
    name: &'static str,
    server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    permissions: Permissions,
    authorizer: Arc<ScopedAuthorizer>,
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

fn pg(table: &str) -> R<PostgresConfig> {
    Ok(PostgresConfig {
        url: std::env::var("MYKO_2HOST_URL")?,
        table: table.into(),
        channel: table.into(),
    })
}

async fn host(name: &'static str, table: &str) -> R<Host> {
    let server = Arc::new(MykoServer::builder().with_postgres(pg(table)?).build());
    let s2 = server.clone();
    tokio::task::spawn_blocking(move || s2.init_postgres_and_wait(Duration::from_secs(30)))
        .await??;
    let context = Arc::new(server.ctx());
    let permissions = Permissions::from_entities(CredentialScopeMode::LocalGrants);
    permissions.attach(context.clone())?;
    permissions.set_superadmin_email(Some(AdminEmail::new(ROOT_EMAIL)?));
    let authorizer = Arc::new(ScopedAuthorizer::new(Arc::new(permissions.clone())));
    let authn = Arc::new(
        PermissionAuthenticator::new(Arc::new(Tokens), permissions.clone()).with_user_discovery(),
    );
    let provider =
        Arc::new(MykoAuthProvider::new(authn, authorizer.clone()).with_live_permissions());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let rt = server.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let ctx = Arc::new(rt.ctx());
            let info = rt.server_info();
            let p = provider.clone();
            tokio::spawn(async move {
                route_connection_with_auth(stream, peer, ctx, info, GatewayAccess::Full, p).await
            });
        }
    });
    Ok(Host {
        name,
        server,
        context,
        permissions,
        authorizer,
        addr,
        task,
    })
}

impl Host {
    fn doc_rev(&self) -> u64 {
        self.permissions
            .snapshot()
            .ok()
            .flatten()
            .map_or(0, |s| s.revision)
    }
    fn policy_rev(&self) -> u64 {
        Authorizer::revision(self.authorizer.as_ref())
    }
    fn snapshot_ok(&self) -> String {
        match self.permissions.snapshot() {
            Ok(Some(s)) => format!("ok rev={}", s.revision),
            Ok(None) => "none".into(),
            Err(e) => format!("ERR {e}"),
        }
    }
    fn stored(&self, ty: &str, id: &str) -> Option<Value> {
        self.server
            .registry()
            .get_or_create(ty)
            .get_value(&Arc::from(id))
            .map(|i| i.to_value())
    }
    fn principal_id(&self, subject: &str) -> Option<String> {
        let s = self.permissions.snapshot().ok()??;
        s.document
            .principals
            .iter()
            .find(|p| p.subject == subject)
            .map(|p| p.id.to_string())
    }
    fn principals(&self, subject: &str) -> Vec<String> {
        self.permissions
            .snapshot()
            .ok()
            .flatten()
            .map_or(vec![], |s| {
                s.document
                    .principals
                    .iter()
                    .filter(|p| p.subject == subject)
                    .map(|p| p.id.to_string())
                    .collect()
            })
    }
    fn admin(
        &self,
        cmd: &str,
        f: impl FnOnce(
            CommandContext,
            u64,
        ) -> Result<PermissionChangeResult, myko::command::CommandError>,
    ) -> R<PermissionChangeResult> {
        let session = AuthSession::new(ident("root"), self.authorizer.clone());
        let req = RequestContext::from_client("tx".into(), "c".into(), self.context.host_id)
            .with_auth(Some(session));
        let ctx = CommandContext::new(cmd.into(), Arc::new(req), self.context.clone());
        f(ctx, self.doc_rev()).map_err(|e| format!("{cmd}: {}", e.message).into())
    }
    fn grants(&self, changes: Vec<PermissionGrantChange>) -> R<PermissionChangeResult> {
        self.admin("ApplyPermissionGrantChanges", |c, rev| {
            ApplyPermissionGrantChanges {
                expected_revision: rev,
                changes,
                reason: "2host".into(),
            }
            .execute(c)
        })
    }
    fn changes(&self, changes: Vec<PermissionChange>) -> R<PermissionChangeResult> {
        self.admin("ApplyPermissionChanges", |c, rev| {
            ApplyPermissionChanges {
                expected_revision: rev,
                changes,
                reason: "2host".into(),
            }
            .execute(c)
        })
    }
    async fn connect(&self, token: &str) -> R<Socket> {
        let mut req = format!("ws://{}/myko", self.addr).into_client_request()?;
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        Ok(tokio_tungstenite::connect_async(req).await?.0)
    }
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}
fn grant(
    id: &str,
    ty: &str,
    row: &str,
    principal: &str,
    allow: &[EntityAction],
) -> PermissionGrant {
    PermissionGrant {
        id: id.into(),
        authority_id: authority(),
        resource: PermissionResource {
            entity_type: ty.into(),
            id: row.into(),
        },
        subject: PermissionGrantSubject::Principal(principal.into()),
        allow: allow
            .iter()
            .map(|a| {
                EntityScope {
                    entity_type: leak(ty),
                    action: *a,
                }
                .to_string()
            })
            .collect(),
    }
}
fn leak(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

async fn subscribe(s: &mut Socket, tx: &str) -> R {
    let q = MykoMessage::Query(WrappedQuery {
        query: json!({ "tx": tx }),
        query_id: "GetAllAaScenes".into(),
        query_item_type: AaScene::ENTITY_NAME_STATIC.into(),
        window: None,
    });
    s.send(Message::Text(serde_json::to_string(&q)?.into()))
        .await?;
    Ok(())
}
async fn frame(
    s: &mut Socket,
    tx: &str,
    wait: Duration,
) -> R<Option<(BTreeSet<String>, BTreeSet<String>)>> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(next) = timeout(left, s.next()).await else {
            return Ok(None);
        };
        if let Message::Text(t) = next.ok_or("closed")?? {
            if let Ok(MykoMessage::QueryResponse(r)) = serde_json::from_str::<MykoMessage>(&t) {
                if &*r.tx == tx {
                    return Ok(Some((
                        r.upserts.iter().map(|w| w.item.id().to_string()).collect(),
                        r.deletes.iter().map(ToString::to_string).collect(),
                    )));
                }
            }
        }
    }
}
/// One-shot read on a fresh socket: the first frame of a new subscription.
async fn read_once(h: &Host, token: &str) -> R<BTreeSet<String>> {
    let mut s = h.connect(token).await?;
    subscribe(&mut s, "once").await?;
    let r = frame(&mut s, "once", Duration::from_secs(3))
        .await?
        .map(|f| f.0)
        .unwrap_or_default();
    let _ = s.close(None).await;
    Ok(r)
}
fn scene(id: &str, project: &str, name: &str) -> AaScene {
    AaScene {
        id: id.into(),
        project_id: project.into(),
        name: name.into(),
    }
}
/// Client SET over the socket; returns whether it landed on the writing host within `wait`.
async fn client_set(h: &Host, token: &str, item: AaScene, wait: Duration) -> R<bool> {
    let mut s = h.connect(token).await?;
    let ev = MykoMessage::Event(MEvent::from_item(&item, MEventType::SET, "client"));
    s.send(Message::Text(serde_json::to_string(&ev)?.into()))
        .await?;
    let start = Instant::now();
    while start.elapsed() < wait {
        if h.stored("AaScene", &item.id)
            .and_then(|v| v.get("name").cloned())
            == Some(json!(item.name))
        {
            return Ok(true);
        }
        if let Ok(Some(f)) = timeout(Duration::from_millis(10), s.next()).await {
            let t = format!("{f:?}");
            if !t.contains("queryResponse") {
                println!("    [{token} frame] {}", &t[..t.len().min(400)]);
            }
        }
    }
    Ok(false)
}

async fn probe(label: &str, b: &Host, n: &mut u32) -> R {
    *n += 1;
    let reads = read_once(b, "u").await?;
    let wrote = client_set(
        b,
        "u",
        scene("s1", "r", &format!("edit-{n}")),
        Duration::from_millis(800),
    )
    .await?;
    let created = client_set(
        b,
        "u",
        scene(&format!("new-{n}"), "r", "new"),
        Duration::from_millis(800),
    )
    .await?;
    println!(
        "[{}] {label:<38} read={reads:?} update_s1={wrote} create_under_r={created} doc_rev={} policy_rev={} snapshot={}",
        b.name,
        b.doc_rev(),
        b.policy_rev(),
        b.snapshot_ok()
    );
    Ok(())
}

async fn poll_until(limit: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
    let t = Instant::now();
    while t.elapsed() < limit {
        if f() {
            return Some(t.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    None
}

pub mod app {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item(securable)]
    pub struct AppAa {
        pub name: String,
    }
}

fn doc(h: &Host) -> String {
    match h.permissions.snapshot() {
        Ok(Some(s)) => format!(
            "rev={} grants={:?} roles={:?}",
            s.revision,
            s.document
                .grants
                .iter()
                .map(|g| (
                    g.id.to_string(),
                    g.resource.entity_type.to_string(),
                    g.allow.clone()
                ))
                .collect::<Vec<_>>(),
            s.document
                .roles
                .iter()
                .map(|r| (
                    r.id.to_string(),
                    r.rules.iter().map(|x| x.scope.clone()).collect::<Vec<_>>()
                ))
                .collect::<Vec<_>>()
        ),
        other => format!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_2HOST_URL and MYKO_2HOST_TABLE"]
async fn step() -> R {
    let table = std::env::var("MYKO_2HOST_TABLE")?;
    let h = host("Aa", &table).await?;
    println!("[Aa] loaded: {}", doc(&h));
    if h.doc_rev() == 0 {
        h.changes(vec![PermissionChange::UpsertRole(PermissionRole {
            id: "init".into(),
            authority_id: authority(),
            name: "init".into(),
            enabled: true,
            rules: vec![],
        })])?;
    }
    let _ = read_once(&h, "u").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let u = h.principal_id("u").ok_or("no u")?;
    h.context.set(&app::AppAa {
        id: "aa1".into(),
        name: "x".into(),
    })?;
    h.context.settle();
    // Grant on my own app type, plus a role rule naming my app type, plus an edit to a shared role.
    let g = h.grants(vec![PermissionGrantChange::Upsert(grant(
        "g-Aa",
        "AppAa",
        "aa1",
        &u,
        &[EntityAction::Read, EntityAction::Write],
    ))]);
    println!("[Aa] grant on own type: {:?}", g.map(|r| r.revision));
    let r = h.changes(vec![PermissionChange::UpsertRole(PermissionRole {
        id: "role-Aa".into(),
        authority_id: authority(),
        name: "role-Aa".into(),
        enabled: true,
        rules: vec![PermissionRule {
            scope: EntityScope {
                entity_type: "AppAa",
                action: EntityAction::Read,
            }
            .to_string(),
            effect: PermissionEffect::Allow,
        }],
    })]);
    println!("[Aa] role on own type: {:?}", r.map(|r| r.revision));
    // Rewrite a role that the other host created (if any), keeping its rules (an edit of name only).
    if let Some(mut other) = h.permissions.snapshot()?.and_then(|s| {
        s.document
            .roles
            .iter()
            .find(|r| r.id.as_ref() == "role-Bb")
            .cloned()
    }) {
        other.name = "renamed-by-Aa".into();
        let e = h.changes(vec![PermissionChange::UpsertRole(other)]);
        println!(
            "[Aa] edit other host's role (keep rules): {:?}",
            e.map(|r| r.revision)
        );
        let bad = h.changes(vec![PermissionChange::UpsertRole(PermissionRole {
            id: "role-new-Bb".into(),
            authority_id: authority(),
            name: "n".into(),
            enabled: true,
            rules: vec![PermissionRule {
                scope: "AppBb:read".into(),
                effect: PermissionEffect::Allow,
            }],
        })]);
        println!(
            "[Aa] create rule for other host's type: {:?}",
            bad.map(|r| r.revision)
        );
        let gg = h.grants(vec![PermissionGrantChange::Upsert(grant(
            "g-Aa-on-Bb",
            "AppBb",
            "bb-other-row",
            &u,
            &[EntityAction::Read],
        ))]);
        let z = h.changes(vec![PermissionChange::UpsertRole(PermissionRole {
            id: "zz".into(),
            authority_id: authority(),
            name: "zz".into(),
            enabled: true,
            rules: vec![PermissionRule {
                scope: "AppNeverRegistered:read".into(),
                effect: PermissionEffect::Allow,
            }],
        })]);
        println!(
            "[Aa] role with scope no host knows: {:?}",
            z.map(|r| r.revision)
        );
        println!(
            "[Aa] create grant on other host's type: {:?}",
            gg.map(|r| r.revision)
        );
    }
    println!(
        "[Aa] u reads own app rows: {:?}",
        h.stored("AppAa", "aa1").is_some()
    );
    println!("[Aa] final: {}", doc(&h));
    tokio::time::sleep(Duration::from_secs(3)).await;
    h.task.abort();
    Ok(())
}
