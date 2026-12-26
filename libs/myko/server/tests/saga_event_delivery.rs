use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use myko::{
    command::{CommandContext, CommandError},
    entities::demo::{DemoStatus, DemoStatusId},
    event::{MEvent, MEventType},
    myko_saga,
    saga::{SagaCommand, SagaContext, SagaHandler},
};
use myko_server::{MykoServer, NullPersister};

static OBSERVED: LazyLock<(flume::Sender<String>, flume::Receiver<String>)> =
    LazyLock::new(|| flume::bounded(2));

struct RecordStatus(String);

impl SagaCommand for RecordStatus {
    fn execute_boxed(self: Box<Self>, _ctx: CommandContext) -> Result<(), CommandError> {
        OBSERVED
            .0
            .try_send(self.0)
            .map_err(|error| CommandError::new("saga-test", "RecordStatus", error.to_string()))
    }

    fn command_name(&self) -> &'static str {
        "RecordStatus"
    }
}

#[myko_saga]
struct StatusSaga;

impl SagaHandler for StatusSaga {
    type EventItem = DemoStatus;
    type Command = RecordStatus;
    const EVENT_TYPE: MEventType = MEventType::SET;

    fn handle(item: DemoStatus, _event: MEvent, _ctx: Arc<SagaContext>) -> Option<Self::Command> {
        Some(RecordStatus(item.name))
    }
}

static FROM_PEERS: LazyLock<(flume::Sender<String>, flume::Receiver<String>)> =
    LazyLock::new(flume::unbounded);

struct RecordFromPeer(String);

impl SagaCommand for RecordFromPeer {
    fn execute_boxed(self: Box<Self>, _ctx: CommandContext) -> Result<(), CommandError> {
        FROM_PEERS
            .0
            .try_send(self.0)
            .map_err(|error| CommandError::new("saga-test", "RecordFromPeer", error.to_string()))
    }

    fn command_name(&self) -> &'static str {
        "RecordFromPeer"
    }
}

/// Asks for rows of other nodes too.
#[myko_saga]
struct PeerStatusSaga;

impl SagaHandler for PeerStatusSaga {
    type EventItem = DemoStatus;
    type Command = RecordFromPeer;
    const EVENT_TYPE: MEventType = MEventType::SET;
    const PEER_ROWS: bool = true;

    fn handle(item: DemoStatus, _event: MEvent, _ctx: Arc<SagaContext>) -> Option<Self::Command> {
        Some(RecordFromPeer(item.name))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sagas_receive_prestart_and_running_updates_and_those_of_peers_when_they_ask()
-> Result<(), Box<dyn std::error::Error>> {
    let server = Arc::new(
        MykoServer::builder()
            .with_bind_addr(([127, 0, 0, 1], 0).into())
            .with_default_persister(Arc::new(NullPersister))
            .build(),
    );
    let ctx = server.ctx();
    let mut status = DemoStatus {
        id: DemoStatusId::from("observed-status"),
        name: "before-start".into(),
        color: String::new(),
        emoji: String::new(),
    };
    ctx.set(&status)?;
    let running = server.clone();
    let task = tokio::spawn(async move { running.run().await.map_err(|error| error.to_string()) });
    let first = tokio::time::timeout(Duration::from_secs(5), OBSERVED.1.recv_async()).await;
    let first = first??;
    if first != "before-start" {
        task.abort();
        return Err(format!("expected before-start saga event, got {first}").into());
    }
    status.name = "from-a-peer".into();
    let row = MEvent::from_item(&status, MEventType::SET, "another-node");
    ctx.peer_rows().show(&[row], |_, _| false)?;
    // The other saga gets the local writes on both sides of it and not this.
    status.name = "after-start".into();
    ctx.set(&status)?;
    let second = tokio::time::timeout(Duration::from_secs(5), OBSERVED.1.recv_async()).await;
    let mut from_peers = Vec::new();
    for _ in 0..3 {
        let next = tokio::time::timeout(Duration::from_secs(5), FROM_PEERS.1.recv_async()).await;
        from_peers.push(next??);
    }
    task.abort();
    if from_peers != ["before-start", "from-a-peer", "after-start"] {
        return Err(format!("the saga that asks for peers got {from_peers:?}").into());
    }
    let second = second??;
    if second != "after-start" {
        return Err(format!("expected after-start saga event, got {second}").into());
    }
    Ok(())
}
