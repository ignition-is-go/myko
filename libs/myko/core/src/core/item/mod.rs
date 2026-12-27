//! Item types, traits, and registration.

mod cell_map_cast;
pub mod kind;
mod traits;

pub use cell_map_cast::{
    apply_map_diff, downcast_any_item_arc, downcast_any_item_map_diff, typed_map_arc_from_any_item,
    typed_map_from_any_item, typed_map_from_any_item_with_typed_id,
};
pub use kind::{
    SharedAt, TypeKind, TypeKindRegistration, edge_goes_with, goes_with, goes_with_others,
    root_type, same_root, stated_type_kind, type_kind, validate_kinds_stated, validate_type_kinds,
};
pub(crate) use traits::assert_unique_items;
#[doc(inline)]
pub use traits::registered_entity_types;
pub use traits::{
    AnyItem, Eventable, IngestBufferPolicy, IngestBufferRegistration, ItemOrigin,
    ItemOriginRegistration, ItemParseBytesFn, ItemParseFn, ItemRegistration, ItemSerializeJsonFn,
    UndoableRegistration, is_undoable_entity, item_origin, item_origin_conflicts, item_packages,
    lookup_item_registration, validate_item_registrations,
};
