//! What a query build gives to a one-shot read.

use std::sync::Arc;

use hyphae::MapQuery as _;
use myko_auth::Content;

use super::{
    QueryBuildArgs, QueryBuildContext, QueryContext, QueryHandler, ReadAccess, has_entity_source,
    readable::Marks,
};
use crate::{
    core::item::AnyItem,
    relationship::{content_of, same},
    server::MykoServerContext,
    store::Whole,
};

/// The rows that `query` builds for the rights that its caller has once they
/// are judged. `None` when it builds nothing of its own.
///
/// A build is given the stores and reports of its caller, so what it makes is
/// for the rights it began with. When they moved before its rows were judged,
/// it is made anew. Nothing counts how often: an answer for rights that are
/// gone never goes out.
pub fn built_now<Q: QueryHandler + Send + Sync + 'static>(
    query: &Arc<Q>,
    query_context: &Arc<QueryContext>,
    server: &Arc<MykoServerContext>,
) -> Option<Vec<Arc<dyn AnyItem>>> {
    let entity_type = Q::query_item_type_static();
    loop {
        let mut read = query_context.req.read_access();
        let context = QueryBuildContext::new(
            query_context.clone(),
            server.registry.clone(),
            Some(server.clone()),
        )
        .giving(&entity_type)
        .once();
        let built = Q::build_view(QueryBuildArgs {
            query: query.clone(),
            query_context: context.clone(),
        })?
        .materialize();
        // The rows are taken from what was built and judged here. A gate over
        // it answers when its first change is delivered, which can be later.
        let rows = built.snapshot().into_iter().map(|(_, row)| row).collect();
        let began = read.clone();
        let shown = judged(rows, &entity_type, context.marks(), &mut read, server);
        if read.same_rights(&began) {
            return Some(shown);
        }
        std::thread::yield_now();
    }
}

/// `rows`, which a build made, without those that its caller may not have.
/// Judged with the rights in force then, which `read` has afterwards.
///
/// The rules are those of a live answer, see
/// [`super::readable::readable_output`]. A row that no store has was made
/// during this read, of rows that were judged for this reader. So nothing has
/// to be remembered of its id.
///
/// A build over a report or the history can hold another row than the stores
/// have. A live answer waits until the two are equal. This read has only now,
/// so it gives the stored row, and no row is missing for having been written
/// meanwhile.
fn judged(
    rows: Vec<Arc<dyn AnyItem>>,
    entity_type: &str,
    marks: &Marks,
    read: &mut ReadAccess,
    server: &MykoServerContext,
) -> Vec<Arc<dyn AnyItem>> {
    let registry = &server.registry;
    if read.takes_all_now(entity_type) {
        return rows;
    }
    if has_entity_source(entity_type) && !marks.told() {
        return super::readable_rows_now(rows, entity_type, read, registry);
    }
    let places = read.read_each(registry, &rows, |whole: &Whole<'_>, held| {
        let stored = whole.placed(entity_type, &held.id())?;
        let goes_out = if !marks.any() || same(&stored.row, held) {
            GoesOut::Held
        } else if marks.told() {
            GoesOut::StoredFor(content_of(held.as_ref(), whole))
        } else {
            GoesOut::Stored
        };
        Some((stored, goes_out))
    });
    rows.into_iter()
        .zip(places)
        .filter_map(|(held, place)| {
            let Some((stored, goes_out)) = place else {
                return (!marks.any()).then_some(held);
            };
            if !read.allows(stored.row.as_ref(), &stored.content) {
                return None;
            }
            match goes_out {
                GoesOut::Held => Some(held),
                GoesOut::Stored => Some(stored.row),
                GoesOut::StoredFor(own) => read.allows(held.as_ref(), &own).then_some(stored.row),
            }
        })
        .collect()
}

/// What goes out for a row of a build whose stored row the caller may read.
enum GoesOut {
    Held,
    Stored,
    /// The stored row, when the caller may read the held one too, which sits
    /// here. A report or the history told of the held one, and the build
    /// picked it for that. To a caller that could not have read it, the pick
    /// would tell what it was.
    StoredFor(Content),
}
