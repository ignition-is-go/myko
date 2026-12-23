//! A service's durable position in the shared log, for its sagas.
//!
//! The position is the highest id the service's tail has read plus the ids
//! below it whose rows had not committed yet, as [`TailGaps`] tracks them: a
//! row that commits behind a later id is still owed to the sagas. A position
//! is saved only once the sagas have handled every event it covers and the
//! server's own writes are committed, so a restart hands the sagas at least
//! every row they had not handled.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use ::postgres::{Client, Transaction, fallible_iterator::FallibleIterator as _};
use myko::{
    event::MEvent,
    saga::SagaRegistration,
    server::{MykoServerContext, Persister as _},
};
use tracing::{error, info, warn};

use super::{
    PostgresProducerHandle, qi,
    schema::{create_saga_cursors, relation_exists, saga_cursors_table},
    tail_gaps::TailGaps,
};
use crate::saga_progress::{Checkpoint, SagaProgress};

/// Least time between saved positions while the tail moves.
const SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// What a consumer needs to keep a service's saga cursor.
pub struct SagaCursorSetup {
    pub service: String,
    pub progress: Arc<SagaProgress>,
    /// This server's producer, flushed before a save so the cursor never
    /// passes a reaction whose writes are still queued.
    pub producer: Option<PostgresProducerHandle>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Position {
    watermark: i64,
    pending: Vec<i64>,
}

struct CursorSql {
    table: String,
    create: String,
    load: String,
    absent: String,
    replay: String,
    start: String,
    save: String,
}

impl CursorSql {
    fn new(table: &str) -> Self {
        let events = qi(table);
        let cursors = qi(&saga_cursors_table(table));
        Self {
            table: saga_cursors_table(table),
            create: create_saga_cursors(&cursors),
            load: format!("SELECT watermark, pending FROM {cursors} WHERE service = $1"),
            absent: format!(
                "SELECT p FROM unnest($1::bigint[]) AS p WHERE NOT EXISTS (SELECT 1 FROM {events} e WHERE e.id = p)"
            ),
            replay: format!(
                "SELECT id, event::text FROM {events} \
                 WHERE ((id > $1 AND id <= $2) OR id = ANY($3)) AND item_type = ANY($4) ORDER BY id ASC"
            ),
            // NOTE(ts): A stored watermark above the log's end means the log was recreated, and
            // the old position would skip its new rows; any other stored row is a process of the
            // same service that started first, and its position stands.
            start: format!(
                "INSERT INTO {cursors} AS c (service, watermark, pending) VALUES ($1, $2, $3) \
                 ON CONFLICT (service) DO UPDATE SET watermark = EXCLUDED.watermark, \
                 pending = EXCLUDED.pending, updated_at = NOW() WHERE c.watermark > EXCLUDED.watermark"
            ),
            // NOTE(ts): Processes of one service share the row. One that is behind may not move it
            // back: the process ahead handled what lies between.
            save: format!(
                "INSERT INTO {cursors} AS c (service, watermark, pending) VALUES ($1, $2, $3) \
                 ON CONFLICT (service) DO UPDATE SET watermark = EXCLUDED.watermark, \
                 pending = EXCLUDED.pending, updated_at = NOW() WHERE c.watermark <= EXCLUDED.watermark"
            ),
        }
    }
}

pub(super) struct SagaCursor {
    service: String,
    progress: Arc<SagaProgress>,
    producer: Option<PostgresProducerHandle>,
    sql: CursorSql,
    saved: Option<Position>,
    in_flight: Option<(Arc<Checkpoint>, Position)>,
    last_request: Option<Instant>,
}

impl SagaCursor {
    pub(super) fn new(setup: SagaCursorSetup, table: &str) -> Self {
        Self {
            service: setup.service,
            progress: setup.progress,
            producer: setup.producer,
            sql: CursorSql::new(table),
            saved: None,
            in_flight: None,
            last_request: None,
        }
    }

    /// Makes sure the cursor table exists. Migration 11 creates it; a server
    /// that opted into a cursor on a database no runner has brought that far
    /// creates it itself, since only cursor-keeping servers read it. Checking
    /// first keeps a role without CREATE working once a runner has made it.
    pub(super) fn ensure_table(&self, client: &mut Client) -> Result<(), ::postgres::Error> {
        if relation_exists(client, &self.sql.table)? {
            return Ok(());
        }
        client.batch_execute(&self.sql.create)
    }

    /// Loads the saved position and opens in `gaps` the ids it still waits on
    /// that have not committed. A service with no saved position, or one
    /// saved past `high_water`, starts at the snapshot. Call it before the
    /// snapshot's rows are read: which deletes they hold depends on the
    /// lowest open id.
    pub(super) fn locate(
        &mut self,
        snapshot: &mut Transaction<'_>,
        high_water: i64,
        gaps: &mut TailGaps,
    ) -> Result<(), ::postgres::Error> {
        let Some(row) = snapshot.query_opt(&self.sql.load, &[&self.service])? else {
            info!(service = %self.service, "Saga cursor starts at the snapshot (high_water={high_water})");
            return Ok(());
        };
        let saved = Position {
            watermark: row.get(0),
            pending: row.get(1),
        };
        if saved.watermark > high_water {
            warn!(
                service = %self.service,
                watermark = saved.watermark,
                high_water,
                "Saga cursor is past the end of the log, which was recreated; it starts at the snapshot"
            );
            return Ok(());
        }
        let now = Instant::now();
        for row in snapshot.query(&self.sql.absent, &[&saved.pending])? {
            let id: i64 = row.get(0);
            gaps.open_range(id, id, now);
        }
        self.saved = Some(saved);
        Ok(())
    }

    /// Hands the sagas every row of their types that `snapshot` shows after
    /// the position [`locate`](Self::locate) loaded, oldest id first. Returns
    /// how many rows were handed over.
    pub(super) fn resume(
        &self,
        snapshot: &mut Transaction<'_>,
        high_water: i64,
        ctx: &MykoServerContext,
    ) -> Result<usize, ::postgres::Error> {
        let Some(saved) = &self.saved else {
            return Ok(0);
        };
        let types = saga_item_types();
        let params: [&(dyn ::postgres::types::ToSql + Sync); 4] =
            [&saved.watermark, &high_water, &saved.pending, &types];
        let mut rows = snapshot.query_raw(&self.sql.replay, params)?;
        let mut replayed = 0_usize;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0);
            let event_json: String = row.get(1);
            match MEvent::from_str_trim(&event_json) {
                Ok(event) => {
                    ctx.react_to_logged(&event);
                    replayed = replayed.saturating_add(1);
                }
                Err(error) => {
                    error!("Invalid postgres event row id={id} for the saga cursor: {error}");
                }
            }
        }
        info!(
            service = %self.service,
            from = saved.watermark,
            to = high_water,
            replayed,
            "Saga cursor handed its sagas the rows committed after it"
        );
        Ok(replayed)
    }

    /// Records where a service without a saved position starts: the snapshot
    /// just loaded, with the ids it could not see yet.
    pub(super) fn start(
        &mut self,
        client: &mut Client,
        high_water: i64,
        gaps: &TailGaps,
    ) -> Result<(), ::postgres::Error> {
        if self.saved.is_some() {
            return Ok(());
        }
        let position = Position {
            watermark: high_water,
            pending: gaps.ids(),
        };
        client.execute(
            &self.sql.start,
            &[&self.service, &position.watermark, &position.pending],
        )?;
        self.saved = Some(position);
        Ok(())
    }

    /// Saves the position of a checkpoint the sagas have reached, then asks
    /// for the next one once the tail has moved. Called from the tail loop
    /// after each pass; a failed save is retried on a later call.
    pub(super) fn tick(&mut self, client: &mut Client, last_seen_id: i64, gaps: &TailGaps) {
        if let Some((checkpoint, position)) = &self.in_flight {
            if !self.progress.reached(checkpoint) {
                return;
            }
            if let Some(producer) = &self.producer
                && let Err(error) = producer.flush()
            {
                warn!(service = %self.service, %error, "Saga cursor waits for this server's writes to commit");
                return;
            }
            if let Err(error) = client.execute(
                &self.sql.save,
                &[&self.service, &position.watermark, &position.pending],
            ) {
                warn!(service = %self.service, %error, "Saga cursor could not be saved; it is retried");
                return;
            }
            self.saved = Some(position.clone());
            self.in_flight = None;
        }
        if self
            .last_request
            .is_some_and(|at| at.elapsed() < SAVE_INTERVAL)
        {
            return;
        }
        self.last_request = Some(Instant::now());
        let position = Position {
            watermark: last_seen_id,
            pending: gaps.ids(),
        };
        if self.saved.as_ref() != Some(&position) {
            self.in_flight = Some((self.progress.request(), position));
        }
    }
}

/// Item types some saga listens to: the only rows a replay hands over.
fn saga_item_types() -> Vec<String> {
    let mut types: Vec<String> = inventory::iter::<SagaRegistration>
        .into_iter()
        .map(|registration| registration.event_entity_type.to_owned())
        .collect();
    types.sort();
    types.dedup();
    types
}
