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

// Model an older dependency which registered a type but emitted no linker marker.
mod control {
    use myko::{
        common::with_id::WithId,
        item::{AnyItem, Eventable, ItemRegistration},
    };
    use std::{any::Any, sync::Arc};

    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct SameNameStream {
        pub id: String,
        pub target: String,
    }

    impl WithId for SameNameStream {
        fn id(&self) -> Arc<str> {
            self.id.as_str().into()
        }
    }
    impl AnyItem for SameNameStream {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn entity_type(&self) -> &'static str {
            Self::ENTITY_NAME_STATIC
        }
        fn equals(&self, other: &dyn AnyItem) -> bool {
            other.as_any().downcast_ref::<Self>() == Some(self)
        }
    }
    impl Eventable for SameNameStream {
        const ENTITY_NAME_STATIC: &'static str = "SameNameStream";
    }
    myko::submit! {
        ItemRegistration {
            entity_type: SameNameStream::ENTITY_NAME_STATIC,
            crate_name: module_path!(),
            parse: SameNameStream::parse,
            parse_bytes: SameNameStream::parse_bytes,
            serialize_json: |item| serde_json::value::to_raw_value(item),
        }
    }
}

#[test]
fn validation_reports_both_origins_and_never_picks_a_winner() -> anyhow::Result<()> {
    anyhow::ensure!(myko::item::lookup_item_registration("SameNameStream").is_none());
    let error = myko::item::validate_item_registrations()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected a conflict"))?;
    anyhow::ensure!(
        error.to_string()
            == "duplicate Myko entity `SameNameStream` in wire_same_name_items::control, wire_same_name_items::media",
        "{error}"
    );
    Ok(())
}

#[test]
#[should_panic(expected = "duplicate Myko entity `SameNameStream`")]
fn server_rejects_duplicate_names_at_startup() {
    let _ = myko::server::HandlerRegistry::new();
}

#[test]
#[should_panic(expected = "duplicate Myko entity `SameNameStream`")]
fn client_rejects_duplicate_names_at_startup() {
    let _ = myko::client::MykoClient::new();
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
        &myko::query::ReadAccess::unrestricted(),
        &[],
    );
    anyhow::ensure!(result.is_err_and(|e| e.to_string().contains("duplicate Myko entity")));
    Ok(())
}

// Only the negative link test opts into a collision with Myko's built-in Client.
#[allow(unexpected_cfgs)]
mod link_probe {
    #[cfg(myko_link_collision)]
    mod conflicting {
        use myko::prelude::*;

        #[myko_item]
        pub struct Client {
            pub label: String,
        }
    }
}
