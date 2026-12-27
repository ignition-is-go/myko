//! What a query build gives to a one-shot read.

use std::sync::Arc;

use hyphae::MapQuery as _;

use super::{
    QueryBuildArgs, QueryBuildContext, QueryContext, QueryHandler, ReadAccess, has_entity_source,
    readable::Marks, readable_now,
};
use crate::{core::item::AnyItem, relationship::same, server::MykoServerContext};

/// How often a build is made anew because a write or a policy change came
/// between it and the look at its rows.
const TRIES: usize = 4;

/// The rows that `query` builds, as a live answer would have them now. `None`
/// when it builds nothing of its own.
pub fn built_now<Q: QueryHandler + Send + Sync + 'static>(
    query: &Arc<Q>,
    query_context: &Arc<QueryContext>,
    server: &Arc<MykoServerContext>,
) -> Option<Vec<Arc<dyn AnyItem>>> {
    let entity_type = Q::query_item_type_static();
    let mut left = TRIES;
    loop {
        let read = query_context.req.read_access();
        let context = QueryBuildContext::new(
            query_context.clone(),
            server.registry.clone(),
            Some(server.clone()),
        )
        .giving(&entity_type);
        let built = Q::build_view(QueryBuildArgs {
            query: query.clone(),
            query_context: context.clone(),
        })?
        .materialize();
        // The rows are taken from what was built and judged here. A gate over
        // it answers when its first change is delivered, which can be later.
        let rows = built.snapshot();
        let filtered = read.filtering(&entity_type).is_some();
        let mut late = false;
        let mut judging = read.clone();
        let shown = rows
            .into_iter()
            .filter_map(|(_, held)| {
                if !filtered {
                    return Some(held);
                }
                match judge(&entity_type, held, context.marks(), &mut judging, server) {
                    Judged::Shown(row) => Some(row),
                    Judged::Hidden => None,
                    Judged::Late => {
                        late = true;
                        None
                    }
                }
            })
            .collect();
        left = left.saturating_sub(1);
        if left == 0 || (!late && read.is_current()) {
            return Some(shown);
        }
    }
}

enum Judged {
    Shown(Arc<dyn AnyItem>),
    Hidden,
    /// The caller may read the stored row, and what the build has of it is
    /// not from now.
    Late,
}

/// What a reader gets for `held`, a row that a build made. The rules are
/// those of a live answer, see [`super::readable::readable_output`]. A row
/// that no store has was made during this read, of rows that were judged for
/// this reader. So nothing has to be remembered of its id.
fn judge(
    entity_type: &str,
    held: Arc<dyn AnyItem>,
    marks: &Marks,
    read: &mut ReadAccess,
    server: &MykoServerContext,
) -> Judged {
    let registry = &server.registry;
    if has_entity_source(entity_type) && !marks.told() {
        return readable_now(held, read, registry).map_or(Judged::Hidden, Judged::Shown);
    }
    let id = held.id();
    let Some(stored) = read.read_whole(registry, |whole, _| whole.placed(entity_type, &id)) else {
        return if marks.any() {
            Judged::Hidden
        } else {
            Judged::Shown(held)
        };
    };
    if !read.allows(stored.row.as_ref(), &stored.content) {
        Judged::Hidden
    } else if !marks.any() || same(&stored.row, &held) {
        Judged::Shown(held)
    } else if marks.told() {
        Judged::Late
    } else {
        Judged::Shown(stored.row)
    }
}
