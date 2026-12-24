//! One build of a program that stores the fixture types. It takes a command
//! in each line it reads and answers each with one line of JSON.

use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
    sync::Arc,
};

#[cfg(feature = "early")]
use fixture_early as _;
#[cfg(not(feature = "split"))]
use fixture_first as _;
use fixture_notes as _;
#[cfg(feature = "split")]
use fixture_tags as _;
use fixture_unread as _;
use myko::{
    common::to_value::ToValue as _, event::MEvent, report::EntityTreeExport, server::DurableStore,
    stored,
};
use myko_node_store::NodeStore;
use myko_server::MykoServer;
use serde_json::{Value, json};

struct Open {
    store: Arc<NodeStore>,
    server: MykoServer,
}

fn open(folder: &str) -> Result<(Open, Value), String> {
    let store = Arc::new(NodeStore::open(folder).map_err(|error| error.to_string())?);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store()?;
    let registry = &server.ctx().registry;
    let mut rows: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for ty in [
        "Plain", "Ranked", "Dropped", "Draft", "Page", "Tag", "Loose", "Early", "Mark",
    ] {
        for (id, item) in registry.get(ty).into_iter().flat_map(|all| all.snapshot()) {
            rows.entry(ty.to_owned())
                .or_default()
                .insert(id.to_string(), item.to_value());
        }
    }
    let status = store.status();
    let answer = json!({
        "rows": rows,
        "held": status.held,
        "unregistered": status.unregistered,
        "undecodable": status.undecodable,
        "health": format!("{:?}", store.persister().health().trouble()),
    });
    Ok((Open { store, server }, answer))
}

fn answer(open_store: &mut Option<Open>, line: &str) -> Result<Value, String> {
    let command: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
    let text = |name: &str| command[name].as_str().unwrap_or_default();
    let store = || {
        open_store
            .as_ref()
            .map(|open| &open.store)
            .ok_or("no store is open")
    };
    match text("do") {
        "open" => {
            let (opened, answer) = open(text("folder"))?;
            *open_store = Some(opened);
            Ok(answer)
        }
        "set" | "del" => {
            let source = store()?.host_id().to_string();
            let mut event = MEvent::set_from_value(text("type"), command["row"].clone(), &source);
            if text("do") == "del" {
                event.change_type = myko::event::MEventType::DEL;
            }
            store()?
                .persister()
                .persist(event)
                .map_err(|error| error.message)?;
            Ok(Value::Null)
        }
        "flush" => store()?.flush().map(|()| Value::Null),
        "close" => {
            let Some(Open { store, server }) = open_store.take() else {
                return Err("no store is open".to_owned());
            };
            drop(server);
            store.close().map(|()| Value::Null)
        }
        "check" => stored::check_crate(text("package"), text("folder")).map(|()| Value::Null),
        "read" => {
            let export: EntityTreeExport = serde_json::from_value(command["export"].clone())
                .map_err(|error| error.to_string())?;
            export.read().map(|entities| json!(entities))
        }
        "problems" => Ok(json!(stored::problems())),
        other => Err(format!("no such command: {other}")),
    }
}

fn main() {
    let mut open_store = None;
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let answer = match answer(&mut open_store, &line) {
            Ok(value) => json!({ "ok": value }),
            Err(error) => json!({ "error": error }),
        };
        if writeln!(out, "{answer}")
            .and_then(|()| out.flush())
            .is_err()
        {
            return;
        }
    }
}
