//! A client that calls commands over a connection.
#![allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]

use std::{
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use myko::{
    client::{ConnectionStatus, MykoClient},
    command::CommandId,
    hyphae::Gettable as _,
};

use super::held::LIMIT;

/// Waits for an answer, and gives it once it is there.
pub type Answer = Box<dyn Fn(Duration) -> Option<Result<serde_json::Value, String>>>;

pub struct Caller(MykoClient);

impl Caller {
    pub fn connect(address: SocketAddr) -> Self {
        Self::connect_as(address, None)
    }

    pub fn connect_as(address: SocketAddr, token: Option<&str>) -> Self {
        let deadline = Instant::now() + LIMIT;
        while TcpStream::connect(address).is_err() {
            assert!(Instant::now() < deadline, "the server did not listen");
            std::thread::sleep(Duration::from_millis(5));
        }
        let client = MykoClient::new_with_auto_reconnect(false);
        if let Some(token) = token {
            client.set_bearer_token(token.to_owned()).unwrap();
        }
        client.set_address(Some(format!("ws://{address}/myko")));
        while !matches!(
            client.connection_status_sync(),
            ConnectionStatus::Connected(_)
        ) {
            assert!(Instant::now() < deadline, "a client did not connect");
            std::thread::sleep(Duration::from_millis(5));
        }
        Self(client)
    }

    pub fn call<C>(&self, command: &C) -> impl Fn(Duration) -> Option<Result<(), String>> + use<C>
    where
        C: serde::Serialize + Clone + CommandId,
    {
        let answer = self.ask(command);
        move |limit| answer(limit).map(|answer| answer.map(drop))
    }

    /// As [`Self::call`], with what the command returned.
    pub fn ask<C>(&self, command: &C) -> Answer
    where
        C: serde::Serialize + Clone + CommandId,
    {
        let answer = self.0.send_command::<_, serde_json::Value>(command);
        Box::new(move |limit| {
            let deadline = Instant::now() + limit;
            loop {
                if let Some(answer) = answer.get() {
                    return Some(answer);
                }
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    }
}
