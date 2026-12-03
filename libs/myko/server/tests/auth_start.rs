//! Authentication handed to the builder with `with_auth` starts with the
//! server: after replay, before the application's `after_init`, and a failure
//! stops startup before the listener opens.

use std::sync::{Arc, Mutex};

use myko::{event::MEvent, server::PersistError};
use myko_server::{BlackholePersister, MykoServer, MykoServerAuth, MykoServerContext, Persister};

type Log = Arc<Mutex<Vec<String>>>;

fn push(log: &Log, entry: String) {
    log.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(entry);
}

fn entries(log: &Log) -> Vec<String> {
    log.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

struct RecordingAuth {
    log: Log,
    fail: bool,
}

impl MykoServerAuth for RecordingAuth {
    fn provider(&self) -> Option<Arc<myko_auth::MykoAuthProvider>> {
        None
    }

    fn start(
        self: Box<Self>,
        context: MykoServerContext,
    ) -> Result<Box<dyn std::any::Any + Send + Sync>, Box<dyn std::error::Error + Send + Sync>>
    {
        let durable = context.persists_durably("Kept");
        let dropped = context.persists_durably("Dropped");
        push(&self.log, format!("auth kept={durable} dropped={dropped}"));
        if self.fail {
            return Err("auth refused to start".into());
        }
        Ok(Box::new(()))
    }
}

struct Durable;
impl Persister for Durable {
    fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
        Ok(())
    }
}

fn server(log: &Log, fail: bool) -> MykoServer {
    let app_log = log.clone();
    MykoServer::builder()
        .with_bind_addr(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .with_persister_override("Kept", Arc::new(Durable))
        .with_persister_override("Dropped", Arc::new(BlackholePersister))
        .with_auth(RecordingAuth {
            log: log.clone(),
            fail,
        })
        .try_after_init(move |_| {
            push(&app_log, "app".into());
            Err("stop before listening".into())
        })
        .build()
}

#[tokio::test]
async fn auth_starts_before_the_application_hook() {
    let log = Log::default();
    let result = server(&log, false).run().await;
    assert_eq!(
        result.err().map(|error| error.to_string()).as_deref(),
        Some("stop before listening")
    );
    assert_eq!(entries(&log), ["auth kept=true dropped=false", "app"]);
}

#[tokio::test]
async fn auth_failure_stops_startup() {
    let log = Log::default();
    let result = server(&log, true).run().await;
    assert_eq!(
        result.err().map(|error| error.to_string()).as_deref(),
        Some("auth refused to start")
    );
    assert_eq!(entries(&log), ["auth kept=true dropped=false"]);
}
