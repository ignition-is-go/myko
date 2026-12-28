//! Two projects, a source both list, and callers whose access differs only
//! by per-project grants. Shared by the row read and write tests.
#![allow(
    dead_code,
    unused_imports,
    reason = "each test binary uses part of the fixture"
)]

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use myko::wire::MykoMessage;
use myko_auth::{
    Access, AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer,
    Capability, Credentials, EntityAction, EntityScope, MykoAuthProvider, Principal, PrincipalKind,
    ResourceRef, RoleKey, SubjectRef, Who,
};
use myko_server::{GatewayAccess, MykoServer, router::route_connection_with_auth};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

pub type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub mod history;

pub mod project {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct RlProject {
        pub name: String,
    }
}
pub mod scene {
    use super::project::{RlProject, RlProjectId};
    use myko::prelude::*;
    #[myko_item]
    #[myko_external(SET, DEL)]
    pub struct RlScene {
        #[belongs_to(RlProject)]
        pub project_id: RlProjectId,
        #[myko_setter]
        #[searchable]
        pub name: String,
    }
}
pub mod take {
    use super::project::{RlProject, RlProjectId};
    use myko::prelude::*;
    /// Client events of this type wait in the ingest buffer.
    #[myko_item(ingest_buffer_ms = 20)]
    #[myko_external(SET, DEL)]
    pub struct RlTake {
        #[belongs_to(RlProject)]
        pub project_id: RlProjectId,
    }
}
pub mod source {
    use myko::prelude::*;
    #[myko_item]
    #[securable_via(super::join::RlProjectSource, source_id -> project_id)]
    pub struct RlSource {
        #[myko_setter]
        pub url: String,
    }
}
pub mod join {
    use super::{
        project::{RlProject, RlProjectId},
        source::{RlSource, RlSourceId},
    };
    use myko::prelude::*;
    #[myko_item]
    pub struct RlProjectSource {
        #[belongs_to(RlProject)]
        pub project_id: RlProjectId,
        #[belongs_to(RlSource)]
        pub source_id: RlSourceId,
    }
}
pub mod link {
    use super::{
        project::{RlProject, RlProjectId},
        scene::{RlScene, RlSceneId},
    };
    use myko::prelude::*;
    /// A directed scene-to-scene edge whose row is itself protected.
    #[myko_item]
    pub struct RlSceneLink {
        #[belongs_to(RlProject)]
        pub project_id: RlProjectId,
        pub from_id: RlSceneId,
        pub to_id: RlSceneId,
    }
    #[myko_edge]
    impl GraphEdge for RlSceneLink {
        type Ends = Directed<ConcreteEndpoint<RlScene>, ConcreteEndpoint<RlScene>>;
        fn ends(&self) -> (RlSceneId, RlSceneId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use join::RlProjectSource;
pub use link::RlSceneLink;
pub use project::RlProject;
pub use scene::RlScene;
pub use source::RlSource;
pub use take::RlTake;

/// Bearer token = principal.
pub struct Tokens;
impl Authenticator for Tokens {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, std::result::Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move { identity(&credentials.bearer.ok_or(AuthError::Unauthenticated)?) })
    }
}

pub fn identity(subject: &str) -> Result<AuthenticatedIdentity, AuthError> {
    Ok(AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "fixture".into(),
            kind: PrincipalKind::User,
            subject: subject.into(),
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(5))
            .ok_or(AuthError::Unavailable)?,
    })
}

const TYPES: [&str; 6] = [
    "RlProject",
    "RlScene",
    "RlSource",
    "RlProjectSource",
    "RlTake",
    "RlSceneLink",
];

/// What each caller holds, by per-user grant on a project. Everyone is
/// an editor with no root grants, so every row decision comes from these.
///
/// - alice, carol: edit `a` (identical access)
/// - bob: edits `b`
/// - dana: edits `a`, reads `b`
/// - erin: edits `a` and `b`
/// - admin: edits everything at Root, no grants
fn grants(subject: &str) -> &'static [(&'static str, &'static [EntityAction])] {
    const EDIT: &[EntityAction] = &[
        EntityAction::Read,
        EntityAction::Write,
        EntityAction::Delete,
    ];
    const READ: &[EntityAction] = &[EntityAction::Read];
    match subject {
        "bob" => &[("b", EDIT)],
        "dana" => &[("a", EDIT), ("b", READ)],
        "erin" => &[("a", EDIT), ("b", EDIT)],
        "admin" => &[],
        _ => &[("a", EDIT)],
    }
}

/// Same operation grants for every caller; rows differ only by grant.
pub struct Policy;
impl Authorizer for Policy {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    // Lets plain-text event frames take the fast ingest path.
    fn inspects_proposed_events(&self) -> bool {
        false
    }
    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        let subject = &identity?.principal.subject;
        Some(access(subject, grants(subject).iter().copied()))
    }
}

/// [`Policy`] whose per-user grants an admin removes and restores while
/// sessions stay open. Each edit moves the policy revision.
#[derive(Default)]
pub struct LivePolicy {
    removed: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    unlimited: std::sync::Mutex<std::collections::HashSet<String>>,
    revision: std::sync::atomic::AtomicU64,
}
impl LivePolicy {
    pub fn remove(&self, subject: &str, project: &str) {
        self.edit(|removed| removed.insert((subject.into(), project.into())));
    }
    pub fn restore(&self, subject: &str, project: &str) {
        self.edit(|removed| removed.remove(&(subject.into(), project.into())));
    }
    /// With `on`, no rows are kept from the subject.
    pub fn unlimited(&self, subject: &str, on: bool) {
        let mut unlimited = self.unlimited.lock().expect("policy lock");
        if on {
            unlimited.insert(subject.into());
        } else {
            unlimited.remove(subject);
        }
        drop(unlimited);
        self.moved();
    }
    fn edit(&self, change: impl FnOnce(&mut std::collections::HashSet<(String, String)>) -> bool) {
        change(&mut self.removed.lock().expect("policy lock"));
        self.moved();
    }
    fn moved(&self) {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}
impl Authorizer for LivePolicy {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn inspects_proposed_events(&self) -> bool {
        false
    }
    fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Acquire)
    }
    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        let subject = &identity?.principal.subject;
        if self.unlimited.lock().ok()?.contains(subject) {
            return None;
        }
        let removed = self.removed.lock().ok()?;
        Some(access(
            subject,
            grants(subject)
                .iter()
                .copied()
                .filter(|(project, _)| !removed.contains(&(subject.clone(), (*project).into()))),
        ))
    }
}

/// `admin` may do everything everywhere; everyone else nothing at Root.
fn root(subject: &str) -> Capability {
    if subject != "admin" {
        return Capability::default();
    }
    let actions = [
        EntityAction::Read,
        EntityAction::Write,
        EntityAction::Delete,
    ];
    let allow: Vec<EntityScope> = TYPES
        .iter()
        .flat_map(|entity_type| {
            actions.iter().map(|action| EntityScope {
                entity_type,
                action: *action,
            })
        })
        .collect();
    Capability::new(allow)
}

fn access<'a>(
    subject: &str,
    grants: impl Iterator<Item = (&'a str, &'a [EntityAction])>,
) -> Arc<Access> {
    let editor = RoleKey("editor".into());
    let mut nodes = Vec::new();
    for (project, actions) in grants {
        let allow: Vec<EntityScope> = TYPES
            .iter()
            .flat_map(|entity_type| {
                actions.iter().map(|action| EntityScope {
                    entity_type,
                    action: *action,
                })
            })
            .collect();
        nodes.push((
            ResourceRef {
                entity_type: "RlProject",
                id: project.into(),
            },
            SubjectRef::Principal(subject.to_owned().into()),
            Capability::new(allow),
        ));
    }
    Access::compile(
        Who {
            principal: subject.to_owned().into(),
            roles: Arc::from([editor.clone()]),
        },
        [(SubjectRef::Role(editor), root(subject))],
        nodes,
    )
}

pub struct Fixture {
    pub server: Arc<MykoServer>,
    pub addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    pub fn stored(&self, entity_type: &str, id: &str) -> Option<Value> {
        use myko::common::to_value::ToValue;
        self.server
            .registry
            .get_or_create(entity_type)
            .get_value(&Arc::from(id))
            .map(|item| item.to_value())
    }
}

/// Project `a` holds scenes a1..a3, `b` holds b1. Source `shared` is listed
/// by both projects, `b-only` by `b`. Scene links, named `from-to` and
/// stored in project `a` unless suffixed: a1-a2, a1-b1, b1-a3, and a3-a2-b
/// stored in `b`.
pub async fn fixture() -> TestResult<Fixture> {
    fixture_with(MykoAuthProvider::new(Arc::new(Tokens), Arc::new(Policy))).await
}

/// The fixture with live permissions under a [`LivePolicy`] the test edits.
pub async fn live_fixture() -> TestResult<(Fixture, Arc<LivePolicy>)> {
    let policy = Arc::new(LivePolicy::default());
    let provider = MykoAuthProvider::new(Arc::new(Tokens), policy.clone()).with_live_permissions();
    Ok((fixture_with(provider).await?, policy))
}

/// The fixture behind `provider`, which authenticates with [`Tokens`].
pub async fn fixture_with(provider: MykoAuthProvider) -> TestResult<Fixture> {
    fixture_on(provider, MykoServer::builder().build()).await
}

/// The fixture of `server`, which has no rows yet.
pub async fn fixture_on(provider: MykoAuthProvider, server: MykoServer) -> TestResult<Fixture> {
    let server = Arc::new(server);
    let ctx = server.ctx();
    for p in ["a", "b"] {
        ctx.set(&RlProject {
            id: p.into(),
            name: p.into(),
        })?;
    }
    for (id, project) in [("a1", "a"), ("a2", "a"), ("a3", "a"), ("b1", "b")] {
        ctx.set(&RlScene {
            id: id.into(),
            project_id: project.into(),
            name: id.into(),
        })?;
    }
    for id in ["shared", "b-only"] {
        ctx.set(&RlSource {
            id: id.into(),
            url: id.into(),
        })?;
    }
    for (project, source) in [("a", "shared"), ("b", "shared"), ("b", "b-only")] {
        ctx.set(&RlProjectSource {
            id: format!("{project}-{source}").into(),
            project_id: project.into(),
            source_id: source.into(),
        })?;
    }
    for (from, to, project) in [
        ("a1", "a2", "a"),
        ("a1", "b1", "a"),
        ("b1", "a3", "a"),
        ("a3", "a2", "b"),
    ] {
        let suffix = if project == "a" { "" } else { "-b" };
        ctx.set(&RlSceneLink {
            id: format!("{from}-{to}{suffix}").into(),
            project_id: project.into(),
            from_id: from.into(),
            to_id: to.into(),
        })?;
    }
    ctx.settle();

    let provider = Arc::new(provider);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let runtime = server.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            // As the server does it.
            let _ = stream.set_nodelay(true);
            let ctx = Arc::new(runtime.ctx());
            let info = runtime.server_info();
            let provider = provider.clone();
            tokio::spawn(async move {
                route_connection_with_auth(stream, peer, ctx, info, GatewayAccess::Full, provider)
                    .await
            });
        }
    });
    Ok(Fixture { server, addr, task })
}

pub async fn connect(f: &Fixture, token: &str) -> TestResult<Socket> {
    let mut request = format!("ws://{}/myko", f.addr).into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let nodelay = true;
    Ok(
        tokio_tungstenite::connect_async_with_config(request, None, nodelay)
            .await?
            .0,
    )
}

pub async fn send(socket: &mut Socket, message: &MykoMessage) -> TestResult {
    socket
        .send(Message::Text(serde_json::to_string(message)?.into()))
        .await?;
    Ok(())
}

pub async fn send_binary(socket: &mut Socket, message: &MykoMessage) -> TestResult {
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(message, &mut bytes)?;
    socket.send(Message::Binary(bytes.into())).await?;
    Ok(())
}

pub async fn next_message(socket: &mut Socket) -> TestResult<MykoMessage> {
    match timeout(Duration::from_secs(3), socket.next())
        .await?
        .ok_or("socket closed")??
    {
        Message::Text(text) => Ok(serde_json::from_str(&text)?),
        Message::Binary(bytes) => Ok(ciborium::de::from_reader(bytes.as_ref())?),
        other => Err(format!("unexpected frame {other:?}").into()),
    }
}
