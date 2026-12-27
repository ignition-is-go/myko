//! What a search, a traversal and a one-shot query give to a reader. They
//! hold ids and rows that no live query judges for them.
#![allow(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]

use myko::{
    graph::{Direction, GraphClientQueries, GraphClientTraversals, TraversalReportOptions},
    hyphae::{Gettable, MapQuery, MapValuesExt as _, scheduler::Domain},
    item::AnyItem,
    prelude::{QueryBuildArgs, QueryHandler, QueryTestContext, Reporting},
    report::ReportContext,
    request::RequestContext,
    search::EntitySearch,
    server::MykoServerContext,
};
use myko_auth::AuthSession;
use std::{collections::BTreeSet, sync::Arc};

mod row_access_fixture;
use row_access_fixture::{Policy, RlScene, RlSceneLink, TestResult, fixture, identity};

fn request(ctx: &MykoServerContext, who: &str) -> TestResult<Arc<RequestContext>> {
    Ok(Arc::new(
        RequestContext::from_client(format!("tx-{who}").into(), who.into(), ctx.host_id)
            .with_auth(Some(AuthSession::new(identity(who)?, Arc::new(Policy)))),
    ))
}

fn reader(ctx: &MykoServerContext, who: &str) -> TestResult<ReportContext> {
    Ok(ReportContext::new(
        request(ctx, who)?,
        Arc::new(ctx.clone()),
    ))
}

fn scene(id: &str, project: &str, name: &str) -> RlScene {
    RlScene {
        id: id.into(),
        project_id: project.into(),
        name: name.into(),
    }
}

/// Stores `row` and waits until every open answer has heard of it.
fn store(ctx: &MykoServerContext, row: &RlScene) -> TestResult {
    ctx.set(row)?;
    Domain::root().flush();
    Ok(())
}

fn ids<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> BTreeSet<String> {
    items.into_iter().map(|id| id.as_ref().to_owned()).collect()
}

#[tokio::test]
async fn an_open_search_loses_what_leaves_reach() -> TestResult {
    let f = fixture().await?;
    let ctx = f.server.ctx();
    store(&ctx, &scene("a1", "a", "needle"))?;
    store(&ctx, &scene("a2", "a", "needle"))?;
    let search = reader(&ctx, "alice")?.report(EntitySearch::for_type::<RlScene>("needle"));
    assert_eq!(ids(&search.get().ids), ids(["a1", "a2"]));

    store(&ctx, &scene("a2", "b", "needle"))?;
    assert_eq!(ids(&search.get().ids), ids(["a1"]));
    // Who asks now for the first time shares the answer.
    let second = reader(&ctx, "alice")?.report(EntitySearch::for_type::<RlScene>("needle"));
    assert_eq!(ids(&second.get().ids), ids(["a1"]));

    store(&ctx, &scene("a2", "a", "needle"))?;
    assert_eq!(ids(&search.get().ids), ids(["a1", "a2"]));
    Ok(())
}

#[tokio::test]
async fn an_open_traversal_follows_the_reach_of_its_nodes() -> TestResult {
    let f = fixture().await?;
    let ctx = f.server.ctx();
    let options = TraversalReportOptions {
        direction: Direction::Both,
        max_depth: 4,
        max_nodes: 16,
        max_edges: None,
        include_edges: true,
        scope: None,
    };
    let alice = reader(&ctx, "alice")?;
    let from = alice.report(RlSceneLink::traverse_from_report(
        &"a1".into(),
        options.clone(),
    ));
    let to = alice.report(RlSceneLink::traverse_to_report(&"a1".into(), options));
    let reached = || {
        [&from, &to].map(|answer| {
            let answer = answer.get();
            ids(answer
                .nodes
                .iter()
                .map(|node| node.id.clone())
                .chain(answer.edge_ids.iter().cloned()))
        })
    };
    assert_eq!(reached(), [ids(["a2", "a1-a2"]), ids(["a2", "a1-a2"])]);

    // No edge changes here.
    store(&ctx, &scene("a2", "b", "a2"))?;
    assert_eq!(reached(), [ids::<&str>([]), ids::<&str>([])]);
    store(&ctx, &scene("a2", "a", "a2"))?;
    assert_eq!(reached(), [ids(["a2", "a1-a2"]), ids(["a2", "a1-a2"])]);
    Ok(())
}

/// Scenes without their names. Only the build leaves the names out.
#[myko::myko_query(RlScene)]
pub struct NamelessScenes {}

impl QueryHandler for NamelessScenes {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }

    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>>
    where
        Self: Send + Sync + 'static,
    {
        let scenes = ctx
            .query_context
            .registry()
            .get_or_create("RlScene")
            .as_ref()
            .clone()
            .lock();
        Some(scenes.map_values(|_, row: &Arc<dyn AnyItem>| {
            row.as_any().downcast_ref::<RlScene>().map_or_else(
                || row.clone(),
                |row| Arc::new(scene(&row.id, &row.project_id, "")) as Arc<dyn AnyItem>,
            )
        }))
    }
}

#[tokio::test]
async fn a_one_shot_read_gives_what_the_build_gives() -> TestResult {
    let f = fixture().await?;
    let ctx = f.server.ctx();
    for (who, expected) in [
        ("alice", ids(["a1", "a2", "a3"])),
        ("bob", ids(["b1"])),
        ("admin", ids(["a1", "a2", "a3", "b1"])),
    ] {
        let rows = ctx.query_snapshot(NamelessScenes {}, request(&ctx, who)?);
        assert_eq!(ids(rows.iter().map(|row| &row.id)), expected, "{who}");
        assert!(rows.iter().all(|row| row.name.is_empty()), "{who}");
    }
    Ok(())
}

#[tokio::test]
async fn a_one_shot_read_of_a_graph_query_follows_the_readable_edges() -> TestResult {
    let f = fixture().await?;
    let ctx = f.server.ctx();
    let read = |who: &str| -> TestResult<BTreeSet<String>> {
        let edges = ctx.query_snapshot(RlSceneLink::from_query(&"a1".into()), request(&ctx, who)?);
        Ok(ids(edges.iter().map(|edge| &edge.id)))
    };
    // a1-b1 ends at b1.
    assert_eq!(read("alice")?, ids(["a1-a2"]));
    assert_eq!(read("dana")?, ids(["a1-a2", "a1-b1"]));
    assert_eq!(read("bob")?, ids::<&str>([]));
    Ok(())
}
