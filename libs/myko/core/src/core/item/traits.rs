//! Item trait definitions and registration.

use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    sync::{Arc, OnceLock},
};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};

// AHash on the lookup index — every wire-emit JSON serialize hits this.
type AMap<K, V> = std::collections::HashMap<K, V, ahash::RandomState>;

use crate::common::with_id::WithId;

// ─────────────────────────────────────────────────────────────────────────────
// AnyItem - Type-erased item trait
// ─────────────────────────────────────────────────────────────────────────────

pub trait AnyItem: WithId + erased_serde::Serialize + Any + Debug + Send + Sync + 'static {
    /// Returns self as &dyn Any for downcasting.
    fn as_any(&self) -> &dyn Any;

    /// Returns the entity type name (e.g., "Target", "Scene").
    fn entity_type(&self) -> &'static str;

    /// Typed equality across erased items.
    fn equals(&self, other: &dyn AnyItem) -> bool;

    /// Returns the current `#[server_owned]` field value, if this item has one.
    fn server_owner(&self) -> Option<&str> {
        None
    }

    /// Returns a clone of this item with the `#[server_owned]` field set to `server_id`.
    /// Returns `None` if this item has no `#[server_owned]` field.
    fn bake_server_owner(&self, server_id: &str) -> Option<Arc<dyn AnyItem>> {
        let _ = server_id;
        None
    }
}

// Generate `impl serde::Serialize for dyn AnyItem` via erased_serde.
// This enables direct serialization of type-erased items without going
// through serde_json::Value first.
erased_serde::serialize_trait_object!(AnyItem);

impl PartialEq for dyn AnyItem {
    fn eq(&self, other: &Self) -> bool {
        self.equals(other)
    }
}

impl Eq for dyn AnyItem {}

// ─────────────────────────────────────────────────────────────────────────────
// Item Registration - inventory-based registration
// ─────────────────────────────────────────────────────────────────────────────

inventory::collect!(ItemRegistration);

/// Type alias for item parse function.
pub type ItemParseFn = fn(Value) -> Result<Arc<dyn AnyItem>, anyhow::Error>;

/// Type alias for direct-from-bytes parse. Skips the `serde_json::Value`
/// round-trip when raw bytes are available — bench: ~2.27× faster than
/// the bytes → Value → `from_value` path.
pub type ItemParseBytesFn = fn(&[u8]) -> Result<Arc<dyn AnyItem>, anyhow::Error>;

/// Type alias for typed JSON serialize function. Each registered entity emits
///
/// a monomorphized shim that downcasts to the concrete type and calls the
/// typed `serde_json` serializer, producing a `RawValue` that the outer
/// serializer embeds without going through `erased_serde`.
pub type ItemSerializeJsonFn = fn(&dyn AnyItem) -> Result<Box<RawValue>, serde_json::Error>;

/// Registration entry for an item type.
/// Collected via inventory for automatic discovery.
pub struct ItemRegistration {
    pub entity_type: &'static str,
    /// Crate where this entity is defined (for `type_gen` filtering)
    pub crate_name: &'static str,
    /// Parse function that deserializes JSON into the typed item
    pub parse: ItemParseFn,
    /// Direct-from-bytes parser. Available when the wire layer can hand off
    /// raw bytes; skips the `Value` allocation. Currently registered but only
    /// used opportunistically — the existing `parse(Value)` path stays as the
    /// universal entry point until callers can plumb bytes end-to-end.
    pub parse_bytes: ItemParseBytesFn,
    /// Typed JSON serialize shim. The macro emits `|any| {
    /// let typed = any.as_any().downcast_ref::<T>()?; serde_json::value::to_raw_value(typed) }`.
    /// Wire emit (`ErasedWrappedItem::serialize`) dispatches through this for
    /// human-readable serializers, sidestepping `erased_serde`'s vtable overhead.
    pub serialize_json: ItemSerializeJsonFn,
}

struct ItemIndex {
    unique: AMap<&'static str, &'static ItemRegistration>,
    conflicts: std::collections::BTreeMap<&'static str, Vec<&'static str>>,
}

// Even a hand-written registration or a crate built with an older macro
// must never win a parser slot just because of inventory iteration order.
fn item_registry_index() -> &'static ItemIndex {
    static INDEX: OnceLock<ItemIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut unique = AMap::default();
        let mut conflicts = std::collections::BTreeMap::new();
        for item in inventory::iter::<ItemRegistration> {
            if let Some(previous) = unique.insert(item.entity_type, item) {
                conflicts
                    .entry(item.entity_type)
                    .or_insert_with(|| vec![previous.crate_name])
                    .push(item.crate_name);
            }
        }
        for (name, origins) in &mut conflicts {
            unique.remove(name);
            origins.sort_unstable();
        }
        ItemIndex { unique, conflicts }
    })
}

/// Check wire entity names and the kinds of types before starting a client or
/// server.
///
/// # Errors
/// Reports every duplicate name and its declaring modules, and what
/// [`validate_type_kinds`](super::validate_type_kinds) refuses.
pub fn validate_item_registrations() -> anyhow::Result<()> {
    let conflicts = &item_registry_index().conflicts;
    if !conflicts.is_empty() {
        let details = conflicts
            .iter()
            .map(|(name, paths)| format!("duplicate Myko entity `{name}` in {}", paths.join(", ")))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!("{details}");
    }
    super::validate_type_kinds()
}

#[track_caller]
#[allow(
    clippy::panic,
    reason = "existing infallible constructors cannot admit an ambiguous schema"
)]
pub fn assert_unique_items() {
    if let Err(error) = validate_item_registrations() {
        panic!("{error}");
    }
}

/// Every unambiguous entity type registered in this binary.
pub fn registered_entity_types() -> impl Iterator<Item = &'static str> {
    item_registry_index().unique.keys().copied()
}

/// Returns no codec for unregistered or ambiguous names. Wire encoding can
/// still serialize the concrete item without selecting a parser by name.
#[must_use]
pub fn lookup_item_registration(entity_type: &str) -> Option<&'static ItemRegistration> {
    item_registry_index().unique.get(entity_type).copied()
}

/// Explicit opt-in for checked user undo, generated by `#[myko_item(undoable)]`.
///
/// Kept separate from parser registration so hand-written entities remain compatible
/// and safely default to excluded without changing their registration literals.
pub struct UndoableRegistration {
    pub entity_type: &'static str,
}
inventory::collect!(UndoableRegistration);

/// Whether this entity definition explicitly participates in user undo.
#[must_use]
pub fn is_undoable_entity(entity_type: &str) -> bool {
    static INDEX: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();
    INDEX
        .get_or_init(|| {
            inventory::iter::<UndoableRegistration>
                .into_iter()
                .map(|registration| registration.entity_type)
                .collect()
        })
        .contains(entity_type)
}

/// Where an entity type is defined, generated by `#[myko_item]`.
///
/// Kept separate from parser registration, as [`UndoableRegistration`] is,
/// so a hand-written registration literal still compiles. Such a type has no
/// origin, and a store that needs one refuses it by name.
pub struct ItemOriginRegistration {
    pub entity_type: &'static str,
    /// `CARGO_PKG_NAME` of the crate that defines the type.
    pub package: &'static str,
    /// `CARGO_PKG_VERSION_MAJOR` of that crate, as Cargo states it.
    pub major: &'static str,
}
inventory::collect!(ItemOriginRegistration);

/// The package that defines an entity type, and the major its rows are written
/// at. That is the one its `stored-types.txt` names, and the package's own
/// where it has none. See [`crate::stored`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ItemOrigin {
    pub package: &'static str,
    pub major: u32,
}

/// The major that the rows of `registration`'s package are written at.
fn stored_major(registration: &ItemOriginRegistration) -> Option<u32> {
    crate::stored::linked()
        .get(registration.package)
        .and_then(crate::stored::Linked::major)
        .or_else(|| registration.major.parse().ok())
}

/// Every distinct registration of each entity type name.
fn item_origins() -> &'static AMap<&'static str, Vec<&'static ItemOriginRegistration>> {
    static INDEX: OnceLock<AMap<&'static str, Vec<&'static ItemOriginRegistration>>> =
        OnceLock::new();
    INDEX.get_or_init(|| {
        let mut origins: AMap<&'static str, Vec<&'static ItemOriginRegistration>> = AMap::default();
        for registration in inventory::iter::<ItemOriginRegistration> {
            let held = origins.entry(registration.entity_type).or_default();
            if !held.iter().any(|other| {
                other.package == registration.package && other.major == registration.major
            }) {
                held.push(registration);
            }
        }
        origins
    })
}

/// Where `entity_type` is defined.
///
/// `None` for a type no `#[myko_item]` registered, for a major version Cargo
/// did not state as a number, and for a name two packages both define.
/// [`item_origin_conflicts`] lists the last, so a store can refuse them when
/// it starts.
#[must_use]
pub fn item_origin(entity_type: &str) -> Option<ItemOrigin> {
    match item_origins().get(entity_type)?.as_slice() {
        [registration] => stored_major(registration).map(|major| ItemOrigin {
            package: registration.package,
            major,
        }),
        _ => None,
    }
}

/// Every package that defines an entity type here, with the major its rows are
/// written at. A package whose crate version is linked twice has both. A major
/// that nothing states as a number is left out.
#[must_use]
pub fn item_packages() -> BTreeMap<&'static str, BTreeSet<u32>> {
    let mut packages: BTreeMap<&'static str, BTreeSet<u32>> = BTreeMap::new();
    let mut versions: BTreeMap<&'static str, BTreeSet<&'static str>> = BTreeMap::new();
    for registration in inventory::iter::<ItemOriginRegistration> {
        let linked = versions.entry(registration.package).or_default();
        linked.insert(registration.major);
        let majors = packages.entry(registration.package).or_default();
        if linked.len() > 1 {
            // The crate is linked twice, which a store refuses.
            majors.extend(linked.iter().filter_map(|major| major.parse::<u32>().ok()));
        } else if let Some(major) = stored_major(registration) {
            majors.insert(major);
        }
    }
    packages.retain(|_, majors| !majors.is_empty());
    packages
}

/// Every entity type name that more than one package, or more than one
/// major version of a package, defines, with each `package@major` that does,
/// sorted by name.
#[must_use]
pub fn item_origin_conflicts() -> Vec<(&'static str, Vec<String>)> {
    let mut conflicts: Vec<_> = item_origins()
        .iter()
        .filter(|(_, held)| held.len() > 1)
        .map(|(name, held)| {
            let mut packages: Vec<String> = held
                .iter()
                .map(|registration| format!("{}@{}", registration.package, registration.major))
                .collect();
            packages.sort();
            (*name, packages)
        })
        .collect();
    conflicts.sort();
    conflicts
}

/// Opt-in ingest buffering policy for high-volume entity streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IngestBufferPolicy {
    #[default]
    None,
    TimeWindow {
        window_ms: u64,
    },
}

/// Registration entry for an entity type's ingest buffering policy.
pub struct IngestBufferRegistration {
    pub entity_type: &'static str,
    pub policy: IngestBufferPolicy,
}

inventory::collect!(IngestBufferRegistration);

// ─────────────────────────────────────────────────────────────────────────────
// Eventable - Trait for items that can be sent as events
// ─────────────────────────────────────────────────────────────────────────────

pub trait Eventable:
    AnyItem + Serialize + DeserializeOwned + Clone + PartialEq + Sized + Any
{
    /// Static entity type name (use `entity_type()` from `AnyItem` for instance access).
    const ENTITY_NAME_STATIC: &'static str;

    /// Whether this item owns entity permission scopes. Computed view rows opt out.
    const HAS_ENTITY_PERMISSIONS: bool = true;

    /// The root type that a shared type is under. A shared type asks its parent
    /// for it, so a path that ends at no root does not compile. `None` for a
    /// type that is not shared, see [`kind`](super::kind).
    const SHARED_ROOT: Option<&'static str> = None;

    /// Whether no store gets a row of the type, see [`kind`](super::kind).
    const TRANSIENT: bool = false;

    /// Back-compat helper for generic call sites that still expect a function.
    #[must_use]
    fn entity_name_static() -> &'static str {
        Self::ENTITY_NAME_STATIC
    }

    /// Opt-in ingest buffering policy for this entity type.
    #[must_use]
    fn ingest_buffer_policy() -> IngestBufferPolicy {
        IngestBufferPolicy::None
    }

    /// Parse JSON into this item type.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn parse(value: Value) -> Result<Arc<dyn AnyItem>, anyhow::Error> {
        let item = serde_json::from_value::<Self>(value)?;
        Ok(Arc::new(item))
    }

    /// Parse JSON bytes into this item type. Skips the `Value` round-trip
    /// when callers can hand off raw bytes (~2.27× faster than the
    /// `Value → from_value` path on a typical entity payload).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn parse_bytes(bytes: &[u8]) -> Result<Arc<dyn AnyItem>, anyhow::Error> {
        let item = serde_json::from_slice::<Self>(bytes)?;
        Ok(Arc::new(item))
    }
}
