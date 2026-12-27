use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

pub use myko::*;

use myko::{
    prelude::*,
    report::export_tree::{ChildKind, ChildRelation, walk_tree},
    store::StoreRegistry,
};

#[myko_item]
pub struct ExportTreeNode {
    pub parent_id: Option<Arc<str>>,
}

static EXTRACTED: AtomicUsize = AtomicUsize::new(0);

#[test]
fn tree_walk_indexes_each_foreign_key_once() -> anyhow::Result<()> {
    let count = std::env::var("MYKO_EXPORT_BENCH_ROWS")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(5_000);
    let registry = StoreRegistry::new();
    let store = registry.get_or_create(ExportTreeNode::ENTITY_NAME_STATIC);
    for index in 0..count {
        let item = ExportTreeNode {
            id: index.to_string().into(),
            parent_id: (index > 0).then(|| Arc::from(((index - 1) / 4).to_string())),
        };
        store.insert(item.id.as_ref().into(), Arc::new(item));
    }
    let adjacency = HashMap::from([(
        ExportTreeNode::ENTITY_NAME_STATIC,
        vec![ChildRelation {
            child_type: ExportTreeNode::ENTITY_NAME_STATIC,
            kind: ChildKind::BelongsTo {
                extract_fk: |item| {
                    EXTRACTED.fetch_add(1, Ordering::Relaxed);
                    item.downcast_ref::<ExportTreeNode>()?.parent_id.clone()
                },
            },
        }],
    )]);
    EXTRACTED.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let rows = walk_tree(
        ExportTreeNode::ENTITY_NAME_STATIC,
        "0",
        &registry,
        &adjacency,
    );
    eprintln!(
        "export {count} rows: {:?}, {} FK extractions",
        started.elapsed(),
        EXTRACTED.load(Ordering::Relaxed)
    );
    anyhow::ensure!(rows.len() == count, "every descendant must be exported");
    anyhow::ensure!(
        EXTRACTED.load(Ordering::Relaxed) == count,
        "each FK must be extracted once"
    );

    let ensured = HashMap::from([(
        ExportTreeNode::ENTITY_NAME_STATIC,
        vec![ChildRelation {
            child_type: ExportTreeNode::ENTITY_NAME_STATIC,
            kind: ChildKind::EnsureFor {
                extract_fk: |item| item.downcast_ref::<ExportTreeNode>()?.parent_id.clone(),
            },
        }],
    )]);
    let ensured_rows = walk_tree(ExportTreeNode::ENTITY_NAME_STATIC, "0", &registry, &ensured);
    anyhow::ensure!(
        rows == ensured_rows,
        "EnsureFor must follow the same descendants"
    );
    Ok(())
}

#[test]
fn tree_walk_deduplicates_owned_cycles_and_skips_missing_children() {
    let registry = StoreRegistry::new();
    for id in ["root", "child"] {
        registry
            .get_or_create(ExportTreeNode::ENTITY_NAME_STATIC)
            .insert(
                Arc::from(id),
                Arc::new(ExportTreeNode {
                    id: id.into(),
                    parent_id: None,
                }),
            );
    }
    let adjacency = HashMap::from([(
        ExportTreeNode::ENTITY_NAME_STATIC,
        vec![ChildRelation {
            child_type: ExportTreeNode::ENTITY_NAME_STATIC,
            kind: ChildKind::OwnsMany {
                extract_ids: |_| Some(vec!["root".into(), "child".into(), "missing".into()]),
            },
        }],
    )]);
    let rows = walk_tree(
        ExportTreeNode::ENTITY_NAME_STATIC,
        "root",
        &registry,
        &adjacency,
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .map(|row| row.data.get("id").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>(),
        vec![Some("root"), Some("child")]
    );
    assert!(
        walk_tree(
            ExportTreeNode::ENTITY_NAME_STATIC,
            "absent",
            &registry,
            &adjacency
        )
        .is_empty()
    );
}

use myko::{query::ReadAccess, report::export_tree::export_tree_checked};

pub mod root {
    use super::child::ArchiveChildId;
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct ArchiveRoot {
        #[owns_many(ArchiveChild)]
        pub children: Vec<ArchiveChildId>,
    }
}
use root::ArchiveRoot;

pub mod child {
    use super::root::{ArchiveRoot, ArchiveRootId};
    use myko::prelude::*;
    #[myko_item]
    pub struct ArchiveChild {
        #[belongs_to(ArchiveRoot)]
        pub root_id: Option<ArchiveRootId>,
    }
}
use child::ArchiveChild;

pub mod defaults {
    use super::child::{ArchiveChild, ArchiveChildId};
    use myko::prelude::*;
    #[myko_item]
    pub struct ArchiveDefault {
        #[ensure_for(ArchiveChild)]
        pub child_id: ArchiveChildId,
    }
}
use defaults::ArchiveDefault;

pub mod local {
    use super::root::{ArchiveRoot, ArchiveRootId};
    use myko::prelude::*;
    #[myko_item]
    pub struct LocalOnly {
        #[belongs_to(ArchiveRoot)]
        #[exclude_from_tree]
        pub root_id: ArchiveRootId,
    }
}
use local::LocalOnly;

fn put(registry: &StoreRegistry, row: impl myko::item::AnyItem) {
    registry
        .get_or_create(row.entity_type())
        .insert(row.id(), Arc::new(row));
}

fn fixture() -> StoreRegistry {
    let registry = StoreRegistry::new();
    put(
        &registry,
        ArchiveRoot {
            id: "same".into(),
            children: vec!["same".into(), "owned".into(), "owned".into()],
        },
    );
    for (id, root) in [
        ("same", Some("same")),
        ("owned", None),
        ("fk", Some("same")),
        ("other", Some("elsewhere")),
    ] {
        put(
            &registry,
            ArchiveChild {
                id: id.into(),
                root_id: root.map(Into::into),
            },
        );
        put(
            &registry,
            ArchiveDefault {
                id: id.into(),
                child_id: id.into(),
            },
        );
    }
    put(
        &registry,
        LocalOnly {
            id: "hidden".into(),
            root_id: "same".into(),
        },
    );
    registry
}

#[test]
fn registered_tree_matches_independent_inventory_and_reexports_after_restore() -> anyhow::Result<()>
{
    let registry = fixture();
    let export = |registry: &StoreRegistry| {
        export_tree_checked(
            "ArchiveRoot",
            "same",
            registry,
            &ReadAccess::unrestricted(),
            &["ArchiveChild", "ArchiveDefault"],
        )
    };
    let rows = export(&registry)?;
    let bytes = serde_json::to_vec(&rows)?;
    let rows: Vec<myko::report::ExportedEntity> = serde_json::from_slice(&bytes)?;
    let restored = StoreRegistry::new();
    let mut keys = Vec::new();
    for row in &rows {
        let registration = myko::item::lookup_item_registration(&row.entity_type)
            .ok_or_else(|| anyhow::anyhow!("unknown type"))?;
        let item = (registration.parse)(row.data.clone())?;
        keys.push((item.entity_type(), item.id()));
        restored
            .get_or_create(item.entity_type())
            .insert(item.id(), item);
    }
    keys.sort();
    anyhow::ensure!(
        keys == vec![
            ("ArchiveChild", "fk".into()),
            ("ArchiveChild", "owned".into()),
            ("ArchiveChild", "same".into()),
            ("ArchiveDefault", "fk".into()),
            ("ArchiveDefault", "owned".into()),
            ("ArchiveDefault", "same".into()),
            ("ArchiveRoot", "same".into()),
        ]
    );
    let again = export(&restored)?;
    anyhow::ensure!(again.len() == rows.len());
    anyhow::ensure!(rows.iter().all(|row| again.contains(row)));
    Ok(())
}

#[test]
fn checked_export_rejects_dangling_ids_missing_domains_and_wrong_keys() {
    let registry = fixture();
    let export = |id: &str, required: &[&str]| {
        export_tree_checked(
            "ArchiveRoot",
            id,
            &registry,
            &ReadAccess::unrestricted(),
            required,
        )
    };
    assert!(export("absent", &[]).is_err());
    assert!(export("same", &["OtherServiceChild"]).is_err());
    assert!(export("same", &["LocalOnly"]).is_err());
    put(
        &registry,
        ArchiveRoot {
            id: "broken".into(),
            children: vec!["owned".into(), "missing".into()],
        },
    );
    assert!(export("broken", &[]).is_err());
    registry.get_or_create("ArchiveChild").insert(
        "owned".into(),
        Arc::new(ArchiveChild {
            id: "different".into(),
            root_id: None,
        }),
    );
    assert!(export("same", &[]).is_err());
}

pub mod lossy {
    use myko::prelude::*;

    #[myko_item]
    pub struct LossyArchive {
        #[serde(skip)]
        pub payload: String,
    }
}

#[test]
fn checked_export_refuses_rows_that_lose_fields_on_restore() {
    let registry = StoreRegistry::new();
    put(
        &registry,
        lossy::LossyArchive {
            id: "id".into(),
            payload: "required".into(),
        },
    );
    assert!(
        export_tree_checked(
            "LossyArchive",
            "id",
            &registry,
            &ReadAccess::unrestricted(),
            &[]
        )
        .is_err()
    );
}

pub mod graph_node {
    use myko::prelude::*;

    #[myko_item]
    pub struct ArchiveNode {
        #[owns_many(ArchiveNode)]
        pub children: Vec<ArchiveNodeId>,
    }
}

#[test]
fn every_three_node_ownership_graph_exports_exactly_its_reachable_set() -> anyhow::Result<()> {
    // With three vertices every reachable vertex has a simple path of at
    // most two hops. This oracle needs neither the registry nor a tree walk.
    let vertices = [("a", 1u16), ("b", 2), ("c", 4)];
    let registry = StoreRegistry::new();
    for edges in 0u16..512 {
        let graph = [("a", edges & 7), ("b", (edges >> 3) & 7), ("c", edges >> 6)];
        for (id, mask) in graph {
            let children = vertices
                .iter()
                .filter(|(_, bit)| mask & bit != 0)
                .map(|(name, _)| (*name).into())
                .collect();
            put(
                &registry,
                graph_node::ArchiveNode {
                    id: id.into(),
                    children,
                },
            );
        }
        for ((root, direct), (_, bit)) in graph.into_iter().zip(vertices) {
            let reachable = graph
                .into_iter()
                .zip(vertices)
                .filter(|(_, (_, via))| direct & via != 0)
                .fold(bit | direct, |mask, ((_, next), _)| mask | next);
            let rows = export_tree_checked(
                "ArchiveNode",
                root,
                &registry,
                &ReadAccess::unrestricted(),
                &[],
            )?;
            let mut ids = rows
                .iter()
                .map(|row| row.data.get("id").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>();
            ids.sort_unstable();
            let expected = vertices
                .into_iter()
                .filter(|(_, id)| reachable & id != 0)
                .map(|(id, _)| Some(id))
                .collect::<Vec<_>>();
            anyhow::ensure!(
                ids == expected,
                "edges={edges} root={root}: {ids:?} != {expected:?}"
            );
        }
    }
    Ok(())
}
