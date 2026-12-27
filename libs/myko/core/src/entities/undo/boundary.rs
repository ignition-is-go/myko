use crate::{command::CommandContext, prelude::*};
use std::sync::Arc;
/// Durable start of an undo epoch. Only internal server provenance establishes it.
#[myko_item(local)]
pub struct UndoHistoryBoundary {}

/// Establish an application-selected undo boundary after a startup migration.
/// # Errors
/// Returns persistence errors; callers must finish migration before calling this.
pub fn begin_undo_history(
    server: &Arc<crate::server::MykoServerContext>,
    id: &str,
) -> Result<bool, String> {
    server.settle_history()?;
    let provider = server
        .history_replay()
        .ok_or("durable undo history is unavailable")?;
    if provider.undo_boundary_exists(id)? {
        return Ok(false);
    }
    server.require_undo_backend(UndoHistoryBoundary::ENTITY_NAME_STATIC)?;
    let request = Arc::new(crate::request::RequestContext::internal(
        Uuid::new_v4().to_string().into(),
        server.host_id,
        "undo-boundary",
    ));
    let ctx = CommandContext::new("myko:undo-history-boundary".into(), request, server.clone());
    // Another caller can have begun it since, and is not on the disk yet.
    let begins = server.registry.coordinate_exclusive(|| {
        let boundary = UndoHistoryBoundary { id: id.into() };
        if server
            .entity_snapshot::<UndoHistoryBoundary>(&boundary.id)
            .is_some()
        {
            return Ok(false);
        }
        ctx.emit_set(&boundary)
            .map_err(|error| error.message)
            .map(|()| true)
    })?;
    drop(ctx);
    server.settle_history()?;
    Ok(begins)
}
