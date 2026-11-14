//! `ViewRequest` wrapper type.

use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::traits::{
    AnyView, ViewBuildArgs, ViewHandler, ViewId, ViewIdStatic, ViewItemType, ViewParams,
};
use crate::{TS, common::with_transaction::WithTransaction};

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ViewRequest<V> {
    pub tx: Arc<str>,
    #[serde(default = "default_created_at")]
    pub created_at: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<crate::wire::ViewSampleRate>,
    #[serde(flatten)]
    pub view: V,
}

fn default_created_at() -> Arc<str> {
    Utc::now().to_rfc3339().into()
}

impl<V> ViewRequest<V> {
    #[must_use]
    pub const fn with_sample_rate(mut self, rate: Option<crate::wire::ViewSampleRate>) -> Self {
        self.sample_rate = rate;
        self
    }

    pub fn new(view: V) -> Self {
        Self {
            tx: Uuid::new_v4().to_string().into(),
            created_at: default_created_at(),
            sample_rate: None,
            view,
        }
    }

    pub fn with_tx(view: V, tx: Arc<str>) -> Self {
        Self {
            tx,
            created_at: default_created_at(),
            sample_rate: None,
            view,
        }
    }
}

impl<V: Default> Default for ViewRequest<V> {
    fn default() -> Self {
        Self::new(V::default())
    }
}

impl<V: ViewParams> From<V> for ViewRequest<V> {
    fn from(view: V) -> Self {
        Self::new(view)
    }
}

impl<V: Clone> From<&Self> for ViewRequest<V> {
    fn from(request: &Self) -> Self {
        request.clone()
    }
}

impl<V: Send + Sync + 'static> WithTransaction for ViewRequest<V> {
    fn tx_id(&self) -> Arc<str> {
        self.tx.clone()
    }
}

impl<V: ViewId> ViewId for ViewRequest<V> {
    fn view_id(&self) -> Arc<str> {
        self.view.view_id()
    }
}

impl<V: ViewIdStatic> ViewIdStatic for ViewRequest<V> {
    const SERVICE_ID: Option<crate::ServiceTypeId> = V::SERVICE_ID;

    fn view_id_static() -> Arc<str> {
        V::view_id_static()
    }
}

impl<V: ViewItemType> ViewItemType for ViewRequest<V> {
    type Item = V::Item;

    fn view_item_type(&self) -> Arc<str> {
        self.view.view_item_type()
    }

    fn view_item_type_static() -> Arc<str> {
        V::view_item_type_static()
    }
}

impl<V: ViewHandler + Clone + Send + Sync + 'static> ViewHandler for ViewRequest<V> {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl super::ViewBuildOutput<Item = Self::Item>, String> {
        V::build_cell(ViewBuildArgs {
            view: Arc::new(ctx.view.view.clone()),
            view_context: ctx.view_context,
            #[cfg(not(target_arch = "wasm32"))]
            federated: ctx.federated,
        })
    }
}

impl<V: ViewId + ViewIdStatic + ViewItemType + Serialize + std::fmt::Debug + Send + Sync + 'static>
    AnyView for ViewRequest<V>
{
    fn service_id(&self) -> Option<crate::ServiceTypeId> {
        V::SERVICE_ID
    }

    fn view_item_type(&self) -> Arc<str> {
        ViewItemType::view_item_type(self)
    }

    fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}
