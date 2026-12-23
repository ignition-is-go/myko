//! The insert pattern of `libs/myko/server/src/postgres.rs` on `main`, against
//! the schema `postgres/schema.rs` migrates to at version 11.

use std::fmt::Write as _;

use postgres::{Client, GenericClient, NoTls, types::ToSql};

use crate::{BenchError, workload::Event};

const SCHEMA: &str = r#"
CREATE TABLE "events" (
    id BIGSERIAL PRIMARY KEY,
    item_type TEXT NOT NULL,
    item_id TEXT NOT NULL,
    change_type TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    tx TEXT NOT NULL,
    source_id TEXT,
    event JSONB NOT NULL
);
CREATE TABLE "events_transactions" (
    tx TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    first_id BIGINT NOT NULL,
    last_id BIGINT NOT NULL
);
CREATE INDEX "events_completed_user_idx" ON "events_transactions" (user_id, first_id DESC);
CREATE FUNCTION "events_notify_insert_fn"() RETURNS trigger AS $$
BEGIN
    PERFORM pg_notify('events', NEW.id::text);
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER "events_notify_insert_trigger" AFTER INSERT ON "events"
    FOR EACH ROW EXECUTE FUNCTION "events_notify_insert_fn"();
CREATE INDEX "events_item_latest_idx" ON "events" (item_type, item_id, id DESC);
CREATE INDEX "events_tx_idx" ON "events" (tx);
ALTER TABLE "events" SET (
    autovacuum_vacuum_insert_scale_factor = 0,
    autovacuum_vacuum_insert_threshold = 1000000,
    autovacuum_analyze_scale_factor = 0,
    autovacuum_analyze_threshold = 1000000,
    autovacuum_freeze_min_age = 0,
    autovacuum_vacuum_cost_limit = 2000
);
CREATE TABLE "events_latest" (
    item_type TEXT NOT NULL,
    item_id TEXT NOT NULL,
    last_id BIGINT NOT NULL,
    change_type TEXT NOT NULL,
    event JSONB NOT NULL,
    PRIMARY KEY (item_type, item_id)
);
CREATE FUNCTION "events_latest_upsert_fn"() RETURNS trigger SET search_path FROM CURRENT AS $$
BEGIN
    INSERT INTO "events_latest" AS l (item_type, item_id, last_id, change_type, event)
    VALUES (NEW.item_type, NEW.item_id, NEW.id, NEW.change_type, NEW.event)
    ON CONFLICT (item_type, item_id) DO UPDATE
    SET last_id = EXCLUDED.last_id, change_type = EXCLUDED.change_type, event = EXCLUDED.event
    WHERE EXCLUDED.last_id > l.last_id;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER "events_latest_upsert_trigger" AFTER INSERT ON "events"
    FOR EACH ROW EXECUTE FUNCTION "events_latest_upsert_fn"();
CREATE INDEX "events_undo_history_idx" ON "events" ((event->'item'->>'transactionId'))
    WHERE item_type = 'TransactionUndo' AND change_type = 'SET';
CREATE INDEX "events_created_at_brin_idx" ON "events" USING brin (created_at);
"#;

const COLUMNS: &str = r#"INSERT INTO "events" (item_type, item_id, change_type, created_at, tx, source_id, event) VALUES "#;

const COMPLETE: &str = r#"WITH done AS (
    SELECT c.tx, c.user_id, c.ord, MIN(e.id) AS first_id, MAX(e.id) AS last_id
    FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS c(tx, user_id, ord)
    JOIN "events" e ON e.tx = c.tx
    GROUP BY c.tx, c.user_id, c.ord
), saved AS (
    INSERT INTO "events_transactions" (tx, user_id, first_id, last_id)
    SELECT DISTINCT ON (tx) tx, user_id, first_id, last_id FROM done ORDER BY tx, ord DESC
    ON CONFLICT (tx) DO UPDATE SET user_id = EXCLUDED.user_id, first_id = EXCLUDED.first_id, last_id = EXCLUDED.last_id
    RETURNING tx
)
SELECT done.tx, done.user_id, done.first_id FROM done ORDER BY done.ord"#;

pub fn connect(url: &str) -> Result<Client, BenchError> {
    let mut client = Client::connect(url, NoTls)?;
    let present: bool = client
        .query_one("SELECT to_regclass('events') IS NOT NULL", &[])?
        .get(0);
    if !present {
        client.batch_execute(SCHEMA)?;
    }
    Ok(client)
}

/// The newest id, which counts rows as long as no insert has failed. A real
/// count would read the whole table into the cache before each run.
pub fn last_id(client: &mut Client) -> Result<u64, BenchError> {
    let id: i64 = client
        .query_one(r#"SELECT coalesce(max(id), 0) FROM "events""#, &[])?
        .get(0);
    Ok(id.try_into()?)
}

fn insert(
    client: &mut impl GenericClient,
    events: &[Event],
    records: &[String],
) -> Result<(), BenchError> {
    let mut sql = COLUMNS.to_owned();
    let mut params: Vec<Box<dyn ToSql + Sync>> = Vec::with_capacity(events.len() * 7);
    for (index, (event, record)) in events.iter().zip(records).enumerate() {
        let base = index * 7;
        let comma = if index == 0 { "" } else { ", " };
        write!(
            sql,
            "{comma}(${}, ${}, ${}, (${}::text)::timestamptz, ${}, (${}::text), (${}::text)::jsonb)",
            base + 1,
            base + 2,
            base + 3,
            base + 4,
            base + 5,
            base + 6,
            base + 7
        )?;
        params.push(Box::new(event.item_type.clone()));
        params.push(Box::new(event.item_id.clone()));
        params.push(Box::new("SET"));
        params.push(Box::new(event.created_at.to_rfc3339()));
        params.push(Box::new(event.tx.to_string()));
        params.push(Box::new("bench-source"));
        params.push(Box::new(record.clone()));
    }
    sql.push_str(" RETURNING id");
    let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(AsRef::as_ref).collect();
    let rows = client.query(&sql, &refs)?;
    if rows.len() != events.len() {
        return Err(format!("inserted {} of {} rows", rows.len(), events.len()).into());
    }
    Ok(())
}

/// `insert_event_batch`, then `record_completions` when `complete` is set.
/// Returns the bytes of the event records.
pub fn append(client: &mut Client, events: &[Event], complete: bool) -> Result<u64, BenchError> {
    let records = events
        .iter()
        .map(|event| {
            Ok(format!(
                r#"{{"item":{},"changeType":"SET","itemType":"{}","createdAt":"{}","tx":"{}","sourceId":"bench-source"}}"#,
                std::str::from_utf8(&event.item_json)?,
                event.item_type,
                event.created_at.to_rfc3339(),
                event.tx
            ))
        })
        .collect::<Result<Vec<_>, BenchError>>()?;
    let transactions: Vec<String> = events.iter().map(|event| event.tx.to_string()).collect();
    client.execute(
        r#"DELETE FROM "events_transactions" WHERE tx = ANY($1)"#,
        &[&transactions],
    )?;
    if events.len() == 1 {
        insert(client, events, &records)?;
    } else {
        let mut transaction = client.transaction()?;
        insert(&mut transaction, events, &records)?;
        transaction.commit()?;
    }
    if complete {
        let users = vec!["bench-user"; events.len()];
        client.query(COMPLETE, &[&transactions, &users])?;
    }
    Ok(records.iter().map(|record| record.len() as u64).sum())
}
