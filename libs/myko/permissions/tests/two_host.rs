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
    pub struct ThProject {
        pub name: String,
    }
}
pub mod scene {
    use super::project::{ThProject, ThProjectId};
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item]
    #[myko_external(SET, DEL)]
    pub struct ThScene {
        #[belongs_to(ThProject)]
        pub project_id: ThProjectId,
        pub name: String,
    }
}
use project::ThProject;
use scene::ThScene;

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
        query_id: "GetAllThScenes".into(),
        query_item_type: ThScene::ENTITY_NAME_STATIC.into(),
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
fn scene(id: &str, project: &str, name: &str) -> ThScene {
    ThScene {
        id: id.into(),
        project_id: project.into(),
        name: name.into(),
    }
}
/// Client SET over the socket; returns whether it landed on the writing host within `wait`.
async fn client_set(h: &Host, token: &str, item: ThScene, wait: Duration) -> R<bool> {
    let mut s = h.connect(token).await?;
    let ev = MykoMessage::Event(MEvent::from_item(&item, MEventType::SET, "client"));
    s.send(Message::Text(serde_json::to_string(&ev)?.into()))
        .await?;
    let start = Instant::now();
    while start.elapsed() < wait {
        if h.stored("ThScene", &item.id)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_2HOST_URL"]
async fn two_hosts_share_row_access() -> R {
    let table = format!("th_{}", uuid::Uuid::new_v4().simple());
    let a = host("A", &table).await?;
    let b = host("B", &table).await?;
    println!(
        "table={table} A.host={} B.host={}",
        a.context.host_id, b.context.host_id
    );
    println!("initial: A={} B={}", a.snapshot_ok(), b.snapshot_ok());

    // (d) bootstrap: an empty store, both hosts configured with the same superadmin email.
    // Root administers through the email; the first edit initializes the authority.
    a.changes(vec![PermissionChange::UpsertRole(PermissionRole {
        id: "editors".into(),
        authority_id: authority(),
        name: "editors".into(),
        enabled: true,
        rules: vec![],
    })])?;
    let t = poll_until(Duration::from_secs(10), || b.doc_rev() >= 1).await;
    println!(
        "A bootstrap edit -> B sees doc rev>=1 after {t:?}; A={} B={}",
        a.snapshot_ok(),
        b.snapshot_ok()
    );

    // (a) same identity signs in on A then B.
    let _ = read_once(&a, "u").await?;
    let t = poll_until(Duration::from_secs(10), || b.principal_id("u").is_some()).await;
    println!("u discovered on A; B sees principal after {t:?}");
    let _ = read_once(&b, "u").await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    println!(
        "(a) principals for u: A={:?} B={:?}",
        a.principals("u"),
        b.principals("u")
    );

    let u = a.principal_id("u").ok_or("no u")?;
    a.context.set(&ThProject {
        id: "r".into(),
        name: "r".into(),
    })?;
    a.context.set(&scene("s1", "r", "s1"))?;
    a.context.set(&ThProject {
        id: "other".into(),
        name: "other".into(),
    })?;
    a.context.set(&scene("x1", "other", "x1"))?;
    a.context.settle();
    let t = poll_until(Duration::from_secs(10), || {
        b.stored("ThScene", "s1").is_some() && b.stored("ThScene", "x1").is_some()
    })
    .await;
    println!("rows reach B after {t:?}");

    let mut n = 0;
    probe("before grant", &b, &mut n).await?;

    // Grant direction.
    let rev_b0 = b.policy_rev();
    let t0 = Instant::now();
    a.grants(vec![PermissionGrantChange::Upsert(grant(
        "g-u-r",
        "ThProject",
        "r",
        &u,
        &[EntityAction::Read, EntityAction::Write],
    ))])?;
    let ev = poll_until(Duration::from_secs(10), || {
        b.context
            .registry
            .get_or_create("PermissionGrant")
            .get_value(&Arc::from("g-u-r"))
            .is_some()
    })
    .await;
    let rv = poll_until(Duration::from_secs(10), || b.policy_rev() != rev_b0).await;
    println!(
        "GRANT on A: (1) grant event in B store after {ev:?}; (2) B policy_rev change after {rv:?} (total {:?})",
        t0.elapsed()
    );
    probe("after grant (converged)", &b, &mut n).await?;
    println!(
        "control root write on B: update={} create={}; u write on A: {}",
        client_set(
            &b,
            "root",
            scene("s1", "r", "root-edit"),
            Duration::from_millis(800)
        )
        .await?,
        client_set(
            &b,
            "root",
            scene("rootnew", "r", "n"),
            Duration::from_millis(800)
        )
        .await?,
        client_set(
            &a,
            "u",
            scene("s1", "r", "u-on-a"),
            Duration::from_millis(800)
        )
        .await?
    );
    println!(
        "stored s1 on B: {:?} ; on A: {:?}",
        b.stored("ThScene", "s1"),
        a.stored("ThScene", "s1")
    );

    // Open subscription on B.
    let mut sub = b.connect("u").await?;
    subscribe(&mut sub, "live").await?;
    println!(
        "B subscription initial frame: {:?}",
        frame(&mut sub, "live", Duration::from_secs(3)).await?
    );

    // Revoke on A.
    let rev_b1 = b.policy_rev();
    let t0 = Instant::now();
    a.grants(vec![PermissionGrantChange::Delete(
        PermissionGrantId::from("g-u-r"),
    )])?;
    let revoke_returned = t0.elapsed();
    // Immediately, before polling: one-shot read only (writes take time).
    let early = read_once(&b, "u").await?;
    println!(
        "REVOKE on A returned after {revoke_returned:?}; immediate B read ({:?} after revoke) = {early:?}",
        t0.elapsed()
    );
    let ev = poll_until(Duration::from_secs(10), || {
        b.context
            .registry
            .get_or_create("PermissionGrant")
            .get_value(&Arc::from("g-u-r"))
            .is_none()
    })
    .await
    .map(|_| t0.elapsed());
    let rv = poll_until(Duration::from_secs(10), || b.policy_rev() != rev_b1)
        .await
        .map(|_| t0.elapsed());
    let sf = frame(&mut sub, "live", Duration::from_secs(10)).await?;
    println!(
        "REVOKE: (1) grant delete in B store at {ev:?}; (2) B policy_rev changed at {rv:?}; (3) B subscription frame at {:?}: {sf:?}",
        t0.elapsed()
    );
    probe("after revoke (converged)", &b, &mut n).await?;

    // Re-grant through a role on A (role/binding change path), then remove the binding.
    a.changes(vec![
        PermissionChange::UpsertRole(PermissionRole {
            id: "editors".into(),
            authority_id: authority(),
            name: "editors".into(),
            enabled: true,
            rules: [EntityAction::Read, EntityAction::Write]
                .iter()
                .map(|a| PermissionRule {
                    scope: EntityScope {
                        entity_type: "ThProject",
                        action: *a,
                    }
                    .to_string(),
                    effect: PermissionEffect::Allow,
                })
                .collect(),
        }),
        PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
            id: "editors-u".into(),
            authority_id: authority(),
            role_id: "editors".into(),
            grantee: PermissionGrantee::Principal(u.clone().into()),
        }),
    ])?;
    let sf = frame(&mut sub, "live", Duration::from_secs(10)).await?;
    println!("(b) role binding on A -> B subscription frame: {sf:?}");
    probe("after role binding", &b, &mut n).await?;
    let t0 = Instant::now();
    a.changes(vec![PermissionChange::DeleteRoleBinding(
        PermissionRoleBindingId::from("editors-u"),
    )])?;
    loop {
        let sf = frame(&mut sub, "live", Duration::from_secs(10)).await?;
        println!(
            "(b) unbind on A -> B subscription frame at {:?}: {sf:?}",
            t0.elapsed()
        );
        if sf.as_ref().map_or(true, |f| !f.1.is_empty()) {
            break;
        }
    }
    probe("after unbind", &b, &mut n).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    probe("after unbind +3s", &b, &mut n).await?;
    probe("after unbind +3s (host A)", &a, &mut n).await?;
    let s = b.permissions.snapshot()?.ok_or("x")?;
    println!(
        "B doc after unbind: bindings={:?} grants={:?}",
        s.document
            .bindings
            .iter()
            .map(|b| b.id.to_string())
            .collect::<Vec<_>>(),
        s.document
            .grants
            .iter()
            .map(|g| g.id.to_string())
            .collect::<Vec<_>>()
    );

    // Restart B.
    b.task.abort();
    let b2 = host("B'", &table).await?;
    probe("after restart of B", &b2, &mut n).await?;

    // Concurrent admin edits from both hosts at the same revision.
    let ra = a.doc_rev();
    let (x, y) = (
        a.grants(vec![PermissionGrantChange::Upsert(grant(
            "cA",
            "ThProject",
            "other",
            &u,
            &[EntityAction::Read],
        ))]),
        b2.grants(vec![PermissionGrantChange::Upsert(grant(
            "cB",
            "ThProject",
            "r",
            &u,
            &[EntityAction::Read],
        ))]),
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let has = |h: &Host| {
        let s = h.permissions.snapshot().ok().flatten();
        s.map(|s| {
            s.document
                .grants
                .iter()
                .map(|g| g.id.to_string())
                .collect::<Vec<_>>()
        })
    };
    println!(
        "(d) grants after concurrent: A={:?} B={:?}",
        has(&a),
        has(&b2)
    );
    println!(
        "(d) concurrent edits from rev {ra}: A={:?} B={:?}; A={} B={}",
        x.map(|r| r.revision),
        y.map(|r| r.revision),
        a.snapshot_ok(),
        b2.snapshot_ok()
    );
    // (a) race: a fresh identity signs in on A and B at the same moment.
    let (_, _) = tokio::join!(read_once(&a, "w"), read_once(&b2, "w"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    println!(
        "(a-race) principals for w: A={:?} B={:?}; A={} B={}",
        a.principals("w"),
        b2.principals("w"),
        a.snapshot_ok(),
        b2.snapshot_ok()
    );
    let fix = a.changes(vec![PermissionChange::UpsertRole(PermissionRole {
        id: "after".into(),
        authority_id: authority(),
        name: "after".into(),
        enabled: true,
        rules: vec![],
    })]);
    println!(
        "(a-race) admin edit after race: {:?}",
        fix.map(|r| r.revision)
    );
    let b3 = host("B''", &table).await?;
    println!("(a-race) fresh host after race: {}", b3.snapshot_ok());
    a.task.abort();
    b2.task.abort();
    Ok(())
}
