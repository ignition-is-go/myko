//! Test only. The types that both programs of the two-server test know, and
//! the program itself: a server on a node store that joins the network the
//! environment names, and does what the test asks on its standard input.
//!
//! Each line that comes in is one ask as JSON, and each gets one line as its
//! answer. A row is written and read through the server's own context, as a
//! service inside the program does it.

use std::{
    io::{BufRead as _, Write as _},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::access::{GiveRootAccess, RemoveRootAccess},
    prelude::ToValue as _,
    server::MykoServerContext,
};
use myko_node_store::NodeStore;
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

mod note {
    use myko::prelude::*;

    use super::project::{ConnectProject, ConnectProjectId};

    /// A row under a project that both programs know.
    #[myko_item(shared(below = project_id))]
    pub struct ConnectNote {
        #[belongs_to(ConnectProject)]
        pub project_id: ConnectProjectId,
        pub text: String,
    }
}

mod file {
    use myko::prelude::*;

    use super::project::ConnectProjectId;

    /// A row that can sit below a project and is not removed with it. One
    /// that names no project stays at the server that made it.
    #[myko_item(shared(below = project_id))]
    pub struct ConnectFile {
        pub project_id: Option<ConnectProjectId>,
        pub name: String,
    }
}

mod secret {
    use myko::prelude::*;

    /// A row that never leaves the server.
    #[myko_item(local)]
    pub struct ConnectSecret {
        pub text: String,
    }
}

pub use file::*;
pub use note::*;
pub use project::*;
pub use secret::*;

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

fn access(ctx: &MykoServerContext, ask: &Value, give: bool) -> Result<Value, Failure> {
    let field = |field: &str| text(ask, field).map(ToOwned::to_owned);
    let item_type = ask.get("itemType").and_then(Value::as_str);
    let item_type = item_type.map(ToOwned::to_owned);
    let name = if give {
        "GiveRootAccess"
    } else {
        "RemoveRootAccess"
    };
    let command = CommandContext::new(
        name.into(),
        ctx.new_server_transaction(),
        Arc::new(ctx.clone()),
    );
    let done = if give {
        GiveRootAccess {
            root_type: field("rootType")?,
            root_id: field("rootId")?,
            to: field("to")?,
            write: ask.get("write").and_then(Value::as_bool).unwrap_or(false),
            item_type,
        }
        .execute(command)
    } else {
        RemoveRootAccess {
            root_type: field("rootType")?,
            root_id: field("rootId")?,
            to: field("to")?,
            item_type,
        }
        .execute(command)
    };
    done.map_err(|error| error.message)?;
    Ok(json!({}))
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
        "give" => access(&ctx, ask, true),
        "remove" => access(&ctx, ask, false),
        "health" => Ok(json!({ "health": server.network_health() })),
        "status" => Ok(json!({ "status": format!("{:?}", store.status()) })),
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
            Ok(ask) => {
                answer(server, store, &ask).unwrap_or_else(|why| json!({ "error": why.to_string() }))
            }
            Err(error) => json!({ "error": error.to_string() }),
        };
        say(&reply);
    }
}

fn serve(folder: PathBuf) -> Result<(), Failure> {
    let store = Arc::new(NodeStore::open(folder)?);
    let server = Arc::new(
        MykoServer::builder()
            .with_bind_addr(([127, 0, 0, 1], 0).into())
            .with_store(Arc::clone(&store) as Arc<dyn myko_server::DurableStore>)
            .with_network(myko_network::Network::from_env()?)
            .build(),
    );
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
