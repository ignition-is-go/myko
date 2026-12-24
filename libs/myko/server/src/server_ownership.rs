use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use myko::{
    entities::server::{GetAllServers, Server, ServerId},
    item::{AnyItem, Eventable as _},
    relationship::iter_server_owned_registrations,
    server::{MykoServerContext, PersistError},
};

/// Every row of `entity_type`, each with the context that holds it: the root
/// for a shared type, the row's partition for a partitioned one. Reading a
/// partitioned type at the root would panic, as its rows live only in its
/// partitions.
fn rows_by_context(
    ctx: &MykoServerContext,
    entity_type: &str,
) -> Vec<(MykoServerContext, Vec<Arc<dyn AnyItem>>)> {
    if !ctx.is_partitioned(entity_type) {
        let store = ctx.registry.get_or_create(entity_type);
        let rows = store.snapshot().into_iter().map(|(_, item)| item).collect();
        return vec![(ctx.clone(), rows)];
    }
    ctx.partitioned_snapshot(entity_type)
        .into_iter()
        .filter_map(|(key, rows)| Some((ctx.partition(&key)?, rows)))
        .collect()
}

pub struct ServerOwnershipManager;

impl ServerOwnershipManager {
    /// Get IDs of all currently live servers.
    fn live_server_ids(ctx: &MykoServerContext) -> Vec<ServerId> {
        use hyphae::{Gettable, Materialize};
        let req = ctx.new_server_transaction();
        ctx.query_map(GetAllServers {}, req)
            .items()
            .materialize()
            .get()
            .iter()
            .map(|s| s.id.clone())
            .collect()
    }

    /// Count how many `server_owned` items each server currently owns
    /// across ALL registered #[`server_owned`] types.
    fn count_distribution(ctx: &MykoServerContext) -> HashMap<Arc<str>, usize> {
        let mut counts: HashMap<Arc<str>, usize> = HashMap::new();

        for reg in iter_server_owned_registrations() {
            for (_, rows) in rows_by_context(ctx, reg.entity_type) {
                for item in rows {
                    if let Some(owner) = item.server_owner() {
                        let count = counts.entry(Arc::from(owner)).or_default();
                        *count = count.saturating_add(1);
                    }
                }
            }
        }
        counts
    }

    /// Pick the server with the lowest item count from the given set.
    fn least_loaded(live_ids: &[ServerId], counts: &HashMap<Arc<str>, usize>) -> Option<ServerId> {
        live_ids
            .iter()
            .min_by_key(|id| counts.get(id.0.as_ref()).copied().unwrap_or(0))
            .cloned()
    }

    /// Scan all `server_owned` items and reassign any referencing dead/empty servers.
    /// # Errors
    ///
    /// Returns an error when an orphaned entity cannot be claimed.
    pub fn claim_orphaned(ctx: &MykoServerContext) -> Result<(), PersistError> {
        let live_ids = Self::live_server_ids(ctx);
        if live_ids.is_empty() {
            tracing::warn!("[ServerOwnership] No live servers found, skipping orphan claim");
            return Ok(());
        }

        let live_set: HashSet<&str> = live_ids.iter().map(|id| id.0.as_ref()).collect();
        let mut counts = Self::count_distribution(ctx);
        counts.retain(|k, _| live_set.contains(k.as_ref()));

        let mut reassigned = 0usize;

        for reg in iter_server_owned_registrations() {
            for (holder, items) in rows_by_context(ctx, reg.entity_type) {
                for item in &items {
                    let current_owner = item.server_owner().unwrap_or("");

                    if !current_owner.is_empty()
                        && (live_set.contains(current_owner)
                            || ctx.exists_unloaded(Server::ENTITY_NAME_STATIC, current_owner))
                    {
                        continue; // healthy, or not known to be gone
                    }

                    let Some(new_owner) = Self::least_loaded(&live_ids, &counts) else {
                        continue;
                    };

                    if let Some(patched) = item.bake_server_owner(&new_owner.0) {
                        // Server-ownership rebakes are Local (per the event-bus design):
                        // re-emit the item normally rather than suppressing relationships.
                        holder.set_dyn(patched)?;
                        let count = counts.entry(new_owner.0.clone()).or_default();
                        *count = count.saturating_add(1);
                        reassigned = reassigned.saturating_add(1);
                    }
                }
            }
        }

        if reassigned > 0 {
            tracing::info!(
                "[ServerOwnership] Reassigned {} orphaned item(s)",
                reassigned
            );
        }
        Ok(())
    }

    /// Watch for Server entity removals and redistribute orphaned items.
    /// Returns a `SubscriptionGuard` that must be kept alive.
    pub fn watch_peer_deaths(ctx: &MykoServerContext) -> hyphae::SubscriptionGuard {
        use hyphae::{Gettable, Materialize, Signal, Watchable};

        let req = ctx.new_server_transaction();
        let servers_cell = ctx.query_map(GetAllServers {}, req).items().materialize();

        let prev_ids: std::sync::Mutex<HashSet<Arc<str>>> =
            std::sync::Mutex::new(servers_cell.get().iter().map(|s| s.id.0.clone()).collect());

        let ctx = ctx.clone();
        servers_cell.subscribe(move |signal| {
            let Signal::Value(servers) = signal else {
                return;
            };

            let current_ids: HashSet<Arc<str>> = servers.iter().map(|s| s.id.0.clone()).collect();

            let mut prev = prev_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed: Vec<Arc<str>> = prev.difference(&current_ids).cloned().collect();
            *prev = current_ids;
            drop(prev);

            if removed.is_empty() {
                return;
            }

            for id in &removed {
                tracing::warn!(
                    "[ServerOwnership] Server {} left cluster, redistributing",
                    id
                );
            }

            if let Err(e) = Self::claim_orphaned(&ctx) {
                tracing::error!("[ServerOwnership] Failed to redistribute: {}", e);
            }
        })
    }
}
