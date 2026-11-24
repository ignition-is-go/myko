//! A shared cache entry never decides who may read it.
//!
//! Every test drives real WebSocket connections, because the claim under test
//! spans the transport's per-subscriber authorization and the server cache.
#![allow(clippy::panic_in_result_fn)]

use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use myko::{
    hyphae::{Cell, Definite, MapExt, MapQuery, Materialize},
    prelude::*,
    report::{ReportContext, ReportHandler},
    request::{RequestCacheScope, RequestContext, WITHHELD_CLIENT_ID},
    view::{ViewBuildArgs, ViewHandler},
    wire::{MykoMessage, PingData, WrappedQuery, WrappedReport, WrappedView},
};
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer, Credentials,
    MykoAuthProvider, Principal, PrincipalKind,
};
use myko_server::{
    GatewayAccess, MykoServer,
    router::{route_connection, route_connection_with_auth},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[myko_item]
pub struct ScopeNote {
    pub body: String,
}

#[myko_query(ScopeNote)]
pub struct ScopeNotes {}
impl myko::query::QueryHandler for ScopeNotes {
    fn test_entity(_: myko::query::QueryTestContext<Self>) -> bool {
        true
    }
}

#[myko_view(ScopeNote)]
pub struct ScopeNotesView {}
impl ViewHandler for ScopeNotesView {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> impl MapQuery<Key = Arc<str>, Value = Arc<ScopeNote>> {
        ctx.view_context.query_map_by_str(ScopeNotes {})
    }
}

/// Default scope, no caller state: one graph for everyone.
#[myko_report(usize)]
pub struct ScopeNoteTally {}
impl ReportHandler for ScopeNoteTally {
    type Output = usize;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<usize>, Definite> {
        ctx.query_map(ScopeNotes {})
            .len()
            .map(|count| Arc::new(*count))
    }
}

/// Default scope, composed from another cached report.
#[myko_report(usize)]
pub struct ScopeNoteTallyTwice {}
impl ReportHandler for ScopeNoteTallyTwice {
    type Output = usize;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<usize>, Definite> {
        ctx.report(ScopeNoteTally {})
            .map(|count| Arc::new(count.saturating_mul(2)))
    }
}

fn caller(request: &RequestContext) -> String {
    let who = request.auth.as_ref().map_or_else(
        || "internal".to_owned(),
        |session| match session.check() {
            Err(error) => format!("refused ({error})"),
            Ok(()) => session.identity().map_or_else(
                || "anonymous".to_owned(),
                |identity| identity.principal.subject.clone(),
            ),
        },
    );
    let client = match request.client_id.as_deref() {
        Some(WITHHELD_CLIENT_ID) => "no connection",
        Some(_) => "a connection",
        None => "internal",
    };
    format!("{who} on {client}")
}

/// Reads its caller without declaring a scope. It must never answer for one.
#[myko_report(String)]
pub struct ScopeUndeclaredCaller {}
impl ReportHandler for ScopeUndeclaredCaller {
    type Output = String;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<String>, Definite> {
        Cell::new(Arc::new(caller(&ctx.req))).lock()
    }
}

/// Reads its caller under the principal scope.
#[myko_report(String)]
pub struct ScopePrincipalCaller {}
impl ReportHandler for ScopePrincipalCaller {
    type Output = String;
    fn request_cache_scope() -> RequestCacheScope {
        RequestCacheScope::PerPrincipal
    }
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<String>, Definite> {
        Cell::new(Arc::new(caller(&ctx.req))).lock()
    }
}

/// A shared report cannot recover a caller by asking a principal-scoped one.
#[myko_report(String)]
pub struct ScopeSharedOverPrincipal {}
impl ReportHandler for ScopeSharedOverPrincipal {
    type Output = String;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<String>, Definite> {
        ctx.report(ScopePrincipalCaller {})
    }
}

struct Tokens;
impl Authenticator for Tokens {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            let subject = credentials.bearer.ok_or(AuthError::Unauthenticated)?;
            Ok(AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: "fixture".into(),
                    subject,
                    kind: PrincipalKind::User,
                },
                client_id: None,
                scopes: Vec::new(),
                delegation: Vec::new(),
                claims: Value::Null,
                expires_at: SystemTime::UNIX_EPOCH
                    .checked_add(Duration::from_secs(u32::MAX.into()))
                    .ok_or(AuthError::Unavailable)?,
            })
        })
    }
}

/// Allows every read except the listed `(subject, operation)` pairs.
#[derive(Default)]
struct Policy {
    revision: AtomicU64,
    denied: Mutex<HashSet<(String, String)>>,
}
impl Policy {
    fn deny(&self, subject: &str, operation: &str) {
        self.denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((subject.into(), operation.into()));
        self.revision.fetch_add(1, Ordering::SeqCst);
    }
    fn decide(&self, subject: &str, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        let AuthorizationRequest::Execute { operation, .. } = request else {
            return Err(AuthError::Forbidden);
        };
        if self
            .denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&(subject.to_owned(), operation.to_owned()))
        {
            return Err(AuthError::Forbidden);
        }
        Ok(())
    }
    fn denials(&self, subject: &str) -> u64 {
        let count = self
            .denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(denied, _)| denied == subject)
            .count();
        u64::try_from(count).unwrap_or(u64::MAX)
    }
}
impl Authorizer for Policy {
    fn authorize(
        &self,
        identity: &AuthenticatedIdentity,
        request: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        self.decide(&identity.principal.subject, request)
    }
    fn authorize_anonymous(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        self.decide("anonymous", request)
    }
    fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }
    fn session_revision(&self, identity: Option<&AuthenticatedIdentity>) -> u64 {
        self.denials(identity.map_or("anonymous", |identity| identity.principal.subject.as_str()))
    }
}

#[derive(Clone, Copy)]
enum Auth {
    None,
    /// Sessions are closed when their effective permissions change.
    Snapshot,
    /// Sessions survive permission edits and each delivery is rechecked.
    Live,
}

struct Fixture {
    server: Arc<MykoServer>,
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
    policy: Arc<Policy>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    fn note(&self, id: &str) -> TestResult {
        self.server.ctx().set(&ScopeNote {
            id: id.into(),
            body: id.into(),
        })?;
        Ok(())
    }
    fn live_reports(&self) -> usize {
        self.server.ctx().report_cache_live_count()
    }
    fn live_query_maps(&self) -> usize {
        self.server.ctx().query_cache_live_count()
    }
}

async fn fixture(auth: Auth) -> TestResult<Fixture> {
    let server = Arc::new(MykoServer::builder().build());
    let policy = Arc::new(Policy::default());
    let provider = MykoAuthProvider::new(Arc::new(Tokens), policy.clone()).with_anonymous_access();
    let provider = match auth {
        Auth::None => None,
        Auth::Snapshot => Some(Arc::new(provider)),
        Auth::Live => Some(Arc::new(provider.with_live_permissions())),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let runtime = server.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let ctx = Arc::new(runtime.ctx());
            let info = runtime.server_info();
            let provider = provider.clone();
            tokio::spawn(async move {
                match provider {
                    Some(provider) => {
                        route_connection_with_auth(
                            stream,
                            peer,
                            ctx,
                            info,
                            GatewayAccess::Full,
                            provider,
                        )
                        .await
                    }
                    None => route_connection(stream, peer, ctx, info).await,
                }
            });
        }
    });
    Ok(Fixture {
        server,
        addr,
        task,
        policy,
    })
}

/// Connects with `token` as the bearer credential, or without one.
async fn connect(fixture: &Fixture, token: Option<&str>) -> TestResult<Socket> {
    let mut request = format!("ws://{}/myko", fixture.addr).into_client_request()?;
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
    }
    Ok(tokio_tungstenite::connect_async(request).await?.0)
}

#[derive(Debug, PartialEq)]
enum Reply {
    Report(Value),
    Rows(usize),
    Refused(String),
}

async fn next_message(socket: &mut Socket) -> TestResult<MykoMessage> {
    loop {
        match timeout(Duration::from_secs(5), socket.next())
            .await?
            .ok_or("socket closed")??
        {
            Message::Text(text) => return Ok(serde_json::from_str(&text)?),
            Message::Binary(bytes) => return Ok(ciborium::de::from_reader(bytes.as_ref())?),
            _ => {}
        }
    }
}

/// The next reply addressed to `tx`, skipping output for other subscriptions.
#[allow(clippy::match_same_arms)]
async fn reply(socket: &mut Socket, tx: &str) -> TestResult<Reply> {
    loop {
        match next_message(socket).await? {
            MykoMessage::ReportResponse(response) if response.tx == tx => {
                return Ok(Reply::Report(response.response));
            }
            MykoMessage::QueryResponse(response) if response.tx.as_ref() == tx => {
                return Ok(Reply::Rows(response.upserts.len()));
            }
            MykoMessage::ViewResponse(response) if response.tx.as_ref() == tx => {
                return Ok(Reply::Rows(response.upserts.len()));
            }
            MykoMessage::ReportError(error) if error.tx == tx => {
                return Ok(Reply::Refused(error.message));
            }
            MykoMessage::QueryError(error) if error.tx == tx => {
                return Ok(Reply::Refused(error.message));
            }
            MykoMessage::ViewError(error) if error.tx == tx => {
                return Ok(Reply::Refused(error.message));
            }
            _ => {}
        }
    }
}

fn subscription(operation: &str, tx: &str) -> MykoMessage {
    match operation {
        "ScopeNotes" => MykoMessage::Query(WrappedQuery {
            query: json!({ "tx": tx }),
            query_id: operation.into(),
            query_item_type: "ScopeNote".into(),
            window: None,
        }),
        "ScopeNotesView" => MykoMessage::View(WrappedView {
            view: json!({ "tx": tx }),
            view_id: operation.into(),
            view_item_type: "ScopeNote".into(),
            window: None,
            sample_rate: None,
        }),
        _ => MykoMessage::Report(WrappedReport {
            report: json!({ "tx": tx }),
            report_id: operation.into(),
        }),
    }
}

async fn subscribe(socket: &mut Socket, operation: &str, tx: &str) -> TestResult<Reply> {
    socket
        .send(Message::Text(
            serde_json::to_string(&subscription(operation, tx))?.into(),
        ))
        .await?;
    reply(socket, tx).await
}

/// Proves nothing further is queued for this socket ahead of the echo.
async fn quiet_until_ping(socket: &mut Socket, id: &str) -> TestResult {
    let ping = MykoMessage::Ping(PingData {
        id: id.into(),
        timestamp: 0,
    });
    socket
        .send(Message::Text(serde_json::to_string(&ping)?.into()))
        .await?;
    match next_message(socket).await? {
        MykoMessage::Ping(echo) if echo.id == id => Ok(()),
        other => Err(format!("expected only the ping echo, got {other:?}").into()),
    }
}

fn refused() -> Reply {
    Reply::Refused("permission denied".into())
}

const GUARDED: [&str; 4] = [
    "ScopeNotes",
    "ScopeNotesView",
    "ScopeNoteTally",
    "ScopeNoteTallyTwice",
];

fn allowed(operation: &str, notes: usize) -> Reply {
    match operation {
        "ScopeNoteTally" => Reply::Report(json!(notes)),
        "ScopeNoteTallyTwice" => Reply::Report(json!(notes.saturating_mul(2))),
        _ => Reply::Rows(notes),
    }
}

#[tokio::test]
async fn one_principal_on_two_connections_builds_one_graph() -> TestResult {
    let f = fixture(Auth::Live).await?;
    f.note("a")?;
    let mut first = connect(&f, Some("alice")).await?;
    let mut second = connect(&f, Some("alice")).await?;
    assert_eq!(
        subscribe(&mut first, "ScopeNoteTally", "first").await?,
        Reply::Report(json!(1))
    );
    assert_eq!(
        subscribe(&mut second, "ScopeNoteTally", "second").await?,
        Reply::Report(json!(1))
    );
    assert_eq!((f.live_reports(), f.live_query_maps()), (1, 1));

    f.note("b")?;
    assert_eq!(reply(&mut first, "first").await?, Reply::Report(json!(2)));
    assert_eq!(reply(&mut second, "second").await?, Reply::Report(json!(2)));
    assert_eq!((f.live_reports(), f.live_query_maps()), (1, 1));
    Ok(())
}

#[tokio::test]
async fn a_warm_entry_never_admits_an_unauthorized_principal() -> TestResult {
    for auth in [Auth::Snapshot, Auth::Live] {
        for authorized_first in [true, false] {
            let f = fixture(auth).await?;
            f.note("a")?;
            for operation in GUARDED {
                f.policy.deny("bob", operation);
            }
            let mut alice = connect(&f, Some("alice")).await?;
            let mut bob = connect(&f, Some("bob")).await?;
            for operation in GUARDED {
                if authorized_first {
                    assert_eq!(
                        subscribe(&mut alice, operation, operation).await?,
                        allowed(operation, 1)
                    );
                    assert_eq!(subscribe(&mut bob, operation, operation).await?, refused());
                } else {
                    assert_eq!(subscribe(&mut bob, operation, operation).await?, refused());
                    assert_eq!(
                        subscribe(&mut alice, operation, operation).await?,
                        allowed(operation, 1)
                    );
                    let retry = format!("{operation}-retry");
                    assert_eq!(subscribe(&mut bob, operation, &retry).await?, refused());
                }
            }
            assert!(f.live_reports() >= 2, "alice's reports are warm");

            f.note("b")?;
            quiet_until_ping(&mut bob, "after-change").await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_nested_read_is_covered_by_the_outer_authorization_only() -> TestResult {
    let f = fixture(Auth::Live).await?;
    f.note("a")?;
    f.policy.deny("bob", "ScopeNoteTally");
    let mut alice = connect(&f, Some("alice")).await?;
    let mut bob = connect(&f, Some("bob")).await?;
    assert_eq!(
        subscribe(&mut alice, "ScopeNoteTally", "inner").await?,
        Reply::Report(json!(1))
    );
    // The composition is what bob is authorized for, so it is served from the
    // warm inner entry, while the inner report by itself stays refused.
    assert_eq!(
        subscribe(&mut bob, "ScopeNoteTallyTwice", "outer").await?,
        Reply::Report(json!(2))
    );
    assert_eq!(
        subscribe(&mut bob, "ScopeNoteTally", "inner").await?,
        refused()
    );
    assert_eq!(f.live_reports(), 2);
    Ok(())
}

#[tokio::test]
async fn an_undeclared_caller_read_is_refused_for_every_caller() -> TestResult {
    for auth in [Auth::None, Auth::Live] {
        let f = fixture(auth).await?;
        let token = matches!(auth, Auth::Live).then_some("alice");
        let mut first = connect(&f, token).await?;
        let mut second = connect(&f, token.map(|_| "bob")).await?;
        let expected = Reply::Report(json!("refused (permission denied) on no connection"));
        for operation in ["ScopeUndeclaredCaller", "ScopeSharedOverPrincipal"] {
            assert_eq!(subscribe(&mut first, operation, operation).await?, expected);
            assert_eq!(
                subscribe(&mut second, operation, operation).await?,
                expected
            );
        }
        let internal = f.server.ctx().report(
            ScopeUndeclaredCaller {},
            f.server.ctx().new_server_transaction(),
        );
        assert_eq!(
            *myko::hyphae::Gettable::get(&internal),
            "refused (permission denied) on no connection"
        );
    }
    Ok(())
}

#[tokio::test]
async fn principal_scoped_results_never_cross_principals() -> TestResult {
    for auth in [Auth::Snapshot, Auth::Live] {
        let f = fixture(auth).await?;
        let mut alice = connect(&f, Some("alice")).await?;
        let mut bob = connect(&f, Some("bob")).await?;
        let mut alice_again = connect(&f, Some("alice")).await?;
        let mut anonymous = connect(&f, None).await?;
        let mut anonymous_again = connect(&f, None).await?;
        let operation = "ScopePrincipalCaller";
        for (socket, expected) in [
            (&mut alice, "alice on no connection"),
            (&mut bob, "bob on no connection"),
            (&mut anonymous, "anonymous on no connection"),
            (&mut alice_again, "alice on no connection"),
            (&mut anonymous_again, "anonymous on no connection"),
        ] {
            assert_eq!(
                subscribe(socket, operation, operation).await?,
                Reply::Report(json!(expected))
            );
        }
        assert_eq!(f.live_reports(), 3, "one entry per principal");
        let internal = f.server.ctx().report(
            ScopePrincipalCaller {},
            f.server.ctx().new_server_transaction(),
        );
        assert_eq!(
            *myko::hyphae::Gettable::get(&internal),
            "internal on no connection"
        );
        assert_eq!(
            f.live_reports(),
            4,
            "internal callers share with no session"
        );
    }
    Ok(())
}

#[tokio::test]
async fn revoking_one_subscriber_leaves_the_shared_entry_serving_the_other() -> TestResult {
    let f = fixture(Auth::Live).await?;
    f.note("a")?;
    let mut alice = connect(&f, Some("alice")).await?;
    let mut bob = connect(&f, Some("bob")).await?;
    for socket in [&mut alice, &mut bob] {
        assert_eq!(
            subscribe(socket, "ScopeNoteTally", "count").await?,
            Reply::Report(json!(1))
        );
    }
    assert_eq!(f.live_reports(), 1);

    f.policy.deny("bob", "ScopeNoteTally");
    assert_eq!(reply(&mut bob, "count").await?, refused());

    f.note("b")?;
    assert_eq!(reply(&mut alice, "count").await?, Reply::Report(json!(2)));
    quiet_until_ping(&mut bob, "after-revocation").await?;
    assert_eq!(f.live_reports(), 1);
    assert_eq!(
        subscribe(&mut bob, "ScopeNoteTally", "again").await?,
        refused()
    );
    Ok(())
}

#[tokio::test]
async fn a_permission_change_closes_only_the_affected_snapshot_session() -> TestResult {
    let f = fixture(Auth::Snapshot).await?;
    f.note("a")?;
    let mut alice = connect(&f, Some("alice")).await?;
    let mut bob = connect(&f, Some("bob")).await?;
    for socket in [&mut alice, &mut bob] {
        assert_eq!(
            subscribe(socket, "ScopeNoteTally", "count").await?,
            Reply::Report(json!(1))
        );
    }
    assert_eq!(f.live_reports(), 1);

    f.policy.deny("bob", "ScopeNoteTally");
    match timeout(Duration::from_secs(5), bob.next()).await? {
        None | Some(Err(_) | Ok(Message::Close(_))) => {}
        other => return Err(format!("expected bob to be closed, got {other:?}").into()),
    }

    f.note("b")?;
    assert_eq!(reply(&mut alice, "count").await?, Reply::Report(json!(2)));
    assert_eq!(f.live_reports(), 1);
    let mut bob = connect(&f, Some("bob")).await?;
    assert_eq!(
        subscribe(&mut bob, "ScopeNoteTally", "again").await?,
        refused()
    );
    Ok(())
}

#[tokio::test]
async fn a_permission_change_moves_a_principal_to_a_new_entry() -> TestResult {
    let f = fixture(Auth::Live).await?;
    let mut alice = connect(&f, Some("alice")).await?;
    let operation = "ScopePrincipalCaller";
    assert_eq!(
        subscribe(&mut alice, operation, "before").await?,
        Reply::Report(json!("alice on no connection"))
    );
    assert_eq!(f.live_reports(), 1);
    f.policy.deny("alice", "ScopeNotes");
    assert_eq!(
        subscribe(&mut alice, operation, "after").await?,
        Reply::Report(json!("alice on no connection"))
    );
    assert_eq!(
        f.live_reports(),
        2,
        "the entry is keyed by the permission revision"
    );
    Ok(())
}

#[tokio::test]
async fn anonymous_callers_share_identity_free_entries_but_keep_their_own_authorization()
-> TestResult {
    let f = fixture(Auth::Live).await?;
    f.note("a")?;
    f.policy.deny("anonymous", "ScopeNoteTallyTwice");
    let mut alice = connect(&f, Some("alice")).await?;
    let mut anonymous = connect(&f, None).await?;
    let mut anonymous_again = connect(&f, None).await?;
    for socket in [&mut alice, &mut anonymous, &mut anonymous_again] {
        assert_eq!(
            subscribe(socket, "ScopeNoteTally", "count").await?,
            Reply::Report(json!(1))
        );
    }
    assert_eq!((f.live_reports(), f.live_query_maps()), (1, 1));

    assert_eq!(
        subscribe(&mut alice, "ScopeNoteTallyTwice", "twice").await?,
        Reply::Report(json!(2))
    );
    assert_eq!(
        subscribe(&mut anonymous, "ScopeNoteTallyTwice", "twice").await?,
        refused()
    );
    Ok(())
}

#[tokio::test]
async fn a_server_without_auth_shares_one_graph_between_connections() -> TestResult {
    let f = fixture(Auth::None).await?;
    f.note("a")?;
    let mut first = connect(&f, None).await?;
    let mut second = connect(&f, None).await?;
    for socket in [&mut first, &mut second] {
        for operation in GUARDED {
            assert_eq!(
                subscribe(socket, operation, operation).await?,
                allowed(operation, 1)
            );
        }
        assert_eq!(
            subscribe(socket, "ScopePrincipalCaller", "caller").await?,
            Reply::Report(json!("internal on no connection"))
        );
    }
    assert_eq!((f.live_reports(), f.live_query_maps()), (3, 1));
    Ok(())
}
