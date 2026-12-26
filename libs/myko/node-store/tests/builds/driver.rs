//! One build of a program that stores the fixture types. It takes a command
//! in each line it reads and answers each with one line of JSON.

use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
    sync::Arc,
    time::{Duration, SystemTime},
};

#[cfg(feature = "early")]
use fixture_early as _;
#[cfg(feature = "first")]
use fixture_first as _;
#[cfg(feature = "forms")]
use fixture_forms as _;
#[cfg(not(feature = "forms"))]
use fixture_notes as _;
#[cfg(feature = "mixed")]
use fixture_slips as _;
#[cfg(feature = "mixed")]
use fixture_stamps as _;
#[cfg(feature = "split")]
use fixture_tags as _;
#[cfg(not(feature = "forms"))]
use fixture_unread as _;
use myko::{
    command::{CommandContext, CommandHandler as _},
    common::to_value::ToValue as _,
    entities::undo::UndoTransaction,
    event::{MEvent, MEventType},
    prelude::EventPublishing as _,
    report::EntityTreeExport,
    request::RequestContext,
    server::DurableStore,
    stored,
    wire::QueryWindow,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_node_store::NodeStore;
use myko_server::MykoServer;
use serde_json::{Value, json};

struct Open {
    store: Arc<NodeStore>,
    server: MykoServer,
}

struct Allow;

impl Authorizer for Allow {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
}

/// A command of the one user there is, in the transaction `tx`.
fn command_of(server: &MykoServer, tx: &str) -> CommandContext {
    let identity = AuthenticatedIdentity {
        user_id: Some("ann".into()),
        principal: Principal {
            issuer: "test".into(),
            subject: "ann".into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now() + Duration::from_hours(1),
    };
    let request = RequestContext::from_client(tx.into(), "socket".into(), server.host_id)
        .with_auth(Some(AuthSession::new(identity, Arc::new(Allow))));
    CommandContext::new("Edit".into(), Arc::new(request), Arc::new(server.ctx()))
}

fn open(folder: &str) -> Result<(Open, Value), String> {
    let store = Arc::new(NodeStore::open(folder).map_err(|error| error.to_string())?);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store()?;
    server.establish_relations();
    let registry = &server.ctx().registry;
    let mut rows: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for ty in [
        "Plain", "Ranked", "Dropped", "Draft", "Page", "Tag", "Loose", "Early", "Mark",
        "Slip", "Badge", "Stamp", "Extra", "Same", "Typed", "Grown", "Timed", "First", "Second", "Late",
        "Measured", "Planned", "Filled",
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
    let opened = || open_store.as_ref().ok_or("no store is open");
    let store = || opened().map(|open| &open.store);
    let change = |source: String| {
        let mut event = MEvent::set_from_value(text("type"), command["row"].clone(), &source);
        if command["del"] == json!(true) {
            event.change_type = MEventType::DEL;
        }
        event
    };
    match text("do") {
        "open" => {
            let (opened, answer) = open(text("folder"))?;
            *open_store = Some(opened);
            Ok(answer)
        }
        // A write of nobody, as a store gets it.
        "set" => {
            let Open { store, server } = opened()?;
            let ty = text("type");
            let event = change(store.host_id().to_string());
            let is_del = event.change_type == MEventType::DEL;
            store
                .persister()
                .persist(event)
                .map_err(|error| error.message)?;
            let context = server.ctx();
            let rows = context.registry.get_or_create(ty);
            let id = command["row"]["id"].as_str().unwrap_or_default();
            if is_del {
                rows.remove(&id.into());
            } else if let Some(parse) = context.handler_registry.item_parser(ty) {
                let item = parse(command["row"].clone()).map_err(|error| error.to_string())?;
                rows.insert(item.id(), item);
            }
            Ok(Value::Null)
        }
        // A transaction of one write, by a user.
        "edit" => {
            let Open { store, server } = opened()?;
            let event = change(store.host_id().to_string());
            let context = command_of(server, text("tx"));
            let written = context
                .emit_event_batch(vec![event])
                .map_err(|error| error.message)?;
            Ok(json!(written))
        }
        "undo" => {
            let undo = UndoTransaction {
                transaction_id: text("tx").into(),
            };
            undo.execute(command_of(&opened()?.server, text("by")))
                .map(|_| Value::Null)
                .map_err(|error| error.message)
        }
        "offered" => {
            store()?.flush()?;
            let history = store()?.history().ok_or("no history")?;
            let page = history.user_transaction_page(&"ann".into(), None, 200)?;
            Ok(page.iter().map(|one| json!(one.transaction_id)).collect())
        }
        // The changes of one row that are in its history, and the rows of its
        // type as they were at a time.
        "history" => {
            store()?.flush()?;
            let history = store()?.history().ok_or("no history")?;
            let id = command["id"].as_str().unwrap_or_default();
            let window = QueryWindow {
                offset: 0,
                limit: 100,
            };
            let key = myko::server::HistoryEntityKey::new(text("type"), id);
            let page = history.entity_history_page(&key, &window)?;
            Ok(page.events.iter().map(|one| one.event.item.clone()).collect())
        }
        "replay" => {
            store()?.flush()?;
            let history = store()?.history().ok_or("no history")?;
            let context = opened()?.server.ctx();
            let then = history.replay_to_store(text("until"), &context.handler_registry)?;
            let rows = then.get(text("type"));
            let rows = rows.into_iter().flat_map(|all| all.snapshot());
            Ok(rows
                .map(|(id, item)| (id.to_string(), item.to_value()))
                .collect::<serde_json::Map<_, _>>()
                .into())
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
