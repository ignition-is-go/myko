//! A server that starts from a durable store, with no Postgres.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use myko::{
    entities::server::{Server, ServerId},
    wire::{MEvent, MEventType},
};
use myko_server::{DurableStore, LogLoad, MykoServer, PersistError, Persister};
use uuid::Uuid;

/// Keeps what it is asked to persist, and holds one row from an earlier run.
struct Kept {
    host_id: Uuid,
    held: Vec<MEvent>,
    written: Arc<Written>,
}

#[derive(Default)]
struct Written(Mutex<Vec<MEvent>>);

impl Persister for Written {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

impl DurableStore for Kept {
    fn persister(&self) -> Arc<dyn Persister> {
        self.written.clone()
    }

    fn host_id(&self) -> Uuid {
        self.host_id
    }

    fn load(&self, load: &mut LogLoad) -> Result<(), String> {
        for event in &self.held {
            load.push(event);
        }
        Ok(())
    }
}

fn row(id: &str) -> Server {
    Server {
        id: id.into(),
        version: "1".into(),
        address: "127.0.0.1".into(),
        port: 1,
        started_at: "2026-01-01T00:00:00Z".into(),
    }
}

fn store() -> Arc<Kept> {
    Arc::new(Kept {
        host_id: Uuid::from_u128(7),
        held: vec![MEvent::from_item(&row("held"), MEventType::SET, "tx-0")],
        written: Arc::default(),
    })
}

fn holds(server: &MykoServer, id: &str) -> bool {
    server
        .ctx()
        .entity_snapshot::<Server>(&ServerId::from(Arc::<str>::from(id)))
        .is_some()
}

#[test]
fn a_server_on_a_store_is_ready_once_it_has_loaded_the_stores_rows() {
    let store = store();
    let server = MykoServer::builder().with_store(store.clone()).build();

    assert_eq!(server.host_id, store.host_id);
    assert!(server.postgres_producer.is_none());
    assert!(!server.is_ready());
    assert!(!holds(&server, "held"));

    server.load_store().unwrap();
    assert!(server.is_ready());
    assert!(holds(&server, "held"));

    server.ctx().set(&row("new")).unwrap();
    let written = store.written.0.lock().unwrap();
    assert_eq!(written.len(), 1, "a loaded row is not written again");
    assert_eq!(
        written.first().and_then(|event| event.item.get("id")),
        Some(&"new".into())
    );
    drop(written);

    // A second load changes nothing.
    server.load_store().unwrap();
    assert_eq!(store.written.0.lock().unwrap().len(), 1);
}

#[test]
fn a_store_beside_what_it_replaces_is_refused() {
    let server = MykoServer::builder()
        .with_store(store())
        .with_host_id(Uuid::from_u128(9))
        .with_default_persister(Arc::new(Written::default()))
        .build();
    let refused = server.load_store().unwrap_err();
    assert!(
        refused.contains("with_store replaces with_default_persister and with_host_id"),
        "{refused}"
    );
    assert!(!server.is_ready());
}

#[tokio::test]
async fn a_saga_cursor_on_a_store_is_refused_at_startup() {
    let server = MykoServer::builder()
        .with_bind_addr(([127, 0, 0, 1], 0).into())
        .with_store(store())
        .with_saga_cursor("a-service")
        .build();
    let refused = server.run().await.unwrap_err().to_string();
    assert!(
        refused.contains("A store keeps no saga cursor yet"),
        "{refused}"
    );
}
