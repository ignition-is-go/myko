//! Causal undo on a real `PostgreSQL`.
use myko::server::{HistoryReplayProvider, Persister};
pub use myko::*;
use myko_server::postgres::{
    PostgresConfig, PostgresHistoryReplayProvider, PostgresProducer, PostgresProducerHandle,
};
use std::sync::Arc;

mod undo_cases;

struct Postgres {
    host: uuid::Uuid,
    backend: Arc<PostgresProducerHandle>,
    provider: Arc<PostgresHistoryReplayProvider>,
}

impl undo_cases::Store for Postgres {
    fn host(&self) -> uuid::Uuid {
        self.host
    }
    fn persister(&self) -> Arc<dyn Persister> {
        self.backend.clone()
    }
    fn history(&self) -> Arc<dyn HistoryReplayProvider> {
        self.provider.clone()
    }
    fn restart(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

fn open_store() -> anyhow::Result<Box<dyn undo_cases::Store>> {
    let table = format!("undo_{}", uuid::Uuid::new_v4().simple());
    let config = PostgresConfig {
        url: std::env::var("MYKO_HISTORY_TEST_URL")?,
        channel: table.clone(),
        table,
    };
    let host = uuid::Uuid::new_v4();
    let producer = PostgresProducer::new(&config, host).map_err(anyhow::Error::msg)?;
    // An empty barrier also ensures the background producer has initialized its schema.
    let backend = Arc::new(producer.handle());
    backend.flush().map_err(anyhow::Error::msg)?;
    let provider = Arc::new(PostgresHistoryReplayProvider::new(config));
    Ok(Box::new(Postgres {
        host,
        backend,
        provider,
    }))
}

macro_rules! run {
    ($($case:ident)*) => {$(
        #[test]
        #[ignore = "requires an isolated MYKO_HISTORY_TEST_URL database"]
        fn $case() -> anyhow::Result<()> {
            undo_cases::$case()
        }
    )*};
}
for_each_undo_case!(run);
