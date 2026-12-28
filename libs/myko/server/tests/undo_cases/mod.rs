//! Acceptance tests for authenticated causal undo, on any store.
//!
//! A test file for one store includes this module, defines `open_store`, and
//! runs every case that [`for_each_undo_case`] names. The cases know nothing
//! of the store below the two traits.
use myko::{
    command::CommandContext,
    entities::{
        framework_reports::EventsForTransaction,
        undo::{
            GetUndoTransactions, TransactionUndo, UndoLastTransaction, UndoTransaction,
            UndoTransactions,
        },
    },
    prelude::*,
    request::RequestContext,
    server::{
        HandlerRegistry, HistoryReplayProvider, MykoServerContext, MykoServerRuntime, Persister,
        PersisterRouter, RelationshipManager, persister::BlackholePersister,
    },
    store::StoreRegistry,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

mod partitions;
pub use partitions::*;

mod scene {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct UndoScene {
        pub name: String,
    }
}
pub use scene::*;

mod node {
    use super::{UndoScene, UndoSceneId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoNode {
        #[belongs_to(UndoScene)]
        pub scene_id: UndoSceneId,
        pub name: String,
    }
}
pub use node::*;

mod position {
    use super::{UndoNode, UndoNodeId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoPosition {
        #[ensure_for(UndoNode)]
        pub node_id: UndoNodeId,
        #[serde(default)]
        pub x: Option<f64>,
    }
}
pub use position::*;

mod value {
    use super::{UndoNode, UndoNodeId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoValue {
        #[belongs_to(UndoNode)]
        pub node_id: UndoNodeId,
        pub value: String,
    }
}
pub use value::*;

struct Allow;
impl Authorizer for Allow {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
}
fn session(user: &str) -> AuthSession {
    AuthSession::new(
        AuthenticatedIdentity {
            user_id: Some(format!("profile:{user}").into()),
            principal: Principal {
                issuer: "trusted-test-provider".into(),
                subject: user.into(),
                kind: PrincipalKind::User,
            },
            client_id: None,
            scopes: vec![],
            delegation: vec![],
            claims: serde_json::Value::Null,
            expires_at: SystemTime::now()
                .checked_add(Duration::from_hours(1))
                .unwrap_or(SystemTime::UNIX_EPOCH),
        },
        Arc::new(Allow),
    )
}

/// A store under test, as a server sees it.
pub trait Store {
    fn host(&self) -> uuid::Uuid;
    fn persister(&self) -> Arc<dyn Persister>;
    fn history(&self) -> Arc<dyn HistoryReplayProvider>;
    /// Ends the process that uses the store and starts another, as far as
    /// the store can tell.
    fn restart(&mut self) -> anyhow::Result<()>;
}

struct Fixture {
    backend: Arc<dyn Persister>,
    provider: Arc<dyn HistoryReplayProvider>,
    server: Arc<MykoServerContext>,
    store: Box<dyn Store>,
}
impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let store = crate::open_store()?;
        let backend = store.persister();
        let provider = store.history();
        let server = Self::server(
            store.host(),
            Arc::new(StoreRegistry::new()),
            backend.clone(),
            provider.clone(),
            None,
        );
        Ok(Self {
            backend,
            provider,
            server,
            store,
        })
    }
    fn server(
        host: uuid::Uuid,
        registry: Arc<StoreRegistry>,
        backend: Arc<dyn Persister>,
        provider: Arc<dyn HistoryReplayProvider>,
        event_sink: Option<flume::Sender<myko::server::SagaEvent>>,
    ) -> Arc<MykoServerContext> {
        let mut router = PersisterRouter::default();
        router.set_default(Some(backend));
        for kind in ["UndoGauge", "UndoGlance"] {
            router.set_override(kind, Arc::new(BlackholePersister));
        }
        Arc::new(MykoServerContext::new(
            host,
            registry,
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(router),
            Arc::new(myko::search::SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink,
                history_replay: Some(provider),
            },
        ))
    }
    fn context(&self, user: &str, tx: &str) -> CommandContext {
        let req = RequestContext::from_client(
            tx.into(),
            format!("socket:{user}").into(),
            self.server.host_id,
        )
        .with_auth(Some(session(user)));
        CommandContext::new("SceneEdit".into(), Arc::new(req), self.server.clone())
    }
    fn seed(&self) -> anyhow::Result<()> {
        self.server.set(&UndoScene {
            id: "scene".into(),
            name: "Scene".into(),
        })?;
        for id in ["a", "b"] {
            self.server.set(&UndoPosition {
                id: id.into(),
                node_id: id.into(),
                x: None,
            })?;
            self.server.set(&UndoNode {
                id: id.into(),
                scene_id: "scene".into(),
                name: id.into(),
            })?;
        }
        self.backend.flush().map_err(anyhow::Error::msg)
    }
    fn moved(&self, user: &str, tx: &str, moves: &[(&str, f64)]) -> anyhow::Result<()> {
        let positions = moves
            .iter()
            .map(|(id, x)| UndoPosition {
                id: (*id).into(),
                node_id: (*id).into(),
                x: Some(*x),
            })
            .collect::<Vec<_>>();
        self.context(user, tx)
            .emit_set_batch(&positions)
            .map_err(command_error)?;
        self.backend.flush().map_err(anyhow::Error::msg)
    }
    fn node(&self, id: &str) -> anyhow::Result<UndoNode> {
        self.item("UndoNode", id)
    }
    fn position(&self, id: &str) -> anyhow::Result<UndoPosition> {
        self.item("UndoPosition", id)
    }
    fn item<T: serde::de::DeserializeOwned>(&self, kind: &str, id: &str) -> anyhow::Result<T> {
        let item = self
            .server
            .registry
            .get(kind)
            .and_then(|store| store.get_value(&Arc::from(id)))
            .ok_or_else(|| anyhow::anyhow!("missing {kind}:{id}"))?;
        Ok(serde_json::from_value(item.to_value())?)
    }
    fn restart(&mut self) -> anyhow::Result<()> {
        self.backend.flush().map_err(anyhow::Error::msg)?;
        self.store.restart()?;
        self.backend = self.store.persister();
        self.provider = self.store.history();
        let registry = self
            .provider
            .replay_to_store(&chrono::Utc::now().to_rfc3339(), &HandlerRegistry::new())
            .map_err(anyhow::Error::msg)?;
        self.server = Self::server(
            self.server.host_id,
            registry,
            self.backend.clone(),
            self.provider.clone(),
            None,
        );
        Ok(())
    }
    fn records(&self, tx: &str) -> anyhow::Result<myko::server::TransactionHistory> {
        self.backend.flush().map_err(anyhow::Error::msg)?;
        self.provider
            .transaction_history(tx)
            .map_err(anyhow::Error::msg)
    }
}
fn command_error(error: myko::command::CommandError) -> anyhow::Error {
    anyhow::anyhow!(error.message)
}

pub fn alice_undoes_move_after_restart_and_preserves_bobs_rename() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "alice-move", &[("a", 10.0), ("b", 20.0)])?;
    let mut node = fixture.node("a")?;
    node.name = "Bob's name".into();
    fixture
        .context("bob", "bob-rename")
        .emit_set(&node)
        .map_err(command_error)?;
    fixture.restart()?;
    let result = UndoLastTransaction {}
        .execute(fixture.context("alice", "alice-undo"))
        .map_err(command_error)?
        .ok_or_else(|| anyhow::anyhow!("missing undo result"))?;
    anyhow::ensure!(result.transaction_id.as_ref() == "alice-move");
    anyhow::ensure!(result.events_applied == 2);
    anyhow::ensure!(fixture.position("a")?.x.is_none() && fixture.position("b")?.x.is_none());
    anyhow::ensure!(fixture.node("a")?.name == "Bob's name");
    fixture.restart()?;
    anyhow::ensure!(fixture.position("a")?.x.is_none() && fixture.node("a")?.name == "Bob's name");
    anyhow::ensure!(
        UndoLastTransaction {}
            .execute(fixture.context("alice", "nothing-left"))
            .map_err(command_error)?
            .is_none()
    );
    let bob = UndoLastTransaction {}
        .execute(fixture.context("bob", "bob-undo"))
        .map_err(command_error)?;
    anyhow::ensure!(bob.is_some() && fixture.node("a")?.name == "a");
    let history = fixture.records("alice-move")?;
    anyhow::ensure!(
        history.complete
            && history.already_undone
            && history.author().map_err(anyhow::Error::msg)?.as_ref() == "profile:alice"
    );
    Ok(())
}

pub fn later_same_entity_edit_rejects_entire_undo_without_writes() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "alice-move", &[("a", 10.0), ("b", 20.0)])?;
    // Even an equal-value later write is a distinct revision owned by Bob.
    fixture.moved("bob", "bob-move", &[("a", 10.0)])?;
    let error = UndoTransaction {
        transaction_id: "alice-move".into(),
    }
    .execute(fixture.context("alice", "rejected-undo"))
    .err()
    .ok_or_else(|| anyhow::anyhow!("conflicting undo was accepted"))?;
    anyhow::ensure!(error.message.contains("UndoPosition:a"));
    anyhow::ensure!(
        fixture.position("a")?.x == Some(10.0) && fixture.position("b")?.x == Some(20.0)
    );
    anyhow::ensure!(!fixture.records("alice-move")?.already_undone);
    anyhow::ensure!(
        fixture
            .provider
            .transaction_history("rejected-undo")
            .is_err()
    );
    Ok(())
}

pub fn undo_enforces_authenticated_author_for_reads_and_writes() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "alice-move", &[("a", 10.0)])?;
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "alice-move".into()
        }
        .execute(fixture.context("bob", "bob-forged-undo"))
        .is_err()
    );
    let mut anonymous = fixture.context("alice", "anonymous-undo");
    Arc::make_mut(&mut anonymous.req).auth = None;
    anyhow::ensure!(UndoLastTransaction {}.execute(anonymous).is_err());
    let bob = fixture
        .context("bob", "bob-history")
        .exec_report(EventsForTransaction {
            transaction_id: "alice-move".into(),
        })
        .map_err(command_error)?;
    anyhow::ensure!(bob.is_err());
    let alice = fixture
        .context("alice", "alice-history")
        .exec_report(EventsForTransaction {
            transaction_id: "alice-move".into(),
        })
        .map_err(command_error)?;
    anyhow::ensure!(alice.map_err(anyhow::Error::msg)?.len() == 1);
    anyhow::ensure!(fixture.position("a")?.x == Some(10.0));
    Ok(())
}

pub fn deletion_undo_resurrects_entities_and_original_relationship_ids() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    let original = fixture.node("a")?;
    fixture
        .context("alice", "delete-node")
        .emit_del(&original)
        .map_err(command_error)?;
    anyhow::ensure!(fixture.node("a").is_err() && fixture.position("a").is_err());
    let result = UndoTransaction {
        transaction_id: "delete-node".into(),
    }
    .execute(fixture.context("alice", "revive-node"))
    .map_err(command_error)?;
    anyhow::ensure!(result.events_applied == 2);
    anyhow::ensure!(fixture.node("a")?.scene_id == UndoSceneId::from("scene"));
    anyhow::ensure!(fixture.position("a")?.node_id == UndoNodeId::from("a"));
    Ok(())
}

pub fn undo_creation_cannot_cascade_delete_a_newer_child() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture
        .context("alice", "create-node")
        .emit_set(&UndoNode {
            id: "new".into(),
            scene_id: "scene".into(),
            name: "New".into(),
        })
        .map_err(command_error)?;
    fixture
        .context("bob", "add-value")
        .emit_set(&UndoValue {
            id: "value".into(),
            node_id: "new".into(),
            value: "Bob's value".into(),
        })
        .map_err(command_error)?;
    let error = UndoTransaction {
        transaction_id: "create-node".into(),
    }
    .execute(fixture.context("alice", "reject-delete"))
    .err()
    .ok_or_else(|| anyhow::anyhow!("new dependent was deleted"))?;
    anyhow::ensure!(error.message.contains("newer dependent"));
    anyhow::ensure!(
        fixture.node("new").is_ok()
            && fixture.item::<UndoValue>("UndoValue", "value")?.value == "Bob's value"
    );
    Ok(())
}

pub fn sequential_undo_walks_the_users_stack_after_restart() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "first", &[("a", 1.0)])?;
    fixture.moved("alice", "second", &[("a", 2.0)])?;
    UndoLastTransaction {}
        .execute(fixture.context("alice", "undo-second"))
        .map_err(command_error)?;
    anyhow::ensure!(fixture.position("a")?.x == Some(1.0));
    fixture.restart()?;
    UndoLastTransaction {}
        .execute(fixture.context("alice", "undo-first"))
        .map_err(command_error)?;
    anyhow::ensure!(fixture.position("a")?.x.is_none());
    Ok(())
}

pub fn incomplete_transaction_remains_ineligible_after_restart() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    let unfinished = fixture.context("alice", "unfinished");
    unfinished
        .emit_set(&UndoPosition {
            id: "a".into(),
            node_id: "a".into(),
            x: Some(5.0),
        })
        .map_err(command_error)?;
    fixture.restart()?;
    anyhow::ensure!(!fixture.records("unfinished")?.complete);
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "unfinished".into()
        }
        .execute(fixture.context("alice", "reject-incomplete"))
        .is_err()
    );
    anyhow::ensure!(fixture.position("a")?.x == Some(5.0));
    drop(unfinished);
    Ok(())
}

pub fn concurrent_undo_applies_once() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "move", &[("a", 1.0)])?;
    let first = fixture.context("alice", "undo-one");
    let second = fixture.context("alice", "undo-two");
    let results = std::thread::scope(|scope| {
        let one = scope.spawn(|| {
            UndoTransaction {
                transaction_id: "move".into(),
            }
            .execute(first)
        });
        let two = scope.spawn(|| {
            UndoTransaction {
                transaction_id: "move".into(),
            }
            .execute(second)
        });
        (one.join(), two.join())
    });
    let one = results
        .0
        .map_err(|_| anyhow::anyhow!("undo thread panicked"))?;
    let two = results
        .1
        .map_err(|_| anyhow::anyhow!("undo thread panicked"))?;
    anyhow::ensure!(one.is_ok() != two.is_ok());
    anyhow::ensure!(fixture.position("a")?.x.is_none());
    Ok(())
}

mod trigger {
    use super::UndoNodeId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoTrigger {
        pub node_id: UndoNodeId,
    }
}
use trigger::*;

#[myko_command]
pub struct SagaMove {
    pub node_id: UndoNodeId,
}
impl CommandHandler for SagaMove {
    fn execute(self, ctx: CommandContext) -> Result<(), myko::command::CommandError> {
        ctx.emit_set(&UndoPosition {
            id: self.node_id.0.clone().into(),
            node_id: self.node_id,
            x: Some(7.0),
        })
    }
}
#[myko_saga]
pub struct AttributionSaga;
impl myko::saga::SagaHandler for AttributionSaga {
    type EventItem = UndoTrigger;
    type Command = SagaMove;
    const EVENT_TYPE: myko::wire::MEventType = myko::wire::MEventType::SET;
    fn handle(
        item: UndoTrigger,
        _: myko::wire::MEvent,
        _: Arc<myko::saga::SagaContext>,
    ) -> Option<Self::Command> {
        Some(SagaMove {
            node_id: item.node_id,
        })
    }
}

pub fn saga_retains_verified_actor_and_delays_completion_until_causal_work_finishes()
-> anyhow::Result<()> {
    use myko::futures::StreamExt;
    use myko::saga::{AnySaga, SagaContext};
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    let (sink, events) = flume::unbounded();
    fixture.server = Fixture::server(
        fixture.server.host_id,
        fixture.server.registry.clone(),
        fixture.backend.clone(),
        fixture.provider.clone(),
        Some(sink),
    );
    fixture
        .context("alice", "saga-root")
        .emit_set(&UndoTrigger {
            id: "trigger".into(),
            node_id: "a".into(),
        })
        .map_err(command_error)?;
    anyhow::ensure!(!fixture.records("saga-root")?.complete);
    let event = events.recv_timeout(Duration::from_secs(1))?;
    let saga_context = Arc::new(SagaContext::new(
        fixture.server.host_id,
        fixture.server.registry.clone(),
    ));
    let stream = Box::pin(myko::futures::stream::iter(vec![event.event]));
    let mut commands = AttributionSaga.build_boxed(stream, saga_context);
    let command = myko::futures::executor::block_on(commands.next())
        .ok_or_else(|| anyhow::anyhow!("saga produced no command"))?;
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "saga-root".into()
        }
        .execute(fixture.context("alice", "too-early"))
        .is_err()
    );
    let request = Arc::new(RequestContext::internal(
        "saga-root".into(),
        fixture.server.host_id,
        "saga",
    ));
    let context = CommandContext::new("SagaMove".into(), request, fixture.server.clone());
    std::thread::spawn(move || command.execute_boxed(context))
        .join()
        .map_err(|_| anyhow::anyhow!("saga thread panicked"))?
        .map_err(command_error)?;
    let history = fixture.records("saga-root")?;
    anyhow::ensure!(history.complete && history.records.len() == 2);
    anyhow::ensure!(history.author().map_err(anyhow::Error::msg)?.as_ref() == "profile:alice");
    anyhow::ensure!(fixture.position("a")?.x == Some(7.0));
    UndoTransaction {
        transaction_id: "saga-root".into(),
    }
    .execute(fixture.context("alice", "undo-saga"))
    .map_err(command_error)?;
    anyhow::ensure!(fixture.position("a")?.x.is_none());
    Ok(())
}

pub fn mixed_authors_and_legacy_history_are_not_undo_authority() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "reused-label", &[("a", 1.0)])?;
    fixture.moved("bob", "reused-label", &[("a", 2.0)])?;
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "reused-label".into()
        }
        .execute(fixture.context("alice", "reject-mixed"))
        .is_err()
    );
    let mut context = fixture.context("alice", "legacy");
    Arc::make_mut(&mut context.req).auth = None;
    context
        .emit_set(&UndoPosition {
            id: "b".into(),
            node_id: "b".into(),
            x: Some(3.0),
        })
        .map_err(command_error)?;
    drop(context);
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "legacy".into()
        }
        .execute(fixture.context("alice", "reject-legacy"))
        .is_err()
    );
    anyhow::ensure!(fixture.position("a")?.x == Some(2.0) && fixture.position("b")?.x == Some(3.0));
    Ok(())
}

mod owned {
    use super::UndoNodeId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoGroup {
        #[owns_many(UndoNode)]
        pub nodes: Vec<UndoNodeId>,
    }
}
use owned::*;

pub fn undo_cannot_rewrite_a_newer_owning_parent_or_remove_a_new_ensured_child()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture
        .context("alice", "create-owned")
        .emit_set(&UndoNode {
            id: "owned".into(),
            scene_id: "scene".into(),
            name: "Owned".into(),
        })
        .map_err(command_error)?;
    fixture
        .context("bob", "own-node")
        .emit_set(&UndoGroup {
            id: "group".into(),
            nodes: vec!["owned".into()],
        })
        .map_err(command_error)?;
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "create-owned".into()
        }
        .execute(fixture.context("alice", "reject-parent-fixup"))
        .is_err()
    );
    anyhow::ensure!(
        fixture.item::<UndoGroup>("UndoGroup", "group")?.nodes == vec![UndoNodeId::from("owned")]
    );
    fixture
        .context("alice", "create-ensured")
        .emit_set(&UndoNode {
            id: "ensured".into(),
            scene_id: "scene".into(),
            name: "Ensured".into(),
        })
        .map_err(command_error)?;
    fixture
        .context("bob", "add-ensured-row")
        .emit_set(&UndoPosition {
            id: "new-position".into(),
            node_id: "ensured".into(),
            x: Some(9.0),
        })
        .map_err(command_error)?;
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "create-ensured".into()
        }
        .execute(fixture.context("alice", "reject-ensured"))
        .is_err()
    );
    anyhow::ensure!(
        fixture.node("ensured").is_ok() && fixture.position("new-position")?.x == Some(9.0)
    );
    Ok(())
}

pub fn active_and_invalid_undo_requests_publish_no_inverse_writes() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "move", &[("a", 1.0)])?;
    let active = fixture.context("alice", "still-reading");
    anyhow::ensure!(
        UndoLastTransaction {}
            .execute(fixture.context("alice", "reject-active"))
            .is_err()
    );
    drop(active);
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "move".into()
        }
        .execute(fixture.context("alice", "bad\0tx"))
        .is_err()
    );
    anyhow::ensure!(fixture.position("a")?.x == Some(1.0));
    anyhow::ensure!(!fixture.records("move")?.already_undone);
    Ok(())
}

pub fn ordinary_entity_writes_cannot_forge_undo_receipts() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "move", &[("a", 1.0)])?;
    fixture
        .context("bob", "forged-receipt")
        .emit_set(&TransactionUndo {
            id: "move".into(),
            transaction_id: "move".into(),
            undo_transaction_id: "forged-receipt".into(),
            user_id: "profile:alice".into(),
            events_applied: 1,
        })
        .map_err(command_error)?;
    anyhow::ensure!(!fixture.records("move")?.already_undone);
    let result = UndoLastTransaction {}
        .execute(fixture.context("alice", "real-undo"))
        .map_err(command_error)?
        .ok_or_else(|| anyhow::anyhow!("forged receipt hid original transaction"))?;
    anyhow::ensure!(result.transaction_id.as_ref() == "move");
    anyhow::ensure!(fixture.position("a")?.x.is_none());
    Ok(())
}

pub fn late_causal_writes_do_not_reorder_the_originating_user_actions() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    let early = fixture.context("alice", "early-action");
    early
        .emit_set(&UndoPosition {
            id: "a".into(),
            node_id: "a".into(),
            x: Some(1.0),
        })
        .map_err(command_error)?;
    fixture.moved("alice", "later-action", &[("b", 2.0)])?;
    early
        .emit_set(&UndoPosition {
            id: "a".into(),
            node_id: "a".into(),
            x: Some(3.0),
        })
        .map_err(command_error)?;
    drop(early);
    let result = UndoLastTransaction {}
        .execute(fixture.context("alice", "undo-later"))
        .map_err(command_error)?
        .ok_or_else(|| anyhow::anyhow!("missing latest transaction"))?;
    anyhow::ensure!(result.transaction_id.as_ref() == "later-action");
    anyhow::ensure!(fixture.position("a")?.x == Some(3.0) && fixture.position("b")?.x.is_none());
    Ok(())
}

mod reference {
    use myko::prelude::*;
    use std::sync::Arc;
    #[myko_item(undoable)]
    pub struct UndoReference {
        pub target_type: Arc<str>,
        pub target_id: Arc<str>,
    }
}
use reference::*;
myko::submit! { myko::relationship::ReferenceRegistration {
    local_type: UndoReference::ENTITY_NAME_STATIC,
    extract_refs: |item| item.downcast_ref::<UndoReference>().map_or_else(Vec::new, |item| {
        vec![myko::graph::EntityRef::new(item.target_type.clone(), item.target_id.clone())]
    }),
} }

pub fn non_owning_reference_survives_target_deletion_and_blocks_missing_target_restoration()
-> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    let reference = UndoReference {
        id: "ref".into(),
        target_type: UndoNode::ENTITY_NAME_STATIC.into(),
        target_id: "a".into(),
    };
    fixture.server.set(&reference)?;
    fixture
        .context("alice", "retarget")
        .emit_set(&UndoReference {
            target_id: "b".into(),
            ..reference
        })
        .map_err(command_error)?;
    fixture
        .context("bob", "remove-a")
        .emit_del(&fixture.node("a")?)
        .map_err(command_error)?;
    fixture.restart()?;
    anyhow::ensure!(
        fixture
            .item::<UndoReference>(UndoReference::ENTITY_NAME_STATIC, "ref")?
            .target_id
            .as_ref()
            == "b"
    );
    let error = UndoTransaction {
        transaction_id: "retarget".into(),
    }
    .execute(fixture.context("alice", "reject-ref-undo"))
    .err()
    .ok_or_else(|| anyhow::anyhow!("missing reference was restored"))?;
    anyhow::ensure!(error.message.contains("missing reference"));
    anyhow::ensure!(
        !fixture
            .provider
            .transaction_exists("reject-ref-undo")
            .map_err(anyhow::Error::msg)?
    );
    Ok(())
}

pub fn undo_target_creation_cannot_break_a_later_non_owning_reference() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture
        .context("alice", "create-target")
        .emit_set(&UndoScene {
            id: "shared".into(),
            name: "Shared".into(),
        })
        .map_err(command_error)?;
    fixture
        .context("bob", "add-reference")
        .emit_set(&UndoReference {
            id: "ref".into(),
            target_type: UndoScene::ENTITY_NAME_STATIC.into(),
            target_id: "shared".into(),
        })
        .map_err(command_error)?;
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "create-target".into()
        }
        .execute(fixture.context("alice", "reject-delete-target"))
        .is_err()
    );
    fixture
        .context("bob", "ordinary-delete")
        .emit_del(&UndoScene {
            id: "shared".into(),
            name: "Shared".into(),
        })
        .map_err(command_error)?;
    anyhow::ensure!(
        fixture
            .item::<UndoReference>(UndoReference::ENTITY_NAME_STATIC, "ref")
            .is_ok()
    );
    Ok(())
}

pub fn startup_boundary_is_durable_and_excludes_old_transactions_without_rewriting_history()
-> anyhow::Result<()> {
    use myko::entities::undo::{UndoHistoryBoundary, begin_undo_history};
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "before-migration", &[("a", 1.0)])?;
    // Ordinary entity writes cannot establish an internal migration boundary.
    fixture
        .context("bob", "forged-boundary")
        .emit_set(&UndoHistoryBoundary {
            id: "forged".into(),
        })
        .map_err(command_error)?;
    fixture.backend.flush().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        !fixture
            .provider
            .undo_boundary_exists("forged")
            .map_err(anyhow::Error::msg)?
    );
    anyhow::ensure!(
        begin_undo_history(&fixture.server, "migration-v1").map_err(anyhow::Error::msg)?
    );
    fixture.moved("alice", "after-migration", &[("a", 2.0)])?;
    fixture.restart()?;
    anyhow::ensure!(
        !begin_undo_history(&fixture.server, "migration-v1").map_err(anyhow::Error::msg)?
    );
    let result = UndoLastTransaction {}
        .execute(fixture.context("alice", "undo-new"))
        .map_err(command_error)?
        .ok_or_else(|| anyhow::anyhow!("new edit not undoable"))?;
    anyhow::ensure!(result.transaction_id.as_ref() == "after-migration");
    anyhow::ensure!(fixture.position("a")?.x == Some(1.0));
    anyhow::ensure!(
        UndoLastTransaction {}
            .execute(fixture.context("alice", "no-old-history"))
            .map_err(command_error)?
            .is_none()
    );
    let error = UndoTransaction {
        transaction_id: "before-migration".into(),
    }
    .execute(fixture.context("alice", "explicit-old"))
    .err()
    .ok_or_else(|| anyhow::anyhow!("old edit was undoable"))?;
    anyhow::ensure!(error.message.contains("predates"));
    anyhow::ensure!(fixture.records("before-migration")?.records.len() == 1);
    Ok(())
}

pub fn range_undo_reverses_overlapping_edits_and_persists_all_receipts() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "first", &[("a", 1.0)])?;
    fixture.moved("alice", "second", &[("a", 2.0), ("b", 3.0)])?;
    let page = GetUndoTransactions { limit: 20 }
        .execute(fixture.context("alice", "log"))
        .map_err(command_error)?;
    anyhow::ensure!(page.entries.len() == 2);
    anyhow::ensure!(
        page.entries
            .iter()
            .all(|entry| entry.blocked_reason.is_none())
    );
    let result = UndoTransactions {
        transaction_ids: vec!["second".into(), "first".into()],
    }
    .execute(fixture.context("alice", "undo-range"))
    .map_err(command_error)?;
    anyhow::ensure!(result.transactions_undone == 2);
    anyhow::ensure!(fixture.position("a")?.x.is_none() && fixture.position("b")?.x.is_none());
    fixture.restart()?;
    anyhow::ensure!(
        fixture.records("first")?.already_undone && fixture.records("second")?.already_undone
    );
    anyhow::ensure!(fixture.position("a")?.x.is_none());
    let page = GetUndoTransactions { limit: 20 }
        .execute(fixture.context("alice", "empty-log"))
        .map_err(command_error)?;
    anyhow::ensure!(page.entries.is_empty());
    Ok(())
}

pub fn foreign_edit_blocks_older_prefix_and_is_visible_without_partial_writes() -> anyhow::Result<()>
{
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "alice-first", &[("a", 1.0)])?;
    fixture.moved("bob", "bob-between", &[("a", 2.0)])?;
    fixture.moved("alice", "alice-second", &[("a", 3.0)])?;
    let page = GetUndoTransactions { limit: 20 }
        .execute(fixture.context("alice", "log"))
        .map_err(command_error)?;
    anyhow::ensure!(page.entries.len() == 2);
    let first = page
        .entries
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing latest edit"))?;
    anyhow::ensure!(first.blocked_reason.is_none());
    let older = page
        .entries
        .get(1)
        .ok_or_else(|| anyhow::anyhow!("missing older edit"))?;
    anyhow::ensure!(older.blocked_reason.is_some());
    let blocker = older
        .conflicts
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing blocker"))?;
    anyhow::ensure!(blocker.transaction_id.as_ref() == "bob-between" && blocker.is_other_user);
    anyhow::ensure!(blocker.user_id.as_deref() == Some("profile:bob"));
    anyhow::ensure!(
        blocker.entity_type.as_ref() == "UndoPosition" && blocker.entity_id.as_ref() == "a"
    );
    let rejected = UndoTransactions {
        transaction_ids: vec!["alice-second".into(), "alice-first".into()],
    }
    .execute(fixture.context("alice", "rejected-range"));
    anyhow::ensure!(rejected.is_err() && fixture.position("a")?.x == Some(3.0));
    anyhow::ensure!(!fixture.records("alice-second")?.already_undone);
    anyhow::ensure!(
        fixture
            .provider
            .transaction_history("rejected-range")
            .is_err()
    );
    UndoTransactions {
        transaction_ids: vec!["alice-second".into()],
    }
    .execute(fixture.context("alice", "undo-latest"))
    .map_err(command_error)?;
    anyhow::ensure!(fixture.position("a")?.x == Some(2.0));
    Ok(())
}

pub fn range_revalidates_stale_and_invalid_selections() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "first", &[("a", 1.0)])?;
    let _ = GetUndoTransactions { limit: 20 }
        .execute(fixture.context("alice", "log"))
        .map_err(command_error)?;
    fixture.moved("alice", "newer", &[("b", 2.0)])?;
    for ids in [
        vec!["first"],
        vec!["newer", "newer"],
        vec![],
        vec!["foreign"],
    ] {
        let result = UndoTransactions {
            transaction_ids: ids.into_iter().map(Arc::from).collect(),
        }
        .execute(fixture.context("alice", &uuid::Uuid::new_v4().to_string()));
        anyhow::ensure!(result.is_err());
    }
    anyhow::ensure!(fixture.position("a")?.x == Some(1.0) && fixture.position("b")?.x == Some(2.0));
    anyhow::ensure!(
        !fixture.records("first")?.already_undone && !fixture.records("newer")?.already_undone
    );
    Ok(())
}

pub fn older_prefix_can_restore_a_dependency_missing_from_latest_undo() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    let reference = UndoReference {
        id: "ref".into(),
        target_type: UndoNode::ENTITY_NAME_STATIC.into(),
        target_id: "a".into(),
    };
    fixture.server.set(&reference)?;
    fixture
        .context("alice", "delete-a")
        .emit_del(&fixture.node("a")?)
        .map_err(command_error)?;
    fixture
        .context("alice", "retarget-b")
        .emit_set(&UndoReference {
            target_id: "b".into(),
            ..reference
        })
        .map_err(command_error)?;
    let page = GetUndoTransactions { limit: 20 }
        .execute(fixture.context("alice", "log"))
        .map_err(command_error)?;
    anyhow::ensure!(
        page.entries
            .first()
            .is_some_and(|e| e.blocked_reason.is_some())
    );
    anyhow::ensure!(
        page.entries
            .get(1)
            .is_some_and(|e| e.blocked_reason.is_none())
    );
    UndoTransactions {
        transaction_ids: vec!["retarget-b".into(), "delete-a".into()],
    }
    .execute(fixture.context("alice", "restore-both"))
    .map_err(command_error)?;
    anyhow::ensure!(fixture.node("a").is_ok());
    anyhow::ensure!(
        fixture
            .item::<UndoReference>(UndoReference::ENTITY_NAME_STATIC, "ref")?
            .target_id
            .as_ref()
            == "a"
    );
    Ok(())
}

mod excluded_state {
    use myko::prelude::*;
    #[myko_item]
    pub struct UndoPresence {
        pub value: String,
    }
}
mod excluded_status {
    use myko::prelude::*;
    #[myko_item(undoable = false, ingest_buffer_ms = 10)]
    pub struct ExcludedStatus {
        pub value: String,
    }
}
use excluded_state::*;
use excluded_status::*;

pub fn entity_opt_in_excludes_presence_and_blocks_mixed_transactions_without_partial_undo()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed()?;
    fixture.moved("alice", "edit", &[("a", 1.0)])?;
    let presence = UndoPresence {
        id: "presence".into(),
        value: "online".into(),
    };
    fixture
        .context("alice", "presence-only")
        .emit_set(&presence)
        .map_err(command_error)?;
    let page = GetUndoTransactions { limit: 20 }
        .execute(fixture.context("alice", "log"))
        .map_err(command_error)?;
    anyhow::ensure!(
        page.entries.len() == 1
            && page
                .entries
                .first()
                .is_some_and(|e| e.transaction_id.as_ref() == "edit")
    );
    anyhow::ensure!(
        UndoTransaction {
            transaction_id: "presence-only".into()
        }
        .execute(fixture.context("alice", "reject-presence"))
        .is_err()
    );
    {
        let ctx = fixture.context("alice", "mixed");
        ctx.emit_set(&UndoPosition {
            id: "b".into(),
            node_id: "b".into(),
            x: Some(2.0),
        })
        .map_err(command_error)?;
        ctx.emit_set(&UndoPresence {
            value: "away".into(),
            ..presence
        })
        .map_err(command_error)?;
    }
    let page = GetUndoTransactions { limit: 20 }
        .execute(fixture.context("alice", "mixed-log"))
        .map_err(command_error)?;
    anyhow::ensure!(page.entries.first().is_some_and(|e| {
        e.blocked_reason
            .as_ref()
            .is_some_and(|reason| reason.contains("not opted into undo"))
    }));
    anyhow::ensure!(
        UndoTransactions {
            transaction_ids: vec!["mixed".into()]
        }
        .execute(fixture.context("alice", "reject-mixed"))
        .is_err()
    );
    anyhow::ensure!(fixture.position("b")?.x == Some(2.0));
    anyhow::ensure!(
        fixture
            .item::<UndoPresence>(UndoPresence::ENTITY_NAME_STATIC, "presence")?
            .value
            == "away"
    );
    for kind in [
        UndoPresence::ENTITY_NAME_STATIC,
        ExcludedStatus::ENTITY_NAME_STATIC,
    ] {
        anyhow::ensure!(!myko::item::is_undoable_entity(kind));
    }
    Ok(())
}

pub fn live_undo_metadata_waits_for_completion_and_tracks_foreign_writes() -> anyhow::Result<()> {
    use myko::hyphae::Gettable;
    let f = Fixture::new()?;
    f.seed()?;
    f.backend.flush().map_err(anyhow::Error::msg)?;
    let stream = f
        .provider
        .undo_list_source(&"profile:alice".into())
        .map_err(anyhow::Error::msg)?;
    let wait =
        |predicate: &dyn Fn(&myko::entities::undo::UndoLogSnapshot) -> bool| -> anyhow::Result<()> {
            for _ in 0..500 {
                if predicate(&stream.get()) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!("undo metadata did not converge: {:?}", stream.get());
        };
    wait(&|value| value.page.is_some())?;
    let write = f.context("alice", "in-flight");
    write
        .emit_set(&UndoPosition {
            id: "a".into(),
            node_id: "a".into(),
            x: Some(1.0),
        })
        .map_err(command_error)?;
    f.backend.flush().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        stream
            .get()
            .page
            .as_ref()
            .is_some_and(|page| page.entries.is_empty())
    );
    drop(write);
    f.backend.flush().map_err(anyhow::Error::msg)?;
    wait(&|value| {
        value
            .page
            .as_ref()
            .is_some_and(|page| page.entries.len() == 1)
    })?;
    let snapshot = stream.get();
    let entry = snapshot
        .page
        .as_ref()
        .and_then(|page| page.entries.first())
        .ok_or_else(|| anyhow::anyhow!("missing live diff"))?;
    anyhow::ensure!(entry.diffs_complete);
    anyhow::ensure!(entry.entity_diffs.iter().flat_map(|diff| &diff.fields).any(
        |field| field.path == "/x"
            && field.before.as_deref() == Some("null")
            && field.after.as_deref() == Some("1.0")
    ));

    let foreign = f.context("bob", "foreign");
    foreign
        .emit_set(&UndoPosition {
            id: "a".into(),
            node_id: "a".into(),
            x: Some(2.0),
        })
        .map_err(command_error)?;
    drop(foreign);
    f.backend.flush().map_err(anyhow::Error::msg)?;
    wait(&|value| {
        value.page.as_ref().is_some_and(|page| {
            page.entries.first().is_some_and(|entry| {
                entry
                    .conflicts
                    .iter()
                    .any(|conflict| conflict.is_other_user)
            })
        })
    })?;
    Ok(())
}

pub fn cold_metadata_hydrates_200_transactions_and_refills_after_undo() -> anyhow::Result<()> {
    use myko::hyphae::Gettable;
    let f = Fixture::new()?;
    f.seed()?;
    for index in 1..=205 {
        f.moved(
            "alice",
            &format!("edit-{index}"),
            &[("a", f64::from(index))],
        )?;
    }
    f.backend.flush().map_err(anyhow::Error::msg)?;
    let stream = f
        .provider
        .undo_list_source(&"profile:alice".into())
        .map_err(anyhow::Error::msg)?;
    let wait = |oldest: &str| -> anyhow::Result<()> {
        for _ in 0..500 {
            let value = stream.get();
            if let Some(error) = &value.error {
                anyhow::bail!("{error}");
            }
            if value.page.as_ref().is_some_and(|page| {
                page.entries.len() == 200
                    && page
                        .entries
                        .last()
                        .is_some_and(|entry| entry.transaction_id.as_ref() == oldest)
            }) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!("bounded metadata did not converge");
    };
    wait("edit-6")?;
    let value = stream.get();
    let page = value
        .page
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing page"))?;
    anyhow::ensure!(
        page.entries
            .first()
            .is_some_and(|entry| entry.transaction_id.as_ref() == "edit-205")
    );
    anyhow::ensure!(page.entries.iter().all(|entry| entry.validation_deferred));
    anyhow::ensure!(page.entries.first().is_some_and(|entry| {
        entry.diffs_complete
            && entry
                .entity_diffs
                .iter()
                .flat_map(|diff| &diff.fields)
                .any(|field| {
                    field.path == "/x"
                        && field.before.as_deref() == Some("204.0")
                        && field.after.as_deref() == Some("205.0")
                })
    }));

    UndoTransactions {
        transaction_ids: vec!["edit-205".into()],
    }
    .execute(f.context("alice", "undo"))
    .map_err(command_error)?;
    wait("edit-5")?;
    anyhow::ensure!(f.position("a")?.x == Some(204.0));
    Ok(())
}

pub fn live_field_diffs_coalesce_writes_and_keep_deleted_entity_fields() -> anyhow::Result<()> {
    use myko::hyphae::Gettable;
    let f = Fixture::new()?;
    f.seed()?;
    let stream = f
        .provider
        .undo_list_source(&"profile:alice".into())
        .map_err(anyhow::Error::msg)?;
    for _ in 0..500 {
        if stream.get().page.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let ctx = f.context("alice", "compound");
    ctx.emit_set(&UndoPosition {
        id: "a".into(),
        node_id: "a".into(),
        x: Some(1.0),
    })
    .map_err(command_error)?;
    ctx.emit_set(&UndoPosition {
        id: "a".into(),
        node_id: "a".into(),
        x: Some(2.0),
    })
    .map_err(command_error)?;
    ctx.emit_set(&UndoValue {
        id: "temporary".into(),
        node_id: "a".into(),
        value: "removed contents".into(),
    })
    .map_err(command_error)?;
    drop(ctx);
    f.context("alice", "delete-value")
        .emit_del(&UndoValue {
            id: "temporary".into(),
            node_id: "a".into(),
            value: String::new(),
        })
        .map_err(command_error)?;
    f.backend.flush().map_err(anyhow::Error::msg)?;
    for _ in 0..500 {
        if stream
            .get()
            .page
            .as_ref()
            .is_some_and(|page| page.entries.len() == 2)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let value = stream.get();
    let entries = &value
        .page
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing diff list"))?
        .entries;
    let compound = entries
        .iter()
        .find(|entry| entry.transaction_id.as_ref() == "compound")
        .ok_or_else(|| anyhow::anyhow!("missing compound transaction"))?;
    anyhow::ensure!(compound.diffs_complete);
    anyhow::ensure!(
        compound
            .entity_diffs
            .iter()
            .flat_map(|diff| &diff.fields)
            .any(|field| field.path == "/x"
                && field.before.as_deref() == Some("null")
                && field.after.as_deref() == Some("2.0"))
    );
    let deleted = entries
        .iter()
        .find(|entry| entry.transaction_id.as_ref() == "delete-value")
        .ok_or_else(|| anyhow::anyhow!("missing deletion"))?;
    anyhow::ensure!(deleted.diffs_complete);
    anyhow::ensure!(
        deleted
            .entity_diffs
            .iter()
            .any(|diff| diff.kind == "Deleted"
                && diff.fields.iter().any(|field| field.path == "/value"
                    && field.before.as_deref() == Some("\"removed contents\"")
                    && field.after.is_none()))
    );
    Ok(())
}

pub fn an_undo_leaves_what_another_node_wrote() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let peers = fixture.server.peer_rows();
    let show = |event: MEvent| -> anyhow::Result<()> {
        let shown = peers.show(&[event], |_, _| false)?;
        anyhow::ensure!(shown.shown == 1, "{shown:?}");
        Ok(())
    };
    fixture.seed()?;
    let node = |id: &str, scene: &str, name: &str| UndoNode {
        id: id.into(),
        scene_id: scene.into(),
        name: name.into(),
    };
    let undo = |tx: &str, by: &str| -> Result<usize, String> {
        UndoTransaction {
            transaction_id: tx.into(),
        }
        .execute(fixture.context("alice", by))
        .map(|undone| undone.events_applied)
        .map_err(|error| error.message)
    };
    let flush = || fixture.backend.flush().map_err(anyhow::Error::msg);
    let blocked = |tx: &str, by: &str| -> anyhow::Result<bool> {
        let page = GetUndoTransactions { limit: 50 }
            .execute(fixture.context("alice", by))
            .map_err(command_error)?;
        let entry = page
            .entries
            .iter()
            .find(|entry| &*entry.transaction_id == tx);
        let entry = entry.ok_or_else(|| anyhow::anyhow!("{tx} is not listed"))?;
        Ok(entry.blocked_reason.is_some())
    };

    // It put a node in a scene that alice made.
    fixture
        .context("alice", "make")
        .emit_set(&UndoScene {
            id: "new".into(),
            name: "new".into(),
        })
        .map_err(command_error)?;
    flush()?;
    let theirs = node("theirs", "new", "theirs");
    show(MEvent::from_item(&theirs, MEventType::SET, "peer"))?;
    let undone = undo("make", "undo-make");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("newer dependent UndoNode:theirs")),
        "{undone:?}"
    );
    anyhow::ensure!(blocked("make", "list-make")?);
    anyhow::ensure!(fixture.node("theirs")?.name == "theirs");
    show(MEvent::from_item(&theirs, MEventType::DEL, "peer"))?;
    let undone = undo("make", "undo-make-2");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");

    // It wrote over what alice wrote, and made what she deleted once more.
    for (tx, id, is_deletion) in [("rename", "a", false), ("delete", "b", true)] {
        let ctx = fixture.context("alice", tx);
        if is_deletion {
            ctx.emit_del(&node(id, "scene", id))
                .map_err(command_error)?;
        } else {
            ctx.emit_set(&node(id, "scene", "hers"))
                .map_err(command_error)?;
        }
        drop(ctx);
        flush()?;
        let theirs = node(id, "scene", "theirs");
        show(MEvent::from_item(&theirs, MEventType::SET, "peer"))?;
        anyhow::ensure!(blocked(tx, &format!("list-{tx}"))?);
        let undone = undo(tx, &format!("undo-{tx}"));
        anyhow::ensure!(
            matches!(&undone, Err(why) if why.contains("no recorded edit")),
            "{undone:?}"
        );
        anyhow::ensure!(fixture.node(id)?.name == "theirs");
    }
    // It removed what alice wrote.
    let theirs = node("a", "scene", "theirs");
    show(MEvent::from_item(&theirs, MEventType::DEL, "peer"))?;
    let undone = undo("rename", "undo-rename-2");
    anyhow::ensure!(undone.is_err(), "{undone:?}");
    anyhow::ensure!(fixture.node("a").is_err());
    Ok(())
}

/// What the history says is gone, however often it went and came.
pub fn a_row_that_is_gone_is_found_once() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let gone = || -> anyhow::Result<Vec<String>> {
        fixture.backend.flush().map_err(anyhow::Error::msg)?;
        let gone = fixture
            .provider
            .gone_without_command(UndoScene::ENTITY_NAME_STATIC, 0, None)
            .map_err(anyhow::Error::msg)?;
        gone.iter()
            .map(|row| {
                let id = row.last.item.get("id").and_then(|id| id.as_str());
                id.map(Into::into).ok_or_else(|| anyhow::anyhow!("no id"))
            })
            .collect()
    };
    let scene = |id: &str| UndoScene {
        id: id.into(),
        name: id.into(),
    };
    for _ in 0..2 {
        for id in ["away", "back"] {
            fixture.server.set(&scene(id))?;
            fixture.server.del(&scene(id))?;
        }
    }
    fixture.server.set(&scene("back"))?;
    let found = gone()?;
    anyhow::ensure!(found == ["away"], "{found:?}");
    Ok(())
}

/// Gives the name of every case to the macro `$run`.
#[macro_export]
macro_rules! for_each_undo_case {
    ($run:ident) => {
        $run! {
            alice_undoes_move_after_restart_and_preserves_bobs_rename
            later_same_entity_edit_rejects_entire_undo_without_writes
            undo_enforces_authenticated_author_for_reads_and_writes
            deletion_undo_resurrects_entities_and_original_relationship_ids
            undo_creation_cannot_cascade_delete_a_newer_child
            sequential_undo_walks_the_users_stack_after_restart
            incomplete_transaction_remains_ineligible_after_restart
            concurrent_undo_applies_once
            saga_retains_verified_actor_and_delays_completion_until_causal_work_finishes
            mixed_authors_and_legacy_history_are_not_undo_authority
            undo_cannot_rewrite_a_newer_owning_parent_or_remove_a_new_ensured_child
            active_and_invalid_undo_requests_publish_no_inverse_writes
            ordinary_entity_writes_cannot_forge_undo_receipts
            late_causal_writes_do_not_reorder_the_originating_user_actions
            non_owning_reference_survives_target_deletion_and_blocks_missing_target_restoration
            undo_target_creation_cannot_break_a_later_non_owning_reference
            startup_boundary_is_durable_and_excludes_old_transactions_without_rewriting_history
            range_undo_reverses_overlapping_edits_and_persists_all_receipts
            foreign_edit_blocks_older_prefix_and_is_visible_without_partial_writes
            range_revalidates_stale_and_invalid_selections
            older_prefix_can_restore_a_dependency_missing_from_latest_undo
            entity_opt_in_excludes_presence_and_blocks_mixed_transactions_without_partial_undo
            live_undo_metadata_waits_for_completion_and_tracks_foreign_writes
            cold_metadata_hydrates_200_transactions_and_refills_after_undo
            live_field_diffs_coalesce_writes_and_keep_deleted_entity_fields
            a_change_of_a_row_in_a_partition_is_undone
            one_undo_spans_partitions_and_shared_rows_as_one_whole
            a_command_on_root_that_writes_only_partitions_can_be_undone
            an_undo_asked_for_in_a_partition_reaches_every_row
            a_later_edit_in_one_partition_refuses_the_whole_undo
            an_edit_in_another_partition_blocks_nothing
            a_row_of_a_partition_that_is_gone_is_not_called_edited
            a_row_that_was_not_loaded_is_not_called_edited
            a_row_that_changed_its_partition_goes_back
            a_row_that_was_routed_elsewhere_is_undone_where_it_is
            an_edit_that_arrives_while_the_undo_reads_is_kept
            an_edit_that_arrives_while_the_undo_writes_comes_after_it
            an_edit_that_gets_its_place_while_the_undo_reads_is_seen
            an_undo_steps_aside_to_read
            an_undo_whose_id_is_taken_while_it_reads_is_refused
            an_edit_queued_behind_others_comes_after_the_undo_too
            an_undo_that_waits_for_the_disk_keeps_no_partition_waiting
            an_edit_right_after_an_undo_is_the_last_one
            memory_and_log_agree_after_undos_among_edits
            a_rule_over_the_rows_of_one_partition_is_checked_there
            a_row_in_a_partition_keeps_what_it_belongs_to
            a_restored_row_is_there_before_another_is_made_for_it
            an_undo_can_close_the_partition_it_writes_in
            what_a_creation_made_in_partitions_goes_with_it
            a_creation_made_again_or_in_a_closed_partition_is_undone
            a_creation_and_a_change_of_what_it_made_in_one_command_are_undone
            what_only_the_server_wrote_later_goes_and_is_named
            what_happens_while_an_undo_reads_where_rows_come_from_counts
            a_row_on_its_way_to_a_partition_counts
            an_undo_of_a_deletion_names_what_it_cannot_bring_back
            an_edit_from_before_a_type_grew_fields_is_undone
            a_row_that_somebody_made_does_not_go_with_a_creation
            an_edit_that_began_before_a_creation_is_not_undone_with_it
            a_value_that_no_edit_left_is_not_undone
            a_deletion_that_takes_a_row_that_nothing_stores_is_undone
            rows_that_nothing_stores_go_with_a_creation
            an_undo_of_a_deletion_waits_for_what_goes_with_it
            an_undo_asks_the_history_as_often_for_many_rows_as_for_one
            a_deletion_in_a_range_loses_only_what_went_with_it
            a_room_that_a_person_wrote_in_is_not_closed_by_an_undo
            a_room_that_only_the_server_wrote_in_goes_with_its_creation
            what_a_person_writes_in_a_room_while_its_undo_reads_is_kept
            a_write_in_a_room_that_an_undo_is_closing_is_refused
            a_removal_of_what_a_creation_made_is_a_later_change
            an_undo_that_the_store_takes_in_part_says_so
            what_an_undo_wrote_before_a_refusal_is_in_memory_too
            a_row_that_an_undo_took_out_of_a_room_stays_out_after_a_crash
            an_undo_in_a_room_that_failed_is_refused
            an_undo_opens_a_room_that_rows_wait_for
            a_history_that_begins_while_an_undo_reads_counts
            a_transaction_that_left_nothing_is_undone_once
            an_undo_leaves_what_another_node_wrote
            a_row_of_another_node_that_comes_while_an_undo_reads_stays
            a_row_that_is_gone_is_found_once
            a_range_does_not_bring_an_edge_back_to_a_row_that_it_removes
            a_range_over_an_edit_of_anothers_row_does_not_take_the_row
            a_routed_row_of_another_keeps_its_room_open
            what_another_put_under_an_ensured_row_stays
            the_list_of_an_owner_without_a_row_that_went_is_stored
            what_stays_in_another_room_keeps_what_it_belongs_to
            an_edge_comes_back_only_beside_its_end
            a_write_in_another_room_waits_for_an_undo_that_removes_a_row
            a_row_that_a_range_moves_back_does_not_go_with_where_it_was
            a_row_that_a_range_sets_back_and_takes_along_is_removed
            a_row_that_refers_into_another_room_comes_back
        }
    };
}
