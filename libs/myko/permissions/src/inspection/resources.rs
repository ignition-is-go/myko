use super::{
    PermissionInspectionStatus, Permissions, ReportContext, ReportHandler, RequestCacheScope,
    ServerScoped, snapshot,
};
use crate::inspection::{GetPermissionResources, PermissionResourceList, PermissionResourceOption};
use hyphae::{JoinExt, MapExt, Materialize};
use myko::{
    item::AnyItem,
    relationship::ancestry::{AccessTree, row_allows},
};
use myko_auth::EntityAction;
use std::sync::Arc;

const LIMIT: usize = 100;

fn label(row: &dyn AnyItem, id: &str) -> String {
    let value = serde_json::to_value(row).unwrap_or_default();
    ["name", "title", "label", "displayName"]
        .iter()
        .filter_map(|key| value.get(key)?.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(id)
        .chars()
        .take(180)
        .collect()
}

impl ReportHandler for GetPermissionResources {
    type Output = PermissionResourceList;
    fn request_cache_scope() -> RequestCacheScope {
        RequestCacheScope::PerClient
    }

    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<Self::Output>, hyphae::Definite> {
        let entity_type = self.entity_type.clone();
        let search = self.search.clone();
        let needle = search.trim().to_lowercase();
        let server = ctx.__server_ctx();
        let valid = AccessTree::registered().is_securable(&entity_type);
        // Never create a store named by an unregistered request.
        let store = if valid {
            server.registry.get_or_create(&entity_type)
        } else {
            Arc::default()
        };
        let args = serde_json::json!({"entityType":entity_type,"search":search});
        Permissions::watch(server)
            .join(store.entries().materialize())
            .map(move |(_, entries)| {
                let mut result = PermissionResourceList {
                    entity_type: entity_type.clone(),
                    search: search.clone(),
                    status: PermissionInspectionStatus::Ready,
                    message: String::new(),
                    rows: vec![],
                    more: false,
                };
                if let Err((status, message)) = snapshot(&ctx, "GetPermissionResources", &args) {
                    result.status = status;
                    result.message = message;
                } else if !valid {
                    result.status = PermissionInspectionStatus::Unsupported;
                    result.message = "Select a securable entity type".into();
                } else if let Some(access) = ctx
                    .req
                    .auth
                    .as_ref()
                    .and_then(myko_auth::AuthSession::access)
                {
                    let registry = ctx.__server_ctx().registry.as_ref();
                    for (id, row) in entries {
                        if !row_allows(&access, EntityAction::Read, row.as_ref(), registry) {
                            continue;
                        }
                        let label = label(row.as_ref(), id);
                        if !label.to_lowercase().contains(&needle)
                            && !id.to_lowercase().contains(&needle)
                        {
                            continue;
                        }
                        if result.rows.len() == LIMIT {
                            result.more = true;
                            break;
                        }
                        result.rows.push(PermissionResourceOption {
                            id: id.to_string(),
                            label,
                        });
                    }
                    result
                        .rows
                        .sort_by_cached_key(|row| (row.label.to_lowercase(), row.id.clone()));
                } else {
                    result.status = PermissionInspectionStatus::Denied;
                    result.message = "Row permissions unavailable".into();
                }
                Arc::new(result)
            })
    }
}
