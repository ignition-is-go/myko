//! MCP `execute` reads on a partitioned server.
//!
//! A read the schema's subscription hook places runs in that partition, as a
//! websocket subscription would. A query of a partitioned type the hook
//! places nowhere reads every open partition, and a view merged across
//! partitions reads the partitions its spanning rule names.

#![allow(clippy::expect_used, clippy::panic)]

use std::{collections::BTreeSet, sync::Arc};

use myko::{
    hyphae::{MapExt, Materialize},
    prelude::Querying,
    query::{QueryHandler, QueryTestContext},
    report::{ReportContext, ReportHandler},
    server::{MykoServerContext, PartitionKey, PartitionSchema},
    view::{ViewBuildArgs, ViewHandler},
};
use myko_server::{
    MykoServer,
    mcp::{
        McpRequest,
        dispatch::{ServerInfo, handle_request},
        exec::Executor,
        filter::ClientFilters,
    },
};
use serde_json::{Value, json};

pub mod room {
    use myko::prelude::*;

    /// Shared. Setting one opens the partition named by its id.
    #[myko_item]
    pub struct McpRoom {}
}

pub mod reading {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Partitioned by the room each row names.
    #[myko_item]
    pub struct McpReading {
        #[myko_partition_key]
        pub room: Arc<str>,
        pub level: i64,
    }
}

use reading::{GetAllMcpReadings, McpReading};
use room::McpRoom;

/// The readings of one room. The hook places it by `room`.
#[myko::myko_query(McpReading)]
pub struct McpReadingsInRoom {
    pub room: Arc<str>,
}

impl QueryHandler for McpReadingsInRoom {
    fn test_entity(ctx: QueryTestContext<Self>) -> bool {
        ctx.item.room == ctx.query.room
    }
}

/// The readings at one level, in whichever room.
#[myko::myko_query(McpReading)]
pub struct McpReadingsAtLevel {
    pub level: i64,
}

impl QueryHandler for McpReadingsAtLevel {
    fn test_entity(ctx: QueryTestContext<Self>) -> bool {
        ctx.item.level == ctx.query.level
    }
}

/// The sum of one room's levels. The hook places it by `room`.
#[myko::myko_report(i64)]
pub struct McpRoomLevels {
    pub room: Arc<str>,
}

impl ReportHandler for McpRoomLevels {
    type Output = i64;

    fn compute(
        &self,
        ctx: ReportContext,
    ) -> Result<impl myko::report::ReportBuildOutput<Self::Output>, String> {
        Ok(ctx
            .query_map(GetAllMcpReadings {})?
            .entries()
            .map(|rows| Arc::new(rows.iter().map(|(_, row)| row.level).sum::<i64>()))
            .materialize())
    }
}

/// Every reading of the partition the hook places it in.
#[myko::myko_view(McpReading)]
pub struct McpReadingsHere {}

impl ViewHandler for McpReadingsHere {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl myko::view::ViewBuildOutput<Item = Self::Item>, String> {
        Ok(myko::view::LocalView::new(
            ctx.view_context.query_map_by_str(GetAllMcpReadings {})?,
        ))
    }
}

/// Every reading of every open partition, merged across them.
#[myko::myko_view(McpReading)]
pub struct McpReadingsEverywhere {}

myko::merged_across_partitions!(McpReadingsEverywhere);

impl ViewHandler for McpReadingsEverywhere {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl myko::view::ViewBuildOutput<Item = Self::Item>, String> {
        Ok(myko::view::LocalView::new(
            ctx.view_context.query_map_by_str(GetAllMcpReadings {})?,
        ))
    }
}

/// The room a payload names.
fn named_room(payload: &Value) -> Option<PartitionKey> {
    payload
        .get("room")
        .and_then(Value::as_str)
        .filter(|room| !room.is_empty())
        .map(PartitionKey::new)
}

fn partitioned_server() -> Arc<MykoServerContext> {
    let schema = PartitionSchema::new()
        .lifecycle::<McpRoom>()
        .subscribe_in(&[], |_, _, payload| named_room(payload))
        .span::<McpReadingsEverywhere>(&[], |root, _, _| {
            root.partition_keys().into_iter().collect::<BTreeSet<_>>()
        });
    let ctx = Arc::new(MykoServer::builder().with_partitions(schema).build().ctx());
    for (room, level) in [("a", 1), ("b", 10)] {
        ctx.set(&McpRoom { id: room.into() }).expect("open room");
        ctx.set(&McpReading {
            id: format!("{room}-row").into(),
            room: room.into(),
            level,
        })
        .expect("reading");
    }
    ctx.settle();
    ctx
}

/// Run `code` through the MCP `execute` tool and return its JSON result, or
/// the error text it reported.
async fn execute(ctx: &Arc<MykoServerContext>, code: &str) -> Result<Value, String> {
    let request = McpRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: "tools/call".into(),
        params: Some(json!({ "name": "execute", "arguments": { "code": code } })),
    };
    let response = handle_request(
        request,
        &ClientFilters::allow_all(),
        &Executor::InProcess(Arc::clone(ctx)),
        &ServerInfo::default(),
    )
    .await
    .expect("execute answers");
    let result = serde_json::to_value(&response).expect("response JSON");
    let text = result
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("no text in {result}"))
        .to_owned();
    if result.pointer("/result/isError") == Some(&json!(true)) {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|error| format!("{error}: {text}"))
}

const ROW_IDS: &str = "return r.items.map(row => row.id).sort();";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_the_hook_places_reads_its_partition() {
    let ctx = partitioned_server();
    let code =
        format!("const r = await myko.query('McpReadingsInRoom', {{ room: 'b' }}); {ROW_IDS}");
    assert_eq!(execute(&ctx, &code).await, Ok(json!(["b-row"])));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_the_hook_places_nowhere_reads_every_open_partition() {
    let ctx = partitioned_server();
    let code = format!("const r = await myko.query('GetAllMcpReadings', {{}}); {ROW_IDS}");
    assert_eq!(execute(&ctx, &code).await, Ok(json!(["a-row", "b-row"])));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filtered_query_the_hook_places_nowhere_keeps_its_filter() {
    let ctx = partitioned_server();
    let code =
        format!("const r = await myko.query('McpReadingsAtLevel', {{ level: 10 }}); {ROW_IDS}");
    assert_eq!(execute(&ctx, &code).await, Ok(json!(["b-row"])));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_the_hook_places_reads_its_partition() {
    let ctx = partitioned_server();
    let code = "const r = await myko.report('McpRoomLevels', { room: 'b' }); return r;";
    let result = execute(&ctx, code).await.expect("report");
    assert_eq!(result.pointer("/result"), Some(&json!(10)), "{result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_the_hook_places_nowhere_is_refused() {
    let ctx = partitioned_server();
    let code = "return await myko.report('McpRoomLevels', { room: '' });";
    let error = execute(&ctx, code).await.expect_err("an unplaced report");
    assert!(error.contains("McpReading is partitioned"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_the_hook_places_nowhere_is_refused() {
    let ctx = partitioned_server();
    let code = format!("const r = await myko.view('McpReadingsHere', {{}}); {ROW_IDS}");
    let error = execute(&ctx, &code).await.expect_err("an unplaced view");
    assert!(error.contains("McpReading is partitioned"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_view_reads_the_partitions_its_span_names() {
    let ctx = partitioned_server();
    let code = format!("const r = await myko.view('McpReadingsEverywhere', {{}}); {ROW_IDS}");
    assert_eq!(execute(&ctx, &code).await, Ok(json!(["a-row", "b-row"])));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpartitioned_server_reads_from_root() {
    let ctx = Arc::new(MykoServer::builder().build().ctx());
    ctx.set(&McpReading {
        id: "row".into(),
        room: "a".into(),
        level: 3,
    })
    .expect("reading");
    let query = format!("const r = await myko.query('GetAllMcpReadings', {{}}); {ROW_IDS}");
    assert_eq!(execute(&ctx, &query).await, Ok(json!(["row"])));
    let view = format!("const r = await myko.view('McpReadingsHere', {{}}); {ROW_IDS}");
    assert_eq!(execute(&ctx, &view).await, Ok(json!(["row"])));
    let report = "return await myko.report('McpRoomLevels', { room: '' });";
    let result = execute(&ctx, report).await.expect("report");
    assert_eq!(result.pointer("/result"), Some(&json!(3)), "{result}");
}
