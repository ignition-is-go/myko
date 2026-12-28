//! Compatibility sources for evolving an entity's physical representation.
use super::{FilteredCellMap, QueryBuildContext};
use std::any::Any;

pub struct EntityQuerySourceRegistration {
    pub entity_type: &'static str,
    pub build: fn(&QueryBuildContext, &dyn Any) -> Option<FilteredCellMap>,
}
inventory::collect!(EntityQuerySourceRegistration);

#[doc(hidden)]
#[must_use]
pub fn has_entity_source(entity_type: &str) -> bool {
    inventory::iter::<EntityQuerySourceRegistration>
        .into_iter()
        .any(|source| source.entity_type == entity_type)
}

/// Whether the rows of any type come from a source and not from a store.
pub(crate) fn has_any_entity_source() -> bool {
    inventory::iter::<EntityQuerySourceRegistration>
        .into_iter()
        .next()
        .is_some()
}

#[doc(hidden)]
#[must_use]
pub fn registered_entity_source(
    ctx: &QueryBuildContext,
    entity_type: &str,
    query: &dyn Any,
) -> Option<FilteredCellMap> {
    if !has_entity_source(entity_type) {
        return None;
    }
    // It reads every row, and what it makes is judged by its own content.
    drop(ctx.__stored());
    let ctx = ctx.for_source();
    inventory::iter::<EntityQuerySourceRegistration>
        .into_iter()
        .filter(|source| source.entity_type == entity_type)
        .find_map(|source| (source.build)(&ctx, query))
}
