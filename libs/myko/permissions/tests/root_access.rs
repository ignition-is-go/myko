//! Access to a root is given and taken by whoever may administer permissions.
//! A grant of a root opens every type below it, so the right to write the row
//! that is the root is not enough. The commands ask that themselves, so a
//! command of the application that runs one of them is answered by the right
//! of its caller.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    core::capability::{CommandSending, EventPublishing},
    server::{Joined, NetworkHealth, RootAccess, RootAccessKind},
    wire::{MykoMessage, command::WrappedCommand},
};
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer, Credentials,
    MykoAuthProvider, Principal, PrincipalKind,
};
use myko_permissions::{
    CredentialScopeMode, GiveRootAccess, MemoryPermissionStorage, OperatorPrincipal,
    PermissionPrincipalKind, Permissions, RemoveRootAccess, bootstrap,
};
use myko_server::{
    GatewayAccess, MykoServer,
    router::{route_connection, route_connection_with_auth},
};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item]
    pub struct RootAccessProject {
        pub name: String,
    }
}
use project::{RootAccessProject, RootAccessProjectId};

/// A command of the application that writes the row that is the root.
#[myko::myko_command]
pub struct RenameRootAccessProject {
    pub id: RootAccessProjectId,
    pub name: String,
}
impl CommandHandler for RenameRootAccessProject {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        ctx.emit_set(&RootAccessProject {
            id: self.id,
            name: self.name,
        })
    }
}

/// A command of the application whose handler runs the stock one.
#[myko::myko_command]
pub struct ShareRootAccessProject {
    pub id: String,
    pub node: String,
    pub take: bool,
}
impl CommandHandler for ShareRootAccessProject {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let root_type = "RootAccessProject".to_owned();
        if self.take {
            ctx.execute_command(RemoveRootAccess {
                root_type,
                root_id: self.id,
                to: self.node,
                item_type: None,
            })?;
        } else {
            ctx.execute_command(GiveRootAccess {
                root_type,
                root_id: self.id,
                to: self.node,
                write: true,
                item_type: None,
            })?;
        }
        Ok(())
    }
}

/// The bearer token is the subject.
struct Tokens;
impl Authenticator for Tokens {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            Ok(AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: "fixture".into(),
                    subject: credentials.bearer.ok_or(AuthError::Unauthenticated)?,
                    kind: PrincipalKind::User,
                },
                client_id: None,
                scopes: vec![],
                delegation: vec![],
                claims: Value::Null,
                expires_at: SystemTime::now()
                    .checked_add(Duration::from_mins(1))
                    .ok_or(AuthError::Unavailable)?,
            })
        })
    }
}

/// An application that lets everybody do everything, signed in or not.
struct Permissive;
impl Authorizer for Permissive {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn authorize_anonymous(&self, _: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        Ok(())
    }
}

/// A network that notes each change of access that reaches it.
#[derive(Default)]
struct Recorded(Mutex<Vec<RootAccess>>);
impl Recorded {
    fn changes(&self) -> Vec<RootAccess> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
impl Joined for Recorded {
    fn health(&self) -> NetworkHealth {
        NetworkHealth::default()
    }
    fn change_access(&self, change: &RootAccess) -> Result<(), String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(change.clone());
        Ok(())
    }
}

struct Fixture {
    server: Arc<MykoServer>,
    address: std::net::SocketAddr,
    network: Arc<Recorded>,
    // The server holds the network weakly.
    _joined: Arc<dyn Joined>,
    _permissions: Arc<Permissions>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fixture() -> TestResult<Fixture> {
    fixture_of(true).await
}

/// A server with the project `p1`, an administrator `admin`, and an
/// application policy that refuses nobody. Without `sign_in` the server has
/// its permissions and no way to say who calls.
async fn fixture_of(sign_in: bool) -> TestResult<Fixture> {
    let storage = Arc::new(MemoryPermissionStorage::new());
    bootstrap(
        storage.as_ref(),
        OperatorPrincipal {
            issuer: "fixture".into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "Administrator".into(),
        },
        "host-operator",
        "first administrator",
    )?;
    let server = Arc::new(MykoServer::builder().build());
    let permissions = Arc::new(Permissions::new(storage, CredentialScopeMode::LocalGrants));
    permissions.attach(Arc::new(server.ctx()))?;
    let network = Arc::new(Recorded::default());
    let joined: Arc<dyn Joined> = network.clone();
    server.ctx().set_network(&joined);
    server.ctx().set(&RootAccessProject {
        id: "p1".into(),
        name: "first".into(),
    })?;
    server.ctx().settle();
    let authorizer = permissions.administration_authorizer(Arc::new(Permissive));
    let provider =
        Arc::new(MykoAuthProvider::new(Arc::new(Tokens), authorizer).with_anonymous_access());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let runtime = server.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let context = Arc::new(runtime.ctx());
            let info = runtime.server_info();
            let provider = provider.clone();
            tokio::spawn(async move {
                if !sign_in {
                    return route_connection(stream, peer, context, info).await;
                }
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
    Ok(Fixture {
        server,
        address,
        network,
        _joined: joined,
        _permissions: permissions,
        task,
    })
}

/// A connection of the person `token`, or of nobody who is signed in.
async fn connect(f: &Fixture, token: Option<&str>) -> TestResult<Socket> {
    let mut request = format!("ws://{}/myko", f.address).into_client_request()?;
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
    }
    Ok(tokio_tungstenite::connect_async(request).await?.0)
}

/// The command's result, or the message of its error.
async fn command(
    socket: &mut Socket,
    command_id: &str,
    mut args: Value,
) -> TestResult<Result<Value, String>> {
    let tx = format!("{command_id}-{args}");
    args.as_object_mut()
        .ok_or("args")?
        .insert("tx".into(), json!(tx));
    let message = MykoMessage::Command(WrappedCommand {
        command: args,
        command_id: command_id.into(),
    });
    socket
        .send(Message::Text(serde_json::to_string(&message)?.into()))
        .await?;
    loop {
        let frame = timeout(Duration::from_secs(3), socket.next())
            .await?
            .ok_or("socket closed")??;
        let Message::Text(text) = frame else {
            continue;
        };
        match serde_json::from_str(text.as_str())? {
            MykoMessage::CommandResponse(response) if response.tx == tx => {
                return Ok(Ok(response.response));
            }
            MykoMessage::CommandError(error) if error.tx == tx => return Ok(Err(error.message)),
            _ => {}
        }
    }
}

const NODE: &str = "ed25519:0000000000000000000000000000000000000000000000000000000000000000";

fn give() -> Value {
    json!({ "rootType": "RootAccessProject", "rootId": "p1", "to": NODE, "write": true })
}

fn take() -> Value {
    json!({ "rootType": "RootAccessProject", "rootId": "p1", "to": NODE })
}

fn name_of(f: &Fixture) -> Option<Value> {
    use myko::common::to_value::ToValue;
    let rows = f.server.registry.get_or_create("RootAccessProject");
    let row = rows.get_value(&Arc::from("p1"))?;
    row.to_value().get("name").cloned()
}

async fn rename(socket: &mut Socket, name: &str) -> TestResult<Result<Value, String>> {
    let args = json!({ "id": "p1", "name": name });
    command(socket, "RenameRootAccessProject", args).await
}

/// The application lets this person write the row that is the root, and the
/// person does. That is not the right to open what is below it.
#[tokio::test]
async fn a_person_who_writes_the_root_row_gives_and_takes_no_access() -> TestResult {
    let f = fixture().await?;
    let mut writer = connect(&f, Some("writer")).await?;
    rename(&mut writer, "renamed").await??;
    assert_eq!(name_of(&f), Some(json!("renamed")));
    for (command_id, args) in [("GiveRootAccess", give()), ("RemoveRootAccess", take())] {
        let refused = command(&mut writer, command_id, args).await?;
        assert_eq!(refused, Err("permission denied".to_owned()));
    }
    assert_eq!(f.network.changes(), Vec::new());
    Ok(())
}

#[tokio::test]
async fn an_administrator_gives_and_takes_access() -> TestResult {
    let f = fixture().await?;
    let mut admin = connect(&f, Some("admin")).await?;
    command(&mut admin, "GiveRootAccess", give()).await??;
    command(&mut admin, "RemoveRootAccess", take()).await??;
    assert_eq!(
        f.network.changes(),
        [changed(Some(RootAccessKind::Write)), changed(None)]
    );
    Ok(())
}

/// The application lets a caller who is not signed in do everything it has.
/// Access to a root is not among that.
#[tokio::test]
async fn nobody_who_is_not_signed_in_gives_or_takes_access() -> TestResult {
    let f = fixture().await?;
    let mut anonymous = connect(&f, None).await?;
    rename(&mut anonymous, "by nobody").await??;
    assert_eq!(name_of(&f), Some(json!("by nobody")));
    for (command_id, args) in [("GiveRootAccess", give()), ("RemoveRootAccess", take())] {
        let refused = command(&mut anonymous, command_id, args).await?;
        assert!(refused.is_err(), "{refused:?}");
    }
    assert_eq!(f.network.changes(), Vec::new());
    Ok(())
}

fn share(take: bool) -> Value {
    json!({ "id": "p1", "node": NODE, "take": take })
}

fn changed(access: Option<RootAccessKind>) -> RootAccess {
    RootAccess {
        root_type: "RootAccessProject".into(),
        root_id: "p1".into(),
        to: NODE.into(),
        access,
        item_type: None,
    }
}

/// The application lets everybody run its own command. What that command
/// runs inside is asked for the right of whoever called.
#[tokio::test]
async fn a_command_of_the_application_gives_no_access_for_a_caller_without_the_right() -> TestResult
{
    let f = fixture().await?;
    for who in [Some("writer"), None] {
        let mut caller = connect(&f, who).await?;
        for take in [false, true] {
            let refused = command(&mut caller, "ShareRootAccessProject", share(take)).await?;
            assert!(refused.is_err(), "{who:?}: {refused:?}");
        }
    }
    assert_eq!(f.network.changes(), Vec::new());
    Ok(())
}

#[tokio::test]
async fn a_command_of_the_application_gives_access_for_an_administrator() -> TestResult {
    let f = fixture().await?;
    let mut admin = connect(&f, Some("admin")).await?;
    command(&mut admin, "ShareRootAccessProject", share(false)).await??;
    command(&mut admin, "ShareRootAccessProject", share(true)).await??;
    assert_eq!(
        f.network.changes(),
        [changed(Some(RootAccessKind::Write)), changed(None)]
    );
    Ok(())
}

fn by_the_server(server: &MykoServer, take: bool) -> Result<(), CommandError> {
    let ctx = Arc::new(server.ctx());
    let command =
        |name: &str| CommandContext::new(name.into(), ctx.new_server_transaction(), ctx.clone());
    let (root_type, root_id, to) = (
        "RootAccessProject".to_owned(),
        "p1".to_owned(),
        NODE.to_owned(),
    );
    if take {
        let take = RemoveRootAccess {
            root_type,
            root_id,
            to,
            item_type: None,
        };
        take.execute(command("RemoveRootAccess")).map(drop)
    } else {
        let give = GiveRootAccess {
            root_type,
            root_id,
            to,
            write: true,
            item_type: None,
        };
        give.execute(command("GiveRootAccess")).map(drop)
    }
}

/// A command that the server itself runs has no caller, and is refused like
/// every other change of a permission. Code of the server asks the network
/// itself.
#[tokio::test]
async fn a_command_that_the_server_itself_runs_is_refused() -> TestResult {
    let f = fixture().await?;
    for take in [false, true] {
        let refused = by_the_server(&f.server, take).map_err(|error| error.message);
        assert!(refused.is_err(), "{refused:?}");
    }
    assert_eq!(f.network.changes(), Vec::new());
    let network = f.server.ctx().network().ok_or("no network")?;
    network.change_access(&changed(Some(RootAccessKind::Write)))?;
    assert_eq!(f.network.changes(), [changed(Some(RootAccessKind::Write))]);
    Ok(())
}

/// Without permissions nobody can say who may administer them.
#[tokio::test]
async fn a_server_without_permissions_refuses_both() -> TestResult {
    let server = MykoServer::builder().build();
    let network = Arc::new(Recorded::default());
    let joined: Arc<dyn Joined> = network.clone();
    server.ctx().set_network(&joined);
    server.ctx().set(&RootAccessProject {
        id: "p1".into(),
        name: "first".into(),
    })?;
    server.ctx().settle();
    for take in [false, true] {
        let refused = by_the_server(&server, take).map_err(|error| error.message);
        assert!(refused.is_err(), "{refused:?}");
    }
    assert_eq!(network.changes(), Vec::new());
    Ok(())
}

/// A stock command of the permissions, run inside a command of the
/// application.
#[myko::myko_command]
pub struct DropGroup {
    pub id: String,
}
impl CommandHandler for DropGroup {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        ctx.execute_command(myko_permissions::RemovePermissionGroup {
            expected_revision: 1,
            id: self.id.as_str().into(),
            reason: "x".into(),
        })?;
        Ok(())
    }
}

/// One command through the MCP tool `execute` over HTTP POST, as a caller
/// from outside sends it. Whether it went through, and what was answered.
async fn by_mcp(
    f: &Fixture,
    token: Option<&str>,
    name: &str,
    args: &Value,
) -> TestResult<(bool, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let code = format!(
        "try {{ const r = await myko.command('{name}', {args}); return 'WENT ' + \
         JSON.stringify(r); }} catch (e) {{ return 'REFUSED ' + e; }}"
    );
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "execute", "arguments": { "code": code } },
    })
    .to_string();
    let sign = token.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    let request = format!(
        "POST /myko/mcp HTTP/1.1\r\nHost: {}\r\n{sign}Content-Type: application/json\r\nAccept: \
         application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: \
         close\r\n\r\n{body}",
        f.address,
        body.len()
    );
    let mut tcp = TcpStream::connect(f.address).await?;
    tcp.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    timeout(Duration::from_secs(20), tcp.read_to_end(&mut answer)).await??;
    let text = String::from_utf8_lossy(&answer).into_owned();
    let said = text.split("\r\n\r\n").last().unwrap_or_default().to_owned();
    Ok((said.contains("WENT"), said))
}

/// Each command that changes access to a root, alone and inside a command of
/// the application, and next to them a stock command of the permissions the
/// same two ways.
fn changes_of_permissions() -> [(&'static str, Value); 6] {
    let group = json!({ "expectedRevision": 1, "id": "none", "reason": "x" });
    [
        ("GiveRootAccess", give()),
        ("RemoveRootAccess", take()),
        ("ShareRootAccessProject", share(false)),
        ("ShareRootAccessProject", share(true)),
        ("RemovePermissionGroup", group),
        ("DropGroup", json!({ "id": "none" })),
    ]
}

/// Nobody of `callers` changes anything, over the websocket or over MCP.
async fn all_are_refused(f: &Fixture, callers: &[Option<&str>]) -> TestResult {
    for who in callers {
        for (name, args) in changes_of_permissions() {
            let mut socket = connect(f, *who).await?;
            let by_socket = command(&mut socket, name, args.clone()).await?;
            assert!(by_socket.is_err(), "{who:?} {name}: {by_socket:?}");
            let (went, said) = by_mcp(f, *who, name, &args).await?;
            assert!(!went, "{who:?} {name} over MCP: {said}");
        }
    }
    assert_eq!(f.network.changes(), Vec::new());
    Ok(())
}

/// With sign-in, nobody but the administrator changes access, whichever way
/// the command comes in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_sign_in_only_the_administrator_changes_access() -> TestResult {
    let f = fixture().await?;
    all_are_refused(&f, &[Some("writer"), None]).await?;
    let access = changes_of_permissions().into_iter().take(4);
    for (name, args) in access {
        let mut socket = connect(&f, Some("admin")).await?;
        command(&mut socket, name, args.clone()).await??;
        let (went, said) = by_mcp(&f, Some("admin"), name, &args).await?;
        assert!(went, "{name} over MCP: {said}");
    }
    assert_eq!(f.network.changes().len(), 8);
    Ok(())
}

/// The permissions are attached and nobody can sign in. A request from
/// outside has no caller then, as a request of the server itself has none.
/// So nobody changes access, with a token or without.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_sign_in_nobody_from_outside_changes_access() -> TestResult {
    let f = fixture_of(false).await?;
    all_are_refused(&f, &[None, Some("writer")]).await
}
