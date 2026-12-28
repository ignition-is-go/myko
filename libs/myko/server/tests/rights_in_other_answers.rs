//! Built-in reports and commands whose answers name rows. Each names only
//! rows that its caller may read.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::missing_panics_doc
)]

mod row_access_fixture;

use std::{collections::BTreeSet, sync::Arc};

use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    entities::framework_reports::{EventsForTransaction, GetInterruptedCommands, GetPersistHealth},
    graph::EntityRef,
    hyphae::{Cell, CellImmutable, Gettable as _, scheduler::Domain},
    prelude::Reporting as _,
    report::ReportContext,
    request::RequestContext,
    server::{
        CommittedHistoryEvent, EventRecord, HandlerRegistry, HistoryEntityKey, HistoryPage,
        HistoryReplayProvider, InterruptedCommand, MykoServerContext, OperationProvenance,
        PersistError, Persister, TransactionHistory,
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType, QueryWindow},
};
use myko_auth::{AuthSession, MykoAuthProvider};
use myko_server::MykoServer;
use row_access_fixture::{
    Fixture, Policy, RlScene, RlSceneLink, TestResult, Tokens, fixture, fixture_on,
    history::MemoryHistory,
    identity,
    link::{SyncRlSceneLinksFrom, SyncRlSceneLinksTo},
    scene::DeleteRlScene,
};

pub mod pair {
    use super::row_access_fixture::scene::{RlScene, RlSceneId};
    use myko::prelude::*;
    /// At most one for two scenes. Only its ends are protected.
    #[myko_item]
    pub struct RlPair {
        pub from_id: RlSceneId,
        pub to_id: RlSceneId,
    }
    #[myko_edge]
    impl GraphEdge for RlPair {
        type Ends = Directed<ConcreteEndpoint<RlScene>, ConcreteEndpoint<RlScene>>;
        const PAIR_POLICY: PairPolicy = PairPolicy::Unique;
        fn ends(&self) -> (RlSceneId, RlSceneId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
use pair::{EnsureRlPair, RlPair};

pub mod hold {
    use super::row_access_fixture::scene::{RlScene, RlSceneId};
    use myko::prelude::*;
    /// Keeps the scene that it starts at from being deleted.
    #[myko_item]
    pub struct RlHold {
        pub from_id: RlSceneId,
        pub to_id: RlSceneId,
    }
    #[myko_edge]
    impl GraphEdge for RlHold {
        type Ends = Directed<ConcreteEndpoint<RlScene>, ConcreteEndpoint<RlScene>>;
        const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RestrictEndpointDelete;
        fn ends(&self) -> (RlSceneId, RlSceneId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}

fn request(ctx: &MykoServerContext, who: &str) -> Arc<RequestContext> {
    let mut identity = identity(who).unwrap();
    identity.user_id = Some(who.into());
    let session = AuthSession::new(identity, Arc::new(Policy));
    Arc::new(
        RequestContext::from_client("tx".into(), who.into(), ctx.host_id).with_auth(Some(session)),
    )
}

fn reader(f: &Fixture, who: &str) -> ReportContext {
    let ctx = f.server.ctx();
    ReportContext::new(request(&ctx, who), Arc::new(ctx))
}

fn run<C: CommandHandler>(f: &Fixture, who: &str, command: C) -> Result<C::Result, CommandError> {
    let ctx = f.server.ctx();
    command.execute(CommandContext::new(
        "test".into(),
        request(&ctx, who),
        Arc::new(ctx),
    ))
}

fn scene(id: &str, project: &str) -> RlScene {
    RlScene {
        id: id.into(),
        project_id: project.into(),
        name: id.into(),
    }
}

fn pair(id: &str, from: &str, to: &str) -> RlPair {
    RlPair {
        id: id.into(),
        from_id: from.into(),
        to_id: to.into(),
    }
}

#[tokio::test]
async fn an_occupied_pair_does_not_name_an_edge_out_of_reach() -> TestResult {
    let f = fixture().await?;
    f.server.ctx().set(&pair("taken", "a1", "b1"))?;
    let ensure = || EnsureRlPair {
        edge: pair("new", "a1", "b1"),
    };
    let refused = run(&f, "alice", ensure()).expect_err("the pair is occupied");
    assert!(!refused.message.contains("taken"), "{}", refused.message);
    // Who reads both ends gets the edge that is there.
    let there = run(&f, "dana", ensure()).unwrap();
    assert_eq!((&*there.id.to_string(), there.created), ("taken", false));
    Ok(())
}

#[tokio::test]
async fn a_refused_delete_does_not_name_an_edge_out_of_reach() -> TestResult {
    let f = fixture().await?;
    f.server.ctx().set(&hold::RlHold {
        id: "holding".into(),
        from_id: "a1".into(),
        to_id: "b1".into(),
    })?;
    let delete = DeleteRlScene { id: "a1".into() };
    let refused = run(&f, "alice", delete).expect_err("an edge joins it");
    assert!(
        refused.message.contains("cannot delete"),
        "{}",
        refused.message
    );
    assert!(!refused.message.contains("holding"), "{}", refused.message);
    Ok(())
}

#[tokio::test]
async fn a_sync_of_edges_counts_and_changes_what_its_caller_sees() -> TestResult {
    let f = fixture().await?;
    let sync = |who: &str| {
        run(
            &f,
            who,
            SyncRlSceneLinksFrom {
                endpoint: "a1".into(),
                scope: None,
                edges: Vec::<RlSceneLink>::new(),
            },
        )
    };
    let done = sync("alice").unwrap();
    assert_eq!((done.deleted, done.unchanged), (1, 0));
    assert!(f.stored("RlSceneLink", "a1-a2").is_none());
    assert!(f.stored("RlSceneLink", "a1-b1").is_some());
    let done = run(
        &f,
        "alice",
        SyncRlSceneLinksTo {
            endpoint: "a3".into(),
            scope: None,
            edges: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(done.deleted, 0);
    assert!(f.stored("RlSceneLink", "b1-a3").is_some());
    let done = sync("admin").unwrap();
    assert_eq!(done.deleted, 1);
    assert!(f.stored("RlSceneLink", "a1-b1").is_none());
    Ok(())
}

type EventsAnswer = Cell<Arc<Result<Vec<MEvent>, String>>, CellImmutable>;

/// A history in which every event is one transaction of the user that asks.
struct OneTransaction(MemoryHistory);

impl HistoryReplayProvider for OneTransaction {
    fn committed_history_event(&self) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
        self.0.committed_history_event()
    }
    fn entity_history_page(
        &self,
        key: &HistoryEntityKey,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        self.0.entity_history_page(key, window)
    }
    fn replay_to_store(
        &self,
        until: &str,
        handlers: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        self.0.replay_to_store(until, handlers)
    }
    fn user_transaction_history(
        &self,
        user: &myko::identity::UserId,
        tx: &str,
        _: &[Arc<str>],
    ) -> Result<TransactionHistory, String> {
        let provenance = OperationProvenance {
            request_tx: tx.into(),
            actor_user_id: Some(user.clone()),
            undo_of_tx: None,
            unverified_client_id: None,
            command_id: "test".into(),
            lineage: Vec::new(),
        };
        Ok(TransactionHistory {
            transaction_id: tx.into(),
            records: self
                .0
                .events()
                .into_iter()
                .map(|event| EventRecord {
                    event,
                    provenance: Some(provenance.clone()),
                })
                .collect(),
            changes: Vec::new(),
            already_undone: false,
            complete: true,
            interrupted: false,
            predates_undo_boundary: false,
        })
    }
}

#[tokio::test]
async fn the_events_of_a_transaction_are_judged_by_their_rows() -> TestResult {
    let history = Arc::new(OneTransaction(MemoryHistory::default()));
    let server = MykoServer::builder()
        .with_history_replay(history.clone())
        .build();
    let provider = MykoAuthProvider::new(Arc::new(Tokens), Arc::new(Policy));
    let f = fixture_on(provider, server).await?;
    let ctx = f.server.ctx();
    for (id, project) in [("a1", "a"), ("a2", "a"), ("b1", "b")] {
        history.0.record(&scene(id, project), MEventType::SET);
    }
    // Two rows are gone, one from each project.
    for (id, project) in [("a-gone", "a"), ("b-gone", "b")] {
        history.0.record(&scene(id, project), MEventType::SET);
        history.0.record(&scene(id, project), MEventType::DEL);
    }
    let answer = |who: &str| {
        reader(&f, who).report(EventsForTransaction {
            transaction_id: "t".into(),
        })
    };
    let rows = |answer: &EventsAnswer| -> Vec<String> {
        let events = answer.get();
        let events = events.as_ref().as_ref().unwrap();
        events
            .iter()
            .map(|event| event.item.get("id").unwrap().as_str().unwrap().to_owned())
            .collect()
    };
    let (alice, bob, admin) = (answer("alice"), answer("bob"), answer("admin"));
    assert_eq!(rows(&alice), ["a1", "a2", "a-gone", "a-gone"]);
    assert_eq!(rows(&bob), ["b1", "b-gone", "b-gone"]);
    assert_eq!(rows(&admin).len(), 7);

    ctx.set(&scene("a2", "b"))?;
    Domain::root().flush();
    assert_eq!(rows(&alice), ["a1", "a-gone", "a-gone"]);
    assert_eq!(rows(&answer("alice")), ["a1", "a-gone", "a-gone"]);
    Ok(())
}

/// A store that a crash left with one command that is not whole.
struct Interrupted;

impl Persister for Interrupted {
    fn persist(&self, _: MEvent) -> Result<(), PersistError> {
        Ok(())
    }
    fn supports_provenance(&self) -> bool {
        true
    }
    fn interrupted(&self) -> Vec<InterruptedCommand> {
        let row = |entity_type: &str, id: &str| EntityRef {
            entity_type: entity_type.into(),
            id: id.into(),
        };
        vec![InterruptedCommand {
            id: "c".into(),
            command: "Command".into(),
            transaction_id: "t".into(),
            user_id: None,
            rows: vec![
                row("RlScene", "a1"),
                row("RlScene", "b1"),
                row("RlScene", "gone"),
                row("NobodyKnowsThis", "x"),
            ],
            seen: false,
        }]
    }
}

#[tokio::test]
async fn an_interrupted_command_names_the_rows_that_its_reader_may_read() -> TestResult {
    let server = MykoServer::builder()
        .with_default_persister(Arc::new(Interrupted))
        .build();
    let provider = MykoAuthProvider::new(Arc::new(Tokens), Arc::new(Policy));
    let f = fixture_on(provider, server).await?;
    let rows = |who: &str| -> BTreeSet<String> {
        let commands = reader(&f, who).report(GetInterruptedCommands {}).get();
        let command = commands.first().expect("a command");
        command.rows.iter().map(|row| row.id.to_string()).collect()
    };
    assert_eq!(rows("alice"), BTreeSet::from(["a1".to_owned()]));
    assert_eq!(rows("bob"), BTreeSet::from(["b1".to_owned()]));
    Ok(())
}

/// The text of a store error can name rows. The counts and the state are for
/// everybody.
#[tokio::test]
async fn the_text_of_a_store_error_is_for_who_has_no_row_limits() -> TestResult {
    let f = fixture().await?;
    let health = f.server.ctx().persist_health();
    health.record_error("persist failed for RlScene b1".into());
    let whole = ReportContext::new(
        Arc::new(RequestContext::internal(
            "health".into(),
            f.server.host_id,
            "test",
        )),
        Arc::new(f.server.ctx()),
    );
    for (ctx, told) in [
        (reader(&f, "alice"), None),
        (reader(&f, "admin"), Some("persist failed for RlScene b1")),
        (whole, Some("persist failed for RlScene b1")),
    ] {
        let got = ctx.report(GetPersistHealth {}).get();
        assert_eq!(got.last_error.as_deref(), told);
        assert_eq!((got.total_errors, got.healthy), (1, false));
    }
    Ok(())
}
