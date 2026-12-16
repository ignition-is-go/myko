//! A list watch turns `ready` only once its rows hold the snapshot `ready`
//! announces, even while another thread holds the process-wide reactive tick.
//!
//! Each test hands a watch its first response while a second thread keeps a
//! batch open, so every write the response makes is queued. Closing that batch
//! drains the queue, and a subscriber on `ready` records the rows it can read
//! at that moment.
#![allow(clippy::panic)]

use std::sync::{Arc, Barrier, Mutex, PoisonError};

use hyphae::{Cell, CellImmutable, CellValue, Gettable, Signal, Watchable};
use serde_json::{Value, json};

use super::{MykoClient, dispatch_query_response};
use crate::{
    entities::client::GetAllClients,
    wire::{QueryWindow, WrappedQuery, WrappedView},
};

fn only_subscription(client: &MykoClient) -> Arc<str> {
    let txs: Vec<Arc<str>> = client
        .inner
        .query_handlers
        .iter()
        .map(|entry| Arc::clone(entry.key()))
        .collect();
    let [tx] = txs.as_slice() else {
        panic!(
            "expected one registered response handler, found {}",
            txs.len()
        );
    };
    Arc::clone(tx)
}

/// Deliver `response` to the client's only subscription while another thread
/// holds a batch open, and return how many rows `rows` held each time `ready`
/// turned true.
fn rows_seen_when_ready<T: CellValue>(
    client: &MykoClient,
    rows: &Cell<Vec<T>, CellImmutable>,
    ready: &Cell<bool, CellImmutable>,
    response: impl FnOnce(&str) -> Value,
) -> Vec<usize> {
    let tx = only_subscription(client);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let rows_at_ready = rows.clone();
    let guard = ready.subscribe(move |signal| {
        if let Signal::Value(ready) = signal
            && **ready
        {
            observed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(rows_at_ready.get().len());
        }
    });

    let opened = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let busy = {
        let opened = Arc::clone(&opened);
        let release = Arc::clone(&release);
        std::thread::spawn(move || {
            hyphae::batch(|| {
                opened.wait();
                release.wait();
            });
        })
    };
    opened.wait();
    dispatch_query_response(&client.inner.query_handlers, &tx, response(&tx));
    release.wait();
    assert!(busy.join().is_ok(), "the thread holding the batch panicked");
    drop(guard);

    seen.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn client_row(id: &str) -> Value {
    json!({
        "item": {"id": id, "serverId": "server-1", "address": null, "windback": null},
        "itemType": "client"
    })
}

fn first_response(tx: &str, upserts: &Value) -> Value {
    json!({"tx": tx, "sequence": 0, "deletes": [], "upserts": upserts})
}

#[test]
fn query_watch_is_ready_only_with_its_snapshot() {
    let client = MykoClient::new_with_auto_reconnect(false);
    let watch = client.watch_query_state(GetAllClients {});
    let seen = rows_seen_when_ready(&client, watch.items(), watch.ready(), |tx| {
        first_response(tx, &json!([client_row("client-a")]))
    });
    assert_eq!(seen, vec![1]);
}

#[test]
fn raw_query_watch_is_ready_only_with_its_snapshot() {
    let client = MykoClient::new_with_auto_reconnect(false);
    let watch = client.watch_query_raw_state(WrappedQuery {
        query: json!({}),
        query_id: "RegressionQuery".into(),
        query_item_type: "RegressionItem".into(),
        window: None,
    });
    let seen = rows_seen_when_ready(&client, watch.items(), watch.ready(), |tx| {
        first_response(tx, &json!([client_row("client-a")]))
    });
    assert_eq!(seen, vec![1]);
}

#[test]
fn raw_view_watch_is_ready_only_with_its_snapshot() {
    let client = MykoClient::new_with_auto_reconnect(false);
    let watch = client.watch_view_raw_state(WrappedView {
        view: json!({}),
        view_id: "RegressionView".into(),
        view_item_type: "RegressionItem".into(),
        window: None,
        sample_rate: None,
    });
    let seen = rows_seen_when_ready(&client, watch.items(), watch.ready(), |tx| {
        first_response(tx, &json!([client_row("client-a")]))
    });
    assert_eq!(seen, vec![1]);
}

#[cfg(feature = "demo")]
#[test]
fn view_watch_is_ready_only_with_its_snapshot() {
    let client = MykoClient::new_with_auto_reconnect(false);
    let watch = client.watch_view_state(crate::entities::demo::GetDemoTasksWithStatus {});
    let seen = rows_seen_when_ready(&client, watch.items(), watch.ready(), |tx| {
        first_response(
            tx,
            &json!([{
                "item": {
                    "id": "task-a",
                    "title": "Task",
                    "completed": false,
                    "statusId": "status-a",
                    "statusName": "Open",
                    "statusColor": "green",
                    "statusEmoji": "o"
                },
                "itemType": "DemoTaskWithStatus"
            }]),
        )
    });
    assert_eq!(seen, vec![1]);
}

#[test]
fn windowed_query_watch_is_ready_only_with_its_page() {
    let client = MykoClient::new_with_auto_reconnect(false);
    let watch = client.watch_query_windowed(
        GetAllClients {},
        QueryWindow {
            offset: 0,
            limit: 1,
        },
    );
    let seen = rows_seen_when_ready(&client, watch.items(), watch.ready(), |tx| {
        json!({
            "tx": tx,
            "sequence": 0,
            "deletes": [],
            "upserts": [client_row("client-a")],
            "changes": [{
                "kind": "windowOrder",
                "ids": ["client-a"],
                "total_count": 1,
                "window": {"offset": 0, "limit": 1}
            }],
            "totalCount": 1,
            "window": {"offset": 0, "limit": 1}
        })
    });
    assert_eq!(seen, vec![1]);
}
