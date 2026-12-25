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

pub struct Caller(MykoClient);

impl Caller {
    pub fn connect(address: SocketAddr) -> Self {
        let deadline = Instant::now() + LIMIT;
        while TcpStream::connect(address).is_err() {
            assert!(Instant::now() < deadline, "the server did not listen");
            std::thread::sleep(Duration::from_millis(5));
        }
        let client = MykoClient::new_with_auto_reconnect(false);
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
        let answer = self.0.send_command::<_, serde_json::Value>(command);
        move |limit| {
            let deadline = Instant::now() + limit;
            loop {
                if let Some(answer) = answer.get() {
                    return Some(answer.map(drop));
                }
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}
