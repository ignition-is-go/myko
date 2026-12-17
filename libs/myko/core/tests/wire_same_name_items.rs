use myko::prelude::*;
pub use myko::*;
use std::sync::Arc;

mod media {
    use myko::prelude::*;
    #[myko_item]
    pub struct SameNameStream {
        pub encoder: String,
    }
}

mod control {
    use myko::prelude::*;
    #[myko_item]
    pub struct SameNameStream {
        pub target: String,
    }
}

#[test]
fn wire_serialization_uses_the_concrete_item_when_names_collide() -> anyhow::Result<()> {
    let media = media::SameNameStream {
        id: "media".into(),
        encoder: "h264".into(),
    };
    let control = control::SameNameStream {
        id: "control".into(),
        target: "lights".into(),
    };
    let values: [(Arc<dyn AnyItem>, serde_json::Value); 2] = [
        (Arc::new(media.clone()), serde_json::to_value(media)?),
        (Arc::new(control.clone()), serde_json::to_value(control)?),
    ];
    for (item, expected) in values {
        let wire = ErasedWrappedItem {
            item,
            item_type: "SameNameStream".into(),
        };
        let encoded = serde_json::to_value(wire)?;
        anyhow::ensure!(
            encoded.get("item") == Some(&expected),
            "serialized item must match its concrete type"
        );
        anyhow::ensure!(
            encoded.get("itemType").and_then(serde_json::Value::as_str) == Some("SameNameStream"),
            "serialized item type must preserve the shared name"
        );
    }
    Ok(())
}

#[test]
fn tree_export_refuses_ambiguous_restore_types() -> anyhow::Result<()> {
    let registry = myko::store::StoreRegistry::new();
    let entity = media::SameNameStream {
        id: "media".into(),
        encoder: "h264".into(),
    };
    registry
        .get_or_create("SameNameStream")
        .insert("media".into(), Arc::new(entity));
    let result = myko::report::export_tree::export_tree_checked(
        "SameNameStream",
        "media",
        &registry,
        &myko::query::ReadAccess::Unrestricted,
        &[],
    );
    anyhow::ensure!(result.is_err_and(|e| e.to_string().contains("ambiguous tree type")));
    Ok(())
}
