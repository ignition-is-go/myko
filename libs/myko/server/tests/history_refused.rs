//! Whoever asks for the history of a row hears that there is none to give.
#![allow(clippy::panic_in_result_fn)]

use std::{sync::Arc, time::Duration};

use futures_util::{SinkExt as _, StreamExt as _};
use myko::wire::MykoMessage;
use myko_server::{MykoServer, router::route_connection};
use serde_json::json;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::tungstenite::Message;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[test]
fn a_request_for_a_history_that_is_not_there_gets_an_error() -> TestResult {
    let runtime = tokio::runtime::Runtime::new()?;
    let asked = runtime.block_on(ask());
    // A connection that is cut off can leave a thread that still ends.
    runtime.shutdown_background();
    asked
}

async fn ask() -> TestResult {
    let server = Arc::new(MykoServer::builder().build());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let serving = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let (ctx, info) = (Arc::new(server.ctx()), server.server_info());
            tokio::spawn(async move { route_connection(stream, peer, ctx, info).await });
        }
    });
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/myko")).await?;
    let window = json!({"offset": 0, "limit": 10});
    let asks = [
        (
            "windowed",
            json!({"itemType": "Server", "itemId": "a", "tx": "windowed"}),
            window.clone(),
        ),
        (
            "all",
            json!({"itemType": "Server", "itemId": "a", "tx": "all"}),
            json!(null),
        ),
        (
            "unreadable",
            json!({"itemType": 7, "tx": "unreadable"}),
            window,
        ),
    ];
    for (tx, query, window) in asks {
        let message = json!({
            "event": "ws:m:query",
            "data": {
                "query": query,
                "queryId": "EntityHistory",
                "queryItemType": "HistoryEvent",
                "window": window,
            },
        });
        socket
            .send(Message::Text(message.to_string().into()))
            .await?;
        let error = loop {
            let frame = timeout(Duration::from_secs(20), socket.next())
                .await
                .map_err(|_| format!("{tx}: no answer"))?
                .ok_or("the socket closed")??;
            let Message::Text(text) = frame else {
                continue;
            };
            if let MykoMessage::QueryError(error) = serde_json::from_str(&text)? {
                break error;
            }
        };
        assert_eq!(&*error.tx, tx);
        assert!(!error.message.is_empty());
    }
    let message = json!({
        "event": "ws:m:report",
        "data": {"report": {"clientId": 7, "tx": "report"}, "reportId": "ClientStatus"},
    });
    socket
        .send(Message::Text(message.to_string().into()))
        .await?;
    let error = loop {
        let frame = timeout(Duration::from_secs(20), socket.next())
            .await
            .map_err(|_| "report: no answer")?
            .ok_or("the socket closed")??;
        let Message::Text(text) = frame else {
            continue;
        };
        if let MykoMessage::ReportError(error) = serde_json::from_str(&text)? {
            break error;
        }
    };
    assert_eq!(&*error.tx, "report");
    serving.abort();
    Ok(())
}
