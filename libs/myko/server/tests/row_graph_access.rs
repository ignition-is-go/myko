//! Row-level read gating over the graph: an unreadable node is
//! indistinguishable from a missing one, so edges touching it, and edges
//! whose own row is unreadable, are invisible to every graph read.
#![allow(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]

use myko::{
    hyphae::{Gettable, scheduler::Domain},
    prelude::GraphQuerying,
    report::ReportContext,
    request::RequestContext,
    server::MykoServerContext,
    wire::{MykoMessage, query::WrappedQuery},
};
use myko_auth::AuthSession;
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};

mod row_access_fixture;
use row_access_fixture::{
    Policy, RlScene, RlSceneLink, TestResult, connect, fixture, identity, next_message, send,
};

fn reader(ctx: &MykoServerContext, who: &str) -> TestResult<ReportContext> {
    let request = RequestContext::from_client(format!("tx-{who}").into(), who.into(), ctx.host_id)
        .with_auth(Some(AuthSession::new(identity(who)?, Arc::new(Policy))));
    Ok(ReportContext::new(Arc::new(request), Arc::new(ctx.clone())))
}

fn ids<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> BTreeSet<String> {
    items.into_iter().map(|id| id.as_ref().to_owned()).collect()
}

#[tokio::test]
async fn ids_counts_and_exists_reflect_visible_edges_only() -> TestResult {
    let f = fixture().await?;
    let ctx = f.server.ctx();
    let alice = reader(&ctx, "alice")?;
    let dana = reader(&ctx, "dana")?;

    // a1-b1 ends at b1, which alice cannot read.
    assert_eq!(
        ids(alice.edges::<RlSceneLink>().from_ids(&"a1".into())?),
        ids(["a1-a2"])
    );
    assert_eq!(alice.edges::<RlSceneLink>().count_from(&"a1".into())?, 1);
    assert!(
        !alice
            .edges::<RlSceneLink>()
            .exists_between(&"a1".into(), &"b1".into())?
    );
    assert_eq!(alice.edges::<RlSceneLink>().count_to(&"a3".into())?, 0);
    // a3-a2-b joins readable scenes, but its own row lives in project b.
    assert!(!alice.edges::<RlSceneLink>().exists_from(&"a3".into())?);
    assert!(
        alice
            .edges::<RlSceneLink>()
            .between(&"a3".into(), &"a2".into())?
            .is_empty()
    );

    assert_eq!(
        ids(dana.edges::<RlSceneLink>().from_ids(&"a1".into())?),
        ids(["a1-a2", "a1-b1"])
    );
    assert_eq!(dana.edges::<RlSceneLink>().count_to(&"a3".into())?, 1);
    assert!(
        dana.edges::<RlSceneLink>()
            .exists_between(&"a3".into(), &"a2".into())?
    );
    Ok(())
}

#[tokio::test]
async fn traversal_does_not_pass_through_an_unreadable_node() -> TestResult {
    let f = fixture().await?;
    let ctx = f.server.ctx();
    let walk = |who: &str| -> TestResult<BTreeSet<String>> {
        let result = reader(&ctx, who)?
            .traverse::<RlSceneLink>()
            .start("a1".into())
            .max_depth(4)
            .max_nodes(16)
            .execute()?;
        Ok(ids(result.nodes.iter().map(|node| node.id.clone())))
    };
    // a3 is readable to alice but reachable only through b1.
    assert_eq!(walk("alice")?, ids(["a2"]));
    assert_eq!(walk("dana")?, ids(["a2", "b1", "a3"]));
    assert!(
        !reader(&ctx, "alice")?
            .traverse::<RlSceneLink>()
            .start("a1".into())
            .max_depth(4)
            .max_nodes(16)
            .is_reachable_to(&"a3".into())?
    );
    Ok(())
}

#[tokio::test]
async fn a_watch_tracks_endpoints_becoming_readable() -> TestResult {
    let f = fixture().await?;
    let ctx = f.server.ctx();
    let alice = reader(&ctx, "alice")?;
    let watched = alice.edges::<RlSceneLink>().watch_from(&"a1".into())?;
    let count = alice
        .edges::<RlSceneLink>()
        .watch_count_from(&"a1".into())?;
    assert_eq!(ids(watched.keys_snapshot()), ids(["a1-a2"]));
    assert_eq!(count.get(), 1);

    // Moving b1 into project a makes it, and so a1-b1, readable to alice.
    ctx.set(&RlScene {
        id: "b1".into(),
        project_id: "a".into(),
        name: "b1".into(),
    })?;
    // Another test's drain can be the one that delivers this.
    Domain::root().flush();
    assert_eq!(ids(watched.keys_snapshot()), ids(["a1-a2", "a1-b1"]));
    assert_eq!(count.get(), 2);
    Ok(())
}

#[tokio::test]
async fn a_graph_query_subscription_returns_visible_edges_only() -> TestResult {
    let f = fixture().await?;
    let mut alice = connect(&f, "alice").await?;
    send(
        &mut alice,
        &MykoMessage::Query(WrappedQuery {
            query: json!({ "tx": "links", "endpoint": "a1" }),
            query_id: "RlSceneLinkGraphFrom".into(),
            query_item_type: "RlSceneLink".into(),
            window: None,
        }),
    )
    .await?;
    loop {
        let MykoMessage::QueryResponse(response) = next_message(&mut alice).await? else {
            continue;
        };
        if &*response.tx != "links" {
            continue;
        }
        let seen = ids(response.upserts.iter().map(|wrapped| wrapped.item.id()));
        assert_eq!(seen, ids(["a1-a2"]));
        return Ok(());
    }
}
