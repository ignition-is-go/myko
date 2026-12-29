//! Test only. The root type that both programs of the two-server test know,
//! and the program itself: a server on a node store that joins the network the
//! environment names, and does what the test asks on its standard input.
//!
//! Each line that comes in is one ask as JSON, and each gets one line as its
//! answer. A row is written and read through the server's own context, as a
//! service inside the program does it.

use std::{
    io::{BufRead as _, Write as _},
    path::PathBuf,
    process::ExitCode,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use myko::{
    command::{CommandContext, CommandHandlerRegistration},
    prelude::ToValue as _,
    request::RequestContext,
    server::{MykoServerContext, RootAccess, RootAccessKind},
};
use myko_node_store::NodeStore;
use myko_permissions::{CredentialScopeMode, MemoryPermissionStorage, Permissions};
use myko_server::MykoServer;
use serde_json::{Value, json};

mod project {
    use myko::prelude::*;

    /// The root: whoever makes one owns it, and gives others access to it.
    #[myko_item(shared(root))]
    pub struct ConnectProject {
        pub name: String,
    }
}

pub use project::*;

type Failure = Box<dyn std::error::Error + Send + Sync>;

fn text<'a>(ask: &'a Value, field: &str) -> Result<&'a str, Failure> {
    ask.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("the ask has no `{field}`").into())
}

/// Waits until the store holds what `work` wrote, and gives why it does not.
fn stored<R>(ctx: &MykoServerContext, work: impl FnOnce() -> R) -> Result<R, Failure> {
    let (given, unstored) = ctx.operate(work);
    let (told, answer) = flume::bounded(1);
    unstored.when_stored(move |stored| drop(told.send(stored)));
    answer
        .recv()?
        .map_err(|why| format!("not stored: {why:?}"))?;
    Ok(given)
}

/// Gives or takes access to a root as code of the server does it, with no
/// caller: it asks the network of the server itself. The commands refuse a
/// request with no caller.
fn access(ctx: &MykoServerContext, ask: &Value, give: bool) -> Result<Value, Failure> {
    let field = |field: &str| text(ask, field).map(ToOwned::to_owned);
    let item_type = ask.get("itemType").and_then(Value::as_str);
    let write = ask.get("write").and_then(Value::as_bool).unwrap_or(false);
    let kind = if write {
        RootAccessKind::Write
    } else {
        RootAccessKind::Read
    };
    let change = RootAccess {
        root_type: field("rootType")?,
        root_id: field("rootId")?,
        to: field("to")?,
        access: give.then_some(kind),
        item_type: item_type.map(ToOwned::to_owned),
    };
    let network = ctx.network().ok_or("this server is joined to no network")?;
    network.change_access(&change)?;
    Ok(json!({}))
}

/// The answers to the changes of access that were asked with `beside`, in
/// the order in which they were answered.
static BESIDE: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// Changes access beside what is asked next, since a change that waits for a
/// holder is answered late. `besides` gives the answers so far.
fn beside(ctx: &MykoServerContext, ask: &Value) -> Result<Value, Failure> {
    let give = text(ask, "beside")? == "give";
    let (ctx, ask) = (ctx.clone(), ask.clone());
    std::thread::spawn(move || {
        let answer =
            access(&ctx, &ask, give).unwrap_or_else(|why| json!({ "error": why.to_string() }));
        let mut answers = BESIDE.lock().unwrap_or_else(PoisonError::into_inner);
        answers.push(answer);
    });
    Ok(json!({}))
}

/// Runs a command as the server does for a client: by its name, as one
/// operation, and answered once the store has what it wrote.
fn command(ctx: &MykoServerContext, ask: &Value) -> Result<Value, Failure> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let name = text(ask, "name")?.to_owned();
    let args = ask.get("args").cloned().unwrap_or_else(|| json!({}));
    let registered = myko::inventory::iter::<CommandHandlerRegistration>();
    let registration = registered
        .into_iter()
        .find(|registration| registration.command_id == name)
        .ok_or_else(|| format!("this program has no command {name}"))?;
    // A start begins at the time, so no transaction has the id of an earlier
    // one.
    let since = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let count = COUNT.fetch_add(1, Ordering::SeqCst);
    let tx: Arc<str> = format!("tx-{since}-{count}").into();
    let request = RequestContext::from_client(Arc::clone(&tx), "the test".into(), ctx.host_id);
    let context = CommandContext::new(
        name.as_str().into(),
        Arc::new(request),
        Arc::new(ctx.clone()),
    );
    let executor = (registration.factory)();
    let (result, unstored) = ctx.operate(|| executor.execute_from_value(args, context));
    let (told, answered) = flume::bounded(1);
    unstored.when_stored(move |stored| {
        drop(told.send(myko::command::answer(result, stored, &tx, &name)));
    });
    let result = answered.recv()?.map_err(|error| error.message)?;
    Ok(json!({ "result": result }))
}

fn answer(server: &MykoServer, store: &NodeStore, ask: &Value) -> Result<Value, Failure> {
    let ctx = server.ctx();
    match text(ask, "do")? {
        "set" => {
            let ty = text(ask, "type")?;
            let row = ask.get("row").cloned().ok_or("the ask has no `row`")?;
            let item = ctx
                .parse_item(ty, row)
                .ok_or_else(|| format!("this program reads no such {ty}"))?;
            stored(&ctx, || ctx.set_dyn(item))?.map_err(|why| format!("refused: {why}"))?;
            Ok(json!({}))
        }
        "del" => {
            let (ty, id) = (text(ask, "type")?, text(ask, "id")?);
            stored(&ctx, || ctx.del_by_id(ty, id))?.map_err(|why| format!("refused: {why}"))?;
            Ok(json!({}))
        }
        "rows" => {
            let ty = text(ask, "type")?;
            let mut rows: Vec<Value> = ctx
                .registry
                .get_or_create(ty)
                .snapshot()
                .into_iter()
                .map(|(_, row)| row.to_value())
                .collect();
            rows.sort_by_key(|row| row.get("id").and_then(Value::as_str).map(ToOwned::to_owned));
            Ok(json!({ "rows": rows }))
        }
        "command" => command(&ctx, ask),
        "give" => access(&ctx, ask, true),
        "remove" => access(&ctx, ask, false),
        "beside" => beside(&ctx, ask),
        "besides" => {
            let answers = BESIDE.lock().unwrap_or_else(PoisonError::into_inner);
            Ok(json!({ "answers": *answers }))
        }
        "health" => Ok(json!({ "health": server.network_health() })),
        "status" => Ok(json!({ "status": format!("{:?}", store.status()) })),
        "interrupted" => {
            let commands = myko_server::DurableStore::persister(store).interrupted();
            let named = |command: &myko::server::InterruptedCommand| {
                let rows = command.rows.iter();
                let mut rows: Vec<_> = rows
                    .map(|row| format!("{} {}", row.entity_type, row.id))
                    .collect();
                rows.sort();
                json!({ "command": command.command, "rows": rows })
            };
            Ok(json!({ "interrupted": commands.iter().map(named).collect::<Vec<_>>() }))
        }
        other => Err(format!("unknown ask `{other}`").into()),
    }
}

fn say(line: &Value) {
    let mut out = std::io::stdout().lock();
    drop(writeln!(out, "{line}"));
    drop(out.flush());
}

/// Answers the asks of the test until its end of the pipe closes.
fn follow(server: &MykoServer, store: &NodeStore) {
    while !server.is_ready() {
        std::thread::sleep(Duration::from_millis(5));
    }
    say(&json!({ "ready": true, "health": server.network_health() }));
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(ask) => answer(server, store, &ask)
                .unwrap_or_else(|why| json!({ "error": why.to_string() })),
            Err(error) => json!({ "error": error.to_string() }),
        };
        say(&reply);
    }
}

fn serve(folder: PathBuf) -> Result<(), Failure> {
    let store = Arc::new(NodeStore::open(folder)?);
    let durable: Arc<dyn myko_server::DurableStore> = store.clone();
    let server = Arc::new(
        MykoServer::builder()
            .with_bind_addr(([127, 0, 0, 1], 0).into())
            .with_store(durable)
            .with_network(myko_network::Network::from_env()?)
            .build(),
    );
    // The permissions are attached, as in a service. The asks of the test
    // are the server's own and have no caller, so they change access through
    // the network itself.
    let storage = Arc::new(MemoryPermissionStorage::new());
    let permissions = Permissions::new(storage, CredentialScopeMode::LocalGrants);
    permissions.attach(Arc::new(server.ctx()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let follower = Arc::clone(&server);
    let (gone, test_gone) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("asks".to_owned())
        .spawn(move || {
            follow(&follower, &store);
            // The test is gone, and so is this program.
            gone.send(()).ok();
        })?;
    runtime.block_on(async {
        tokio::select! {
            result = server.run() => result,
            _ = test_gone => Ok(()),
        }
    })
}

/// The program: `--folder <path>` names the data folder.
pub fn run() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let mut args = std::env::args().skip(1);
    let (Some("--folder"), Some(folder)) = (args.next().as_deref(), args.next()) else {
        say(&json!({ "error": "use --folder <path>" }));
        return ExitCode::FAILURE;
    };
    match serve(PathBuf::from(folder)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say(&json!({ "error": error.to_string() }));
            ExitCode::FAILURE
        }
    }
}
