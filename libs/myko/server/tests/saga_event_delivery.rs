use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use myko::{
    command::{CommandContext, CommandError},
    event::{MEvent, MEventType},
    myko_saga,
    saga::{SagaCommand, SagaContext, SagaHandler},
};
use myko_photo_fixtures::{Album, AlbumId};
use myko_server::{MykoServer, NullPersister};

static OBSERVED: LazyLock<(flume::Sender<String>, flume::Receiver<String>)> =
    LazyLock::new(|| flume::bounded(2));

struct RecordAlbum(String);

impl SagaCommand for RecordAlbum {
    fn execute_boxed(self: Box<Self>, _ctx: CommandContext) -> Result<(), CommandError> {
        OBSERVED
            .0
            .try_send(self.0)
            .map_err(|error| CommandError::new("saga-test", "RecordAlbum", error.to_string()))
    }

    fn command_name(&self) -> &'static str {
        "RecordAlbum"
    }
}

#[myko_saga]
struct AlbumSaga;

impl SagaHandler for AlbumSaga {
    type EventItem = Album;
    type Command = RecordAlbum;
    const EVENT_TYPE: MEventType = MEventType::SET;

    fn handle(item: Album, _event: MEvent, _ctx: Arc<SagaContext>) -> Option<Self::Command> {
        Some(RecordAlbum(item.title))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_saga_receives_prestart_and_running_updates()
-> Result<(), Box<dyn std::error::Error>> {
    let server = Arc::new(
        MykoServer::builder()
            .with_bind_addr(([127, 0, 0, 1], 0).into())
            .with_default_persister(Arc::new(NullPersister))
            .build(),
    );
    let ctx = server.ctx();
    let mut album = Album {
        id: AlbumId::from("observed-album"),
        title: "before-start".into(),
    };
    ctx.set(&album)?;
    let running = server.clone();
    let task = tokio::spawn(async move { running.run().await.map_err(|error| error.to_string()) });
    let first = tokio::time::timeout(Duration::from_secs(5), OBSERVED.1.recv_async()).await;
    let first = first??;
    if first != "before-start" {
        task.abort();
        return Err(format!("expected before-start saga event, got {first}").into());
    }
    album.title = "after-start".into();
    ctx.set(&album)?;
    let second = tokio::time::timeout(Duration::from_secs(5), OBSERVED.1.recv_async()).await;
    task.abort();
    let second = second??;
    if second != "after-start" {
        return Err(format!("expected after-start saga event, got {second}").into());
    }
    Ok(())
}
