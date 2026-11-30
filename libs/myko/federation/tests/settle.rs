//! A settled node has shown its writes to everything that watches its rows.
//!
//! These tests hold hyphae's process-wide tick or a node's publishing turn
//! from a second thread, so they live in a test binary of their own and run
//! one at a time.

// Assertions report what the subscriber was told; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::{
    error::Error,
    sync::{Arc, Mutex, MutexGuard, mpsc},
};

use myko_federation::{entry::EntityRef, *};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

const PHOTO: TypeName = TypeName::new("photos::Photo");

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Photo {
    caption: String,
}

fn writing_a_photo(id: &str, caption: &str) -> Result<Vec<EntryDraft>, serde_json::Error> {
    Ok(vec![EntryDraft {
        subject: Subject::Entity(EntityRef::new(PHOTO, id)),
        change: Change::Set {
            payload: Payload::new(serde_json::to_vec(&Photo {
                caption: caption.to_owned(),
            })?),
        },
    }])
}

fn commit(
    backend: &InMemoryBackend,
    command: u128,
    entries: Vec<EntryDraft>,
) -> Result<(), NodeError> {
    let principal = PrincipalId::new("test:settle");
    let request = CommandRequest {
        id: CommandId::from_uuid(Uuid::from_u128(command)),
        service_id: ServiceId::new("settle"),
        scope_id: ScopeId::new("settle/fixture:1"),
        principal_id: principal.clone(),
        authority: AuthorityPresentation::direct_node(principal),
        resource_claims: Vec::new(),
        application_capabilities: Vec::new(),
        arguments_digest: None,
        command_type: "settle.fixture".to_owned(),
        payload: Vec::new(),
    };
    backend.admit(request.clone())?;
    backend.commit(
        request.id,
        ChangeBatch {
            id: BatchId::new(),
            command_id: request.id,
            service_id: request.service_id,
            scope_id: request.scope_id,
            causal_parents: Vec::new(),
            changes: Vec::new(),
            entries,
        },
        Vec::new(),
    )?;
    Ok(())
}

/// A node over a backend the test also writes to directly, as a command does.
fn node_and_backend() -> (NodeHandle, Arc<InMemoryBackend>) {
    let backend = Arc::new(InMemoryBackend::new(NodeId::from_uuid(Uuid::from_u128(1))));
    let shared: Arc<dyn NodeBackend> = backend.clone();
    (NodeHandle::with_backend(shared), backend)
}

fn inserted(diff: &hyphae::MapDiff<Arc<str>, Arc<Photo>>, into: &mut Vec<String>) {
    match diff {
        hyphae::MapDiff::Insert { key, .. } => into.push(key.to_string()),
        hyphae::MapDiff::Batch { changes } => {
            for change in changes {
                inserted(change, into);
            }
        }
        hyphae::MapDiff::Initial { .. }
        | hyphae::MapDiff::Update { .. }
        | hyphae::MapDiff::Remove { .. } => {}
    }
}

/// While any thread has a hyphae batch open, a write made outside one is
/// queued for that thread to deliver, so it returns before its subscribers
/// ran. A settled node has delivered it.
#[test]
fn a_settled_node_has_told_row_subscribers_while_another_thread_holds_a_batch() -> TestResult {
    let _alone = alone();
    let (writer, backend) = node_and_backend();
    let photos = backend.entity_rows::<Photo>(&PHOTO)?;
    let told = Arc::new(Mutex::new(Vec::new()));
    let telling = Arc::clone(&told);
    let _watching = photos.subscribe_diffs(move |diff| {
        if let Ok(mut told) = telling.lock() {
            inserted(diff, &mut told);
        }
    });

    let (opened, is_open) = mpsc::channel();
    let (close, closed) = mpsc::channel::<()>();
    let batching = std::thread::spawn(move || {
        hyphae::batch(|| {
            let _sent = opened.send(());
            let _closed = closed.recv();
        });
    });
    is_open.recv()?;
    commit(&backend, 1, writing_a_photo("p", "beach")?)?;
    writer.settle();
    let told_by_then = told.lock().map_err(|error| error.to_string())?.clone();
    drop(close);
    batching
        .join()
        .map_err(|_| "the batching thread panicked")?;

    assert_eq!(
        told_by_then,
        ["p"],
        "the subscriber was told before the other thread's batch closed"
    );
    Ok(())
}

/// A write made while another thread is publishing is left to that thread,
/// so it returns before its rows moved. A settled node has waited for them.
#[test]
fn a_settled_node_has_told_row_subscribers_of_a_write_another_thread_published() -> TestResult {
    let _alone = alone();
    let (writer, backend) = node_and_backend();
    let photos = backend.entity_rows::<Photo>(&PHOTO)?;
    let told = Arc::new(Mutex::new(Vec::new()));
    let telling = Arc::clone(&told);
    let (entered, is_inside) = mpsc::channel();
    let (leave, may_leave) = mpsc::channel::<()>();
    let may_leave = Mutex::new(may_leave);
    let _watching = photos.subscribe_diffs(move |diff| {
        let mut now = Vec::new();
        inserted(diff, &mut now);
        // NOTE(ts): the first write's publisher stays inside this
        // notification until the second writer lets it go.
        if now == ["first"] {
            let _sent = entered.send(());
            if let Ok(may_leave) = may_leave.lock() {
                let _left = may_leave.recv();
            }
        }
        if let Ok(mut told) = telling.lock() {
            told.extend(now);
        }
    });

    let publishing = Arc::clone(&backend);
    let publisher = std::thread::spawn(move || -> Result<(), String> {
        let first = writing_a_photo("first", "beach").map_err(|error| error.to_string())?;
        commit(&publishing, 1, first).map_err(|error| error.to_string())
    });
    is_inside.recv()?;
    commit(&backend, 2, writing_a_photo("second", "dunes")?)?;
    drop(leave);
    writer.settle();
    let told_by_then = told.lock().map_err(|error| error.to_string())?.clone();
    publisher
        .join()
        .map_err(|_| "the publishing thread panicked")??;

    assert_eq!(
        told_by_then,
        ["first", "second"],
        "the second write was left to the first writer, and settling waited for it"
    );
    Ok(())
}
