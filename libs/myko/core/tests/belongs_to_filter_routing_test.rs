//! End-to-end test: `In` on a real `#[belongs_to]` field (`Seat.venue_id`
//! -> `Venue`) routes through `BelongsToSourceIndex` and returns correct,
//! reactive results — the spec §4 hard requirement, exercised against
//! macro-built entities rather than the registration.rs-internal test
//! fixtures. Full routing-metrics verification (proving it's index-served,
//! not a scan) is covered separately alongside the rest of the phase-1
//! acceptance criteria.

#![allow(
    clippy::expect_used,
    reason = "Query setup must succeed before testing live updates."
)]

use std::sync::Arc;

use myko::{
    hyphae::{Gettable, Materialize},
    prelude::AnyItem,
    query::IdFilter,
    server::{HandlerRegistry, MykoServerContext, RelationshipManager, persister::PersisterRouter},
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use uuid::Uuid;
use venue::{GetSeatsByIds, GetSeatsByQuery, Seat, SeatQuery, VenueId};

mod venue;

#[allow(unused_imports, reason = "the item macros in `venue` resolve their paths from this crate's root")]
use myko::*;

fn make_ctx() -> MykoServerContext {
    MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(PersisterRouter::default()),
        Arc::new(myko::search::SearchIndex::new()),
        myko::server::MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    )
}

fn insert_client(ctx: &MykoServerContext, id: &str, venue_id: &str) {
    let client = Seat {
        id: id.into(),
        venue_id: VenueId::from(Arc::<str>::from(venue_id)),
        label: None,
        held_until: None,
    };
    let event = MEvent::from_item(&client, MEventType::SET, &format!("tx-{id}"));
    assert!(ctx.apply_event_batch(vec![event]).is_ok());
}

fn delete_client(ctx: &MykoServerContext, id: &str, venue_id: &str) {
    let client = Seat {
        id: id.into(),
        venue_id: VenueId::from(Arc::<str>::from(venue_id)),
        label: None,
        held_until: None,
    };
    let event = MEvent::from_item(&client, MEventType::DEL, &format!("tx-delete-{id}"));
    assert!(ctx.apply_event_batch(vec![event]).is_ok());
}

fn request(ctx: &MykoServerContext, tx: &str) -> Arc<myko::request::RequestContext> {
    Arc::new(myko::request::RequestContext::from_node(
        Arc::from(tx),
        Arc::from("client-1"),
        ctx.host_id,
    ))
}

/// hyphae's scheduler tick queue is process-wide, so tests in this binary
/// that assert on reactive propagation timing can perturb each other when
/// run concurrently (the default) — see the matching helper (and full
/// rationale) in `query_cache_leak_test.rs`.
fn scheduler_test_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn in_filter_on_belongs_to_field_returns_the_union() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");
    insert_client(&ctx, "c2", "server-B");
    insert_client(&ctx, "c3", "server-C"); // not in the In set

    let filter = SeatQuery {
        venue_id: Some(IdFilter::In(vec![
            VenueId::from(Arc::<str>::from("server-A")),
            VenueId::from(Arc::<str>::from("server-B")),
        ])),
        ..Default::default()
    };
    let cell = ctx
        .query_map(GetSeatsByQuery(filter), request(&ctx, "tx-1"))
        .expect("client query builds");
    assert_eq!(
        cell.snapshot().len(),
        2,
        "must return exactly server-A and server-B's clients"
    );
}

#[test]
fn in_filter_on_belongs_to_field_stays_reactive() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");

    let filter = SeatQuery {
        venue_id: Some(IdFilter::In(vec![
            VenueId::from(Arc::<str>::from("server-A")),
            VenueId::from(Arc::<str>::from("server-B")),
        ])),
        ..Default::default()
    };
    let cell = ctx
        .query_map(GetSeatsByQuery(filter), request(&ctx, "tx-1"))
        .expect("client query builds");
    assert_eq!(cell.snapshot().len(), 1);

    // A new client under server-B (also in the In set) must appear.
    insert_client(&ctx, "c2", "server-B");
    assert_eq!(cell.snapshot().len(), 2);

    // A new client under a server NOT in the In set must not appear.
    insert_client(&ctx, "c3", "server-C");
    assert_eq!(cell.snapshot().len(), 2);
}

#[test]
fn eq_filter_on_belongs_to_field_still_works() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");
    insert_client(&ctx, "c2", "server-B");

    let filter = SeatQuery {
        venue_id: Some(IdFilter::Eq(VenueId::from(Arc::<str>::from("server-A")))),
        ..Default::default()
    };
    let cell = ctx
        .query_map(GetSeatsByQuery(filter), request(&ctx, "tx-1"))
        .expect("client query builds");
    assert_eq!(cell.snapshot().len(), 1);
}

#[test]
fn retained_filtered_query_items_propagate_deletion() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");

    let filter = SeatQuery {
        venue_id: Some(IdFilter::Eq(VenueId::from(Arc::<str>::from("server-A")))),
        ..Default::default()
    };
    let live_request = request(&ctx, "tx-live-delete");
    let untyped = ctx
        .query_map_untyped(GetSeatsByQuery(filter.clone()), live_request.clone())
        .expect("untyped client query builds");
    let live = ctx
        .query_map(GetSeatsByQuery(filter.clone()), live_request)
        .expect("typed client query builds");
    let items = live.items().materialize();
    assert_eq!(items.get().len(), 1);

    delete_client(&ctx, "c1", "server-A");

    let snapshot = ctx.query_snapshot(
        GetSeatsByQuery(filter),
        request(&ctx, "tx-snapshot-delete"),
    );
    assert_eq!(
        snapshot.len(),
        0,
        "the store snapshot must observe the delete"
    );
    assert_eq!(
        untyped.snapshot().len(),
        0,
        "the untyped live query must propagate the delete"
    );
    assert_eq!(
        items.get().len(),
        0,
        "the retained filtered live query must propagate the delete"
    );
}

/// Regression: an UPDATE to a non-FK field of an item already in a routed
/// bucket must propagate through the filtered view (rship's dynamic-anchor
/// "value flip doesn't propagate" failure shape, 2026-07-18).
#[test]
fn update_to_non_fk_field_propagates_through_routed_view() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");

    let filter = SeatQuery {
        venue_id: Some(IdFilter::Eq(VenueId::from(Arc::<str>::from("server-A")))),
        ..Default::default()
    };
    let cell = ctx
        .query_map(GetSeatsByQuery(filter), request(&ctx, "tx-1"))
        .expect("client query builds");
    let snap = cell.snapshot();
    assert_eq!(snap.len(), 1);

    // Update c1 in place: same venue_id (FK unchanged), new label.
    let updated = Seat {
        id: "c1".into(),
        venue_id: VenueId::from(Arc::<str>::from("server-A")),
        label: Some("10.0.0.9".into()),
        held_until: None,
    };
    let event = MEvent::from_item(&updated, MEventType::SET, "tx-upd");
    assert!(ctx.apply_event_batch(vec![event]).is_ok());

    let snap = cell.snapshot();
    assert_eq!(snap.len(), 1, "item must remain in the view");
    let item = snap.first().map(|entry| entry.1.clone());
    assert!(item.is_some(), "expected routed item");
    let Some(item) = item else {
        return;
    };
    let any_ref: &dyn std::any::Any = item.as_ref().as_any();
    let client = any_ref.downcast_ref::<Seat>();
    assert!(client.is_some(), "downcast Seat");
    let Some(client) = client else {
        return;
    };
    assert_eq!(
        client.label.as_deref(),
        Some("10.0.0.9"),
        "update to non-FK field must propagate through the routed filtered view"
    );
}

/// A value-based query pinning `id` must route through the store's per-id
/// cells (primary-key route), stay reactive to later inserts of ids in the
/// set, and let secondary pinned fields narrow the id-selected rows.
#[test]
fn id_filter_routes_through_per_id_cells_and_stays_reactive() {
    use venue::SeatId;

    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");
    insert_client(&ctx, "c2", "server-B");

    let filter = SeatQuery {
        id: Some(IdFilter::In(vec![
            SeatId::from(Arc::<str>::from("c1")),
            SeatId::from(Arc::<str>::from("c3")),
        ])),
        ..Default::default()
    };
    let cell = ctx
        .query_map(GetSeatsByQuery(filter), request(&ctx, "tx-id-1"))
        .expect("id-routed client query builds");
    assert_eq!(cell.snapshot().len(), 1);

    // An id in the set inserted AFTER subscription must appear.
    insert_client(&ctx, "c3", "server-C");
    assert_eq!(cell.snapshot().len(), 2);

    // An id outside the set never appears.
    insert_client(&ctx, "c4", "server-A");
    assert_eq!(cell.snapshot().len(), 2);

    // id + belongs_to combined: id wins the route, venue_id narrows.
    let narrowed = SeatQuery {
        id: Some(IdFilter::In(vec![
            SeatId::from(Arc::<str>::from("c1")),
            SeatId::from(Arc::<str>::from("c2")),
        ])),
        venue_id: Some(IdFilter::Eq(VenueId::from(Arc::<str>::from("server-B")))),
        ..Default::default()
    };
    let cell = ctx
        .query_map(GetSeatsByQuery(narrowed), request(&ctx, "tx-id-2"))
        .expect("narrowed client query builds");
    let snap = cell.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap.first().map(|entry| entry.0.as_ref()), Some("c2"));
}

#[test]
fn id_query_concurrent_construction_and_same_id_update_never_strands_old_value() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();

    for iteration in 0..1_000 {
        let id = format!("racing-client-{iteration}");
        insert_client(&ctx, &id, "server-old");
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let query_ctx = ctx.clone();
        let query_id = id.clone();
        let query_barrier = barrier.clone();
        let query_thread = std::thread::spawn(move || {
            query_barrier.wait();
            query_ctx.query_map(
                GetSeatsByIds {
                    ids: vec![query_id.into()],
                },
                request(&query_ctx, "tx-race"),
            )
        });
        barrier.wait();
        insert_client(&ctx, &id, "server-new");
        let query = query_thread.join();
        assert!(
            query.is_ok(),
            "query thread panicked at iteration {iteration}"
        );
        let Ok(Ok(query)) = query else {
            assert!(false, "query setup failed at iteration {iteration}");
            return;
        };
        let snapshot = query.snapshot();
        assert_eq!(
            snapshot
                .first()
                .map(|(_, client)| client.venue_id.as_ref()),
            Some("server-new"),
            "query stranded an old value at iteration {iteration}"
        );
    }
}

fn snapshot_ids(ctx: &MykoServerContext, filter: SeatQuery) -> Vec<String> {
    let mut ids: Vec<String> = ctx
        .query_snapshot(GetSeatsByQuery(filter), request(ctx, "tx-snapshot"))
        .iter()
        .map(|client| client.id.to_string())
        .collect();
    ids.sort();
    ids
}

fn on_server(venue_id: &str) -> SeatQuery {
    SeatQuery {
        venue_id: Some(IdFilter::Eq(VenueId::from(Arc::<str>::from(venue_id)))),
        ..Default::default()
    }
}

#[test]
fn snapshot_reads_the_rows_its_route_selects() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");
    insert_client(&ctx, "c2", "server-B");
    insert_client(&ctx, "c3", "server-A");

    assert_eq!(snapshot_ids(&ctx, on_server("server-A")), ["c1", "c3"]);
    assert_eq!(
        snapshot_ids(
            &ctx,
            SeatQuery {
                id: Some(IdFilter::In(vec![
                    Arc::<str>::from("c2").into(),
                    Arc::<str>::from("c2").into(),
                    Arc::<str>::from("missing").into(),
                ])),
                ..Default::default()
            }
        ),
        ["c2"]
    );
    // The id route selects c1 and c2; the server filter still rejects c2.
    assert_eq!(
        snapshot_ids(
            &ctx,
            SeatQuery {
                id: Some(IdFilter::In(vec![
                    Arc::<str>::from("c1").into(),
                    Arc::<str>::from("c2").into(),
                ])),
                ..on_server("server-A")
            }
        ),
        ["c1"]
    );
    let by_ids = ctx.query_snapshot(
        GetSeatsByIds {
            ids: vec![Arc::<str>::from("c3").into(), Arc::<str>::from("c1").into()],
        },
        request(&ctx, "tx-by-ids"),
    );
    assert_eq!(by_ids.len(), 2);
    assert_eq!(snapshot_ids(&ctx, SeatQuery::default()).len(), 3);
}

#[test]
fn snapshot_sees_a_write_made_just_before_it() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    insert_client(&ctx, "c1", "server-A");
    assert_eq!(snapshot_ids(&ctx, on_server("server-A")), ["c1"]);

    insert_client(&ctx, "c2", "server-A");
    assert_eq!(snapshot_ids(&ctx, on_server("server-A")), ["c1", "c2"]);

    insert_client(&ctx, "c1", "server-B");
    assert_eq!(snapshot_ids(&ctx, on_server("server-A")), ["c2"]);
    assert_eq!(snapshot_ids(&ctx, on_server("server-B")), ["c1"]);

    delete_client(&ctx, "c2", "server-A");
    assert!(snapshot_ids(&ctx, on_server("server-A")).is_empty());

    // Inside an open batch the index has not yet seen the write. The
    // snapshot must still see it.
    myko::hyphae::batch(|| {
        insert_client(&ctx, "c3", "server-A");
        insert_client(&ctx, "c1", "server-A");
        assert_eq!(snapshot_ids(&ctx, on_server("server-A")), ["c1", "c3"]);
        assert!(snapshot_ids(&ctx, on_server("server-B")).is_empty());
    });
    assert_eq!(snapshot_ids(&ctx, on_server("server-A")), ["c1", "c3"]);
}

fn client_at(id: &str, venue_id: &str, label: &str) -> Seat {
    Seat {
        id: id.into(),
        venue_id: VenueId::from(Arc::<str>::from(venue_id)),
        label: Some(label.into()),
        held_until: None,
    }
}

/// A belongs_to-routed query with a residual filter on a field that is not
/// a key: an update that changes only that field must take the row out,
/// put it back, and keep it with its new value, live and in a snapshot.
#[test]
fn a_residual_field_change_moves_a_row_in_and_out_of_a_routed_query() {
    let _serial = scheduler_test_serial();
    let ctx = make_ctx();
    let filter = || SeatQuery {
        venue_id: Some(IdFilter::Eq(VenueId::from(Arc::<str>::from("server-A")))),
        label: Some(myko::query::StringFilter::In(vec!["a".into(), "c".into()])),
        ..Default::default()
    };
    let live = ctx
        .query_map_untyped(GetSeatsByQuery(filter()), request(&ctx, "tx-live"))
        .expect("client query builds");
    let address_of = |rows: &[(Arc<str>, Arc<dyn AnyItem>)]| -> Vec<String> {
        rows.iter()
            .filter_map(|(_, row)| row.as_any().downcast_ref::<Seat>())
            .filter_map(|client| client.label.as_deref().map(str::to_owned))
            .collect()
    };
    let snapshot = || -> Vec<String> {
        ctx.query_snapshot(GetSeatsByQuery(filter()), request(&ctx, "tx-snap"))
            .iter()
            .filter_map(|client| client.label.as_deref().map(str::to_owned))
            .collect()
    };
    for (label, expected) in [
        ("a", vec!["a"]),
        ("b", vec![]),
        ("a", vec!["a"]),
        ("c", vec!["c"]),
    ] {
        assert!(ctx.set(&client_at("c1", "server-A", label)).is_ok());
        assert_eq!(
            address_of(&live.snapshot()),
            expected,
            "live, label {label}"
        );
        assert_eq!(snapshot(), expected, "snapshot, label {label}");
    }
}
