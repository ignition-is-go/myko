use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use myko::{
    entities::node::{GetAllNodePresences, NodeKey},
    item::AnyItem,
    relationship::iter_node_owned_registrations,
    server::MykoServerContext,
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

pub struct NodeOwnershipManager;

impl NodeOwnershipManager {
    /// Keys of the nodes that can own rows: those that wrote their own
    /// presence. A connected node's presence is written by its host, and a
    /// node that only proposes owns nothing.
    fn live_node_keys(ctx: &MykoServerContext) -> Result<Vec<NodeKey>, String> {
        use hyphae::{Gettable, Materialize};
        let req = ctx.new_server_transaction();
        Ok(ctx
            .query_map(GetAllNodePresences {}, req)?
            .items()
            .materialize()
            .get()
            .iter()
            .filter(|presence| presence.is_own())
            .map(|presence| presence.node_id.clone())
            .collect())
    }

    /// Count how many `node_owned` items each node currently owns
    /// across ALL registered #[`node_owned`] types.
    fn count_distribution(ctx: &MykoServerContext) -> HashMap<Arc<str>, usize> {
        let mut counts: HashMap<Arc<str>, usize> = HashMap::new();

        for reg in iter_node_owned_registrations() {
            for (_, rows) in rows_by_context(ctx, reg.entity_type) {
                for item in rows {
                    if let Some(owner) = item.node_owner() {
                        let count = counts.entry(Arc::from(owner)).or_default();
                        *count = count.saturating_add(1);
                    }
                }
            }
        }
        counts
    }

    /// Pick the node with the lowest item count from the given set.
    fn least_loaded(live_ids: &[NodeKey], counts: &HashMap<Arc<str>, usize>) -> Option<NodeKey> {
        live_ids
            .iter()
            .min_by_key(|id| counts.get(id.0.as_ref()).copied().unwrap_or(0))
            .cloned()
    }

    /// Scan all `node_owned` items and reassign any whose owner has no presence.
    /// # Errors
    ///
    /// Returns an error when an orphaned entity cannot be claimed.
    pub fn claim_orphaned(ctx: &MykoServerContext) -> Result<(), String> {
        let live_ids = Self::live_node_keys(ctx)?;
        if live_ids.is_empty() {
            tracing::warn!("[NodeOwnership] No node has presence, skipping orphan claim");
            return Ok(());
        }

        let live_set: HashSet<&str> = live_ids.iter().map(|id| id.0.as_ref()).collect();
        let mut counts = Self::count_distribution(ctx);
        counts.retain(|k, _| live_set.contains(k.as_ref()));

        let mut reassigned = 0usize;

        for reg in iter_node_owned_registrations() {
            for (holder, items) in rows_by_context(ctx, reg.entity_type) {
                for item in &items {
                    let current_owner = item.node_owner().unwrap_or("");

                    if !current_owner.is_empty() && live_set.contains(current_owner) {
                        continue; // healthy
                    }

                    let Some(new_owner) = Self::least_loaded(&live_ids, &counts) else {
                        continue;
                    };

                    if let Some(patched) = item.bake_node_owner(&new_owner.0) {
                        // Ownership rebakes are Local (per the event-bus design):
                        // re-emit the item normally rather than suppressing relationships.
                        holder.set_dyn(patched).map_err(|error| error.to_string())?;
                        let count = counts.entry(new_owner.0.clone()).or_default();
                        *count = count.saturating_add(1);
                        reassigned = reassigned.saturating_add(1);
                    }
                }
            }
        }

        if reassigned > 0 {
            tracing::info!(
                "[NodeOwnership] Reassigned {} orphaned item(s)",
                reassigned
            );
        }
        Ok(())
    }

    /// Watch for a node's presence going and redistribute the items it owned.
    /// Returns a `SubscriptionGuard` that must be kept alive.
    ///
    /// # Errors
    ///
    /// Returns an error when the presence query subscription cannot be built.
    pub fn watch_peer_deaths(ctx: &MykoServerContext) -> Result<hyphae::SubscriptionGuard, String> {
        use hyphae::{Gettable, Materialize, Signal, Watchable};

        let req = ctx.new_server_transaction();
        let presences_cell = ctx
            .query_map(GetAllNodePresences {}, req)?
            .items()
            .materialize();
        let own_keys = |presences: &[Arc<myko::entities::node::NodePresence>]| {
            presences
                .iter()
                .filter(|presence| presence.is_own())
                .map(|presence| presence.node_id.0.clone())
                .collect::<HashSet<Arc<str>>>()
        };

        let prev_ids: std::sync::Mutex<HashSet<Arc<str>>> =
            std::sync::Mutex::new(own_keys(&presences_cell.get()));

        let ctx = ctx.clone();
        Ok(presences_cell.subscribe(move |signal| {
            let Signal::Value(presences) = signal else {
                return;
            };

            let current_ids = own_keys(presences);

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
                    "[NodeOwnership] Node {} has no presence, redistributing",
                    id
                );
            }

            if let Err(e) = Self::claim_orphaned(&ctx) {
                tracing::error!("[NodeOwnership] Failed to redistribute: {}", e);
            }
        }))
    }
}
