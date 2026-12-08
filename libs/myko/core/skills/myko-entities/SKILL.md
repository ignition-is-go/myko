---
name: myko-entities
description: Define Myko entities and their relationships, indexes and graph edges with #[myko_item]. Use when adding or changing a Myko entity, a relationship field, a field index, or a typed edge.
---

# Defining Myko entities

Keep domain types in Rust. Myko generates the client contracts for other languages, so do not write matching types by hand.

## Declare an item

```rust
use myko::prelude::*;

#[myko_item]
pub struct Camera {
    #[searchable]
    #[myko_rename]
    pub name: String,
}
```

`#[myko_item]` adds an `id: CameraId` field and generates the `CameraId` string newtype. It does not add a `hash` field. It also generates these operations:

| Generated | Purpose |
| --- | --- |
| `GetAllCameras`, `GetCamerasByIds` | Query all cameras, or a set of IDs |
| `CameraQuery`, `GetCamerasByQuery` | Typed filters and a filtered query |
| `GetCameraById` | Report that returns an optional camera |
| `CountAllCameras` | Count report |
| `DeleteCamera`, `DeleteCameras` | Delete commands |
| `RenameCamera` | Rename command, only with `#[myko_rename]` |

Field attributes:

- `#[myko_setter]` generates a setter command for the field.
- `#[searchable]` adds the field to search indexing.

For other operations, use `#[myko_command]`, `#[myko_query]`, `#[myko_view]` or `#[myko_report]`. Check whether a generated operation already does the job before you write one.

## Relationships

A relationship field uses the typed ID of the entity it refers to:

```rust
#[myko_item]
pub struct Device {
    #[belongs_to(Project)]
    pub project_id: ProjectId,
    pub name: String,
}
```

- `#[belongs_to(Parent)]` deletes the child when the parent is deleted. These fields are indexed automatically.
- `#[owns_many(Child)]` describes an owned collection.
- `#[ensure_for(Dep)]` creates this entity when its prerequisite appears.

## Field indexes

An `Eq` or `In` filter on an indexed field reads only the matching rows. Other filters scan every row.

```rust
#[myko_item]
#[index(control_id, session_id)]
pub struct Fader {
    #[indexed]
    pub service_id: String,
    #[indexed(each)]
    pub groups: Vec<Arc<str>>,
    pub control_id: Arc<str>,
    pub session_id: Arc<str>,
}
```

- `#[indexed]` indexes a field by its value.
- `#[indexed(each)]` on a `Vec<T>` indexes each element. The field's filter becomes `ContainsFilter<T>`.
- `#[index(a, b)]` on the item declares a compound key.
- A key type must implement `IndexKey`. IDs, strings, `bool`, integers and `Option` of these implement it. A float key does not compile. A JSON-like value can opt in with `impl_index_key_serde!` and `impl_filterable_by_key!`.
- Each index costs one key extraction on every write to the store. Add an index only for a filter that you actually run.

## Graph edges

To make an item a typed edge, implement `GraphEdge` with `#[myko_edge]`:

```rust
#[myko_edge]
impl GraphEdge for Link {
    type Ends = Directed<ConcreteEndpoint<Vertex>, ConcreteEndpoint<Vertex>>;
    fn ends(&self) -> (VertexId, VertexId) { (self.from_id.clone(), self.to_id.clone()) }
    const PAIR_POLICY: PairPolicy = PairPolicy::Unique;
    const PAIR_PROJECTION: PairProjectionPolicy = PairProjectionPolicy::Eager;
}
```

This generates endpoint queries, exact-pair queries, and connect, ensure and disconnect commands. If an endpoint must accept more than one entity type, use `#[myko_category]` and `#[myko_in(...)]`.

## Raw client writes

Clients cannot send raw SET or DEL events for an entity unless the entity opts in with `#[myko_external(SET)]` or `#[myko_external(SET, DEL)]`. Opting in does not skip authorization. Prefer a command when the write needs validation.
